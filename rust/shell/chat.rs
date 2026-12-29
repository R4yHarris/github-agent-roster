use super::ShellSession;
use crate::json::Value;
use crate::llm::admission::Admission;
use crate::llm::builtin::{BuiltinChat, Options};
use crate::llm::control::NoObserver;
use crate::llm::http::HttpTransport;
use crate::llm::openai::CallOptions;
use crate::{Error, domain};
use std::future::Future;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextTask {
    Translation,
    Settings,
    InventoryAnswer,
    InventorySummary,
    Report,
}

impl TextTask {
    fn failure(self, message: String) -> Result<Option<String>, Error> {
        if matches!(self, Self::Report | Self::Settings) {
            return Err(Error::new("ModelError", message));
        }
        eprintln!("Using local processing instead of model assistance: {message}");
        Ok(None)
    }
}

pub(super) fn shell_chat(
    mut llm: Value,
    admission: &Admission,
    max_tokens: u32,
    retry_length: bool,
) -> Result<Option<BuiltinChat<'_>>, Error> {
    domain::put(&mut llm, "max_tokens", Value::Number(f64::from(max_tokens)))?;
    domain::put(&mut llm, "effort", Value::string("none"))?;
    domain::put(&mut llm, "thinking", Value::Boolean(false))?;
    BuiltinChat::new(
        &Value::object(vec![("llm", llm)]),
        admission,
        Options {
            retry_length,
            stream: false,
        },
    )
}

pub(super) fn text_request(system: &str, user: &str) -> Value {
    let messages = [("system", system), ("user", user)]
        .into_iter()
        .map(|(role, content)| {
            Value::object(vec![
                ("role", Value::string(role)),
                ("content", Value::string(content)),
            ])
        })
        .collect();
    Value::object(vec![("messages", Value::Array(messages))])
}

impl ShellSession {
    pub(super) async fn await_model<F: Future>(
        &mut self,
        future: F,
        step: usize,
        phase: &str,
    ) -> F::Output {
        if !self.live_output || self.verbosity == super::session::Verbosity::Quiet {
            return future.await;
        }
        tokio::pin!(future);
        let start = tokio::time::Instant::now();
        let mut ticker =
            tokio::time::interval_at(start + Duration::from_secs(1), Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next = 10;
        loop {
            tokio::select! {
                biased;
                result = &mut future => return result,
                _ = ticker.tick() => {
                    let elapsed = start.elapsed().as_secs();
                    if elapsed >= next {
                        self.agent_progress(&format!(
                            "Step {step}: {phase}; waiting for model response ({elapsed}s). /status, /steer and /stop are available."
                        ));
                        next += if elapsed < 30 { 10 } else { 30 };
                    }
                }
            }
        }
    }

    pub(super) async fn complete_text(
        &mut self,
        task: TextTask,
        request: &Value,
    ) -> Result<Option<String>, Error> {
        let token = self.cancellation.token();
        token.check()?;
        let Some(llm) = self.config.get("llm") else {
            return Ok(None);
        };
        let (max_tokens, seconds) = match task {
            TextTask::Translation => (1_024, 60),
            TextTask::Settings => (256, 60),
            TextTask::InventoryAnswer => (4_096, 20),
            TextTask::InventorySummary => (1_024, 12),
            TextTask::Report => (8_192, 120),
        };
        let retry_length = matches!(task, TextTask::InventoryAnswer | TextTask::Report);
        let admission = Admission::default();
        let Some(mut chat) = shell_chat(llm.clone(), &admission, max_tokens, retry_length)? else {
            return Ok(None);
        };
        let mut transport = HttpTransport::new().map_err(|failure| *failure.error)?;
        let creds = self.llm_credentials(Some(llm), Some(&chat))?;
        let phase = match task {
            TextTask::Translation => "Planning",
            TextTask::Settings => "Preparing a settings proposal",
            TextTask::InventoryAnswer => "Answering from repository evidence",
            TextTask::InventorySummary => "Summarizing repository inventory",
            TextTask::Report => "Writing the requested report",
        };
        let result = self
            .await_model(
                tokio::time::timeout(
                    Duration::from_secs(seconds),
                    chat.complete(
                        request,
                        &mut transport,
                        &mut NoObserver,
                        &creds,
                        CallOptions {
                            signal: Some(&token),
                            parent: None,
                            retry_command: None,
                        },
                    ),
                ),
                1,
                phase,
            )
            .await;
        token.check()?;
        let message = match result {
            Ok(Ok(response)) => {
                if let Some(usage) = &response.usage {
                    for (field, key) in [
                        ("prompt_tokens", "contextUsed"),
                        ("completion_tokens", "outputTokens"),
                    ] {
                        if let Some(count) = domain::safe_integer(usage.get(field)) {
                            domain::put(&mut self.display, key, Value::Number(count as f64))?;
                        }
                    }
                }
                if matches!(task, TextTask::InventoryAnswer | TextTask::Settings)
                    && domain::is_text(response.finish_reason.as_ref(), "length")
                {
                    return Ok(None);
                }
                response.message
            }
            Ok(Err(failure)) => {
                let allow_partial = failure.truncated == Some(true)
                    && matches!(task, TextTask::Translation | TextTask::Report);
                let Some(partial) = failure.partial.filter(|_| allow_partial) else {
                    return task.failure(self.redact_text(&failure.error.message)?);
                };
                *partial
            }
            Err(_) => {
                let operation = if task == TextTask::Report {
                    "Report generation"
                } else {
                    "Model request"
                };
                return task.failure(format!(
                    "{operation} timed out. Check /status and /doctor before retrying."
                ));
            }
        };
        Ok(message
            .get("content")
            .and_then(Value::as_string)
            .map(crate::text::Text::to_utf8)
            .transpose()?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()))
    }
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn model_wait_paints_progress_without_changing_the_actual_phase()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "roster-model-wait-{}",
        crate::state::files::nonce()?
    ));
    crate::state::files::create_private_directories(&root)?;
    let mut session = ShellSession::new(&root, &root, &Value::object(Vec::new()), false)?;
    session.live_output = true;
    session.statusbar = false;
    session.color = false;
    session.agent_phase(1, "Planning: inspecting repository evidence")?;
    session.tray_visible = false;
    let result = session
        .await_model(
            async {
                tokio::time::sleep(Duration::from_secs(11)).await;
                "model result"
            },
            1,
            "Planning",
        )
        .await;
    assert_eq!(result, "model result");
    assert!(session.tray_visible);
    assert_eq!(
        session.display.get("agentPhase"),
        Some(&Value::string("Planning: inspecting repository evidence"))
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}
