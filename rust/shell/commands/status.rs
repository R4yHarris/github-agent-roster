use crate::json::Value;
use crate::shell::{
    ShellAction, ShellSession, format_context_readout, format_session_status, format_usage,
};
use crate::{Error, domain};

impl ShellSession {
    pub(super) fn command_context(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /context."));
        }
        let budget = self
            .config
            .get("seat")
            .and_then(|s| s.get("context_chars"))
            .and_then(|v| domain::safe_integer(Some(v)));
        let fallback_measured = if self.last_measured_seat.is_none()
            && (self
                .display
                .get("contextUsed")
                .is_some_and(|v| *v != Value::Null)
                || self
                    .display
                    .get("outputTokens")
                    .is_some_and(|v| *v != Value::Null))
        {
            let provider = self
                .config
                .get("llm")
                .and_then(|l| l.get("provider"))
                .cloned()
                .filter(|v| *v != Value::Null)
                .unwrap_or_else(|| Value::string("local"));
            Some(Value::object(vec![
                (
                    "seat",
                    self.display.get("seat").cloned().unwrap_or(Value::Null),
                ),
                ("provider", provider),
                (
                    "model",
                    self.display.get("model").cloned().unwrap_or(Value::Null),
                ),
                (
                    "effort",
                    self.display.get("effort").cloned().unwrap_or(Value::Null),
                ),
                (
                    "input",
                    self.display
                        .get("contextUsed")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                (
                    "output",
                    self.display
                        .get("outputTokens")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                (
                    "contextMax",
                    self.display
                        .get("contextMax")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                (
                    "finishReason",
                    self.display
                        .get("lastFinishReason")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
            ]))
        } else {
            None
        };
        let measured = self
            .last_measured_seat
            .as_ref()
            .or(fallback_measured.as_ref());
        let out = format_context_readout(measured, budget, Some(&self.environment))?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_usage(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /usage."));
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let out = format_usage(&self.display, self.last_measured_seat.as_ref(), now_ms);
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) async fn command_status(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let fields = if raw_args.is_empty() {
            Vec::new()
        } else {
            raw_args.split_whitespace().collect::<Vec<_>>()
        };
        let offline_count = fields.iter().filter(|&&f| f == "--offline").count();
        let numbers = fields
            .iter()
            .copied()
            .filter(|&f| f != "--offline")
            .collect::<Vec<_>>();
        if offline_count > 1
            || numbers.len() > 1
            || numbers
                .first()
                .is_some_and(|n| crate::start::parse_issue_number(n).is_err())
        {
            return Err(Error::type_error("Use /status [N] [--offline]."));
        }
        if numbers.is_empty() {
            let state_val = Value::object(vec![
                ("display", self.display.clone()),
                (
                    "lastRun",
                    match &self.last_worktree {
                        Some(wt) => Value::object(vec![(
                            "worktreePath",
                            Value::string(&wt.display().to_string()),
                        )]),
                        None => Value::Null,
                    },
                ),
            ]);
            let mut out = format_session_status(&state_val, Some(&self.environment))?;
            let steering = self
                .steering_inbox
                .lock()
                .map_err(|_| Error::new("Error", "Cannot inspect steering notes"))?
                .len();
            out.push_str(&format!(
                "Queue: {}/16 ({}) | Steering: {steering} pending | Verbosity: {}\n",
                self.ask_queue.len(),
                self.queue_readiness(),
                self.verbosity.label()
            ));
            if let Some(context) = &self.workspace_context {
                out.push_str(&format!(
                    "Session workspace: {} | branch {} | {} recent turn(s)\n",
                    context.target().display(),
                    context.branch.as_deref().unwrap_or("-"),
                    self.conversation_turns.len()
                ));
            } else {
                out.push_str(&format!(
                    "Session workspace: - | {} recent turn(s)\n",
                    self.conversation_turns.len()
                ));
            }
            let phase = crate::shell::clean_display(self.display.get("agentPhase"), "");
            if !phase.is_empty() {
                out.push_str(&format!(
                    "Last agent step: {} | {phase}\n",
                    crate::shell::clean_display(self.display.get("agentStep"), "-")
                ));
            }
            let outcome = self.queue_outcome()?;
            out.push_str(&format!(
                "{}\n",
                Self::format_queue_outcome(outcome.as_ref())
            ));
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        let number = crate::start::parse_issue_number(numbers[0])?;
        let offline = offline_count > 0;
        let token = crate::cancel::CancellationSource::default().token();
        let opts = crate::status::Options {
            issue: number,
            offline,
            json: false,
        };
        let root = self.current_root();
        let snap = if offline {
            crate::status::observe(&root, &self.environment, &opts, &token).await?
        } else {
            let mut transport =
                crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
            crate::status::read(
                &mut transport,
                &self.installation,
                &root,
                &self.environment,
                &opts,
                &token,
            )
            .await?
        };
        Ok(ShellAction::Continue(snap.format(false)?))
    }
}
