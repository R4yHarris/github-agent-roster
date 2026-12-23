use super::ShellSession;
use crate::json::Value;
use crate::llm::admission::Admission;
use crate::llm::builtin::{BuiltinChat, Options};
use crate::llm::control::NoObserver;
use crate::llm::http::HttpTransport;
use crate::llm::openai::CallOptions;
use crate::{Error, domain};
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextTask {
    Translation,
    InventoryAnswer,
    InventorySummary,
    Report,
}

impl TextTask {
    fn failure(self, message: String) -> Result<Option<String>, Error> {
        if self == Self::Report {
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
        let creds = self.llm_credentials();
        let result = tokio::time::timeout(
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
                if task == TextTask::InventoryAnswer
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
