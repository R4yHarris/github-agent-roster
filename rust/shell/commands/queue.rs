use crate::json::Value;
use crate::seats::coder::SteeringInbox;
use crate::shell::{ShellAction, ShellSession};
use crate::state::redaction;
use crate::text::Text;
use crate::{Error, domain};

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueWait {
    Plan,
    Clarification,
    Permission,
    Secret,
}

impl QueueWait {
    fn label(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Clarification => "clarification",
            Self::Permission => "permission",
            Self::Secret => "secret",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Plan | Self::Clarification => {
                "Resolve the plan or clarification before starting another Ask."
            }
            Self::Permission => "Resolve the pending permission before starting another Ask.",
            Self::Secret => "Resolve the pending secret before starting another Ask.",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueBlocker {
    Waiting(QueueWait),
    Failed,
    Blocked,
    Cancelled,
}

impl QueueBlocker {
    fn label(self) -> &'static str {
        match self {
            Self::Waiting(QueueWait::Plan) => "waiting (plan)",
            Self::Waiting(QueueWait::Clarification) => "waiting (clarification)",
            Self::Waiting(QueueWait::Permission) => "waiting (permission)",
            Self::Waiting(QueueWait::Secret) => "waiting (secret)",
            Self::Failed => "blocked (failed)",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Waiting(wait) => wait.message(),
            Self::Failed => "The previous run failed; resolve it before starting another Ask.",
            Self::Blocked => {
                "The previous run was blocked; resolve it before starting another Ask."
            }
            Self::Cancelled => {
                "The previous run was cancelled; resolve it before starting another Ask."
            }
        }
    }

    fn outcome(self) -> QueueOutcome {
        match self {
            Self::Waiting(wait) => QueueOutcome::Waiting(wait),
            Self::Failed => QueueOutcome::Failed,
            Self::Blocked => QueueOutcome::Blocked,
            Self::Cancelled => QueueOutcome::Cancelled,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueOutcome {
    Started,
    Completed,
    Waiting(QueueWait),
    Failed,
    Blocked,
    Cancelled,
}

impl QueueOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Waiting(_) => "waiting",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }

    fn detail(self) -> Option<&'static str> {
        match self {
            Self::Waiting(wait) => Some(wait.label()),
            _ => None,
        }
    }
}

fn position(word: &str, length: usize) -> Option<usize> {
    word.parse::<usize>()
        .ok()
        .filter(|number| (1..=length).contains(number))
}

fn positioned_text(raw: &str) -> Option<(usize, &str)> {
    let (number, text) = raw.split_once(char::is_whitespace)?;
    let number = number.parse::<usize>().ok()?;
    let text = text.trim();
    (!text.is_empty()).then_some((number, text))
}

impl ShellSession {
    pub(in crate::shell) fn format_queue_outcome(outcome: Option<&Value>) -> String {
        let Some(outcome) = outcome else {
            return "Last queue outcome: -".to_owned();
        };
        let state = crate::shell::clean_display(outcome.get("outcome"), "-");
        let text = crate::shell::clean_display(outcome.get("text"), "")
            .chars()
            .take(120)
            .collect::<String>();
        let detail = crate::shell::clean_display(outcome.get("detail"), "")
            .chars()
            .take(240)
            .collect::<String>();
        let mut out = format!("Last queue outcome: {state}");
        if !detail.is_empty() {
            out.push_str(&format!(" ({detail})"));
        }
        if !text.is_empty() {
            out.push_str(&format!(": {text}"));
        }
        out
    }

    fn queue_blocker(&self) -> Option<QueueBlocker> {
        if self.pending_permission.is_some() {
            return Some(QueueBlocker::Waiting(QueueWait::Permission));
        }
        if self.pending_secret.is_some() {
            return Some(QueueBlocker::Waiting(QueueWait::Secret));
        }
        if self.pending_confirm {
            return Some(QueueBlocker::Waiting(QueueWait::Plan));
        }
        if self.pending_clarification.is_some() {
            return Some(QueueBlocker::Waiting(QueueWait::Clarification));
        }
        let state = crate::shell::clean_display(self.display.get("state"), "");
        match state.as_str() {
            "failed" => Some(QueueBlocker::Failed),
            "blocked" => Some(QueueBlocker::Blocked),
            "cancelled" => Some(QueueBlocker::Cancelled),
            _ => None,
        }
    }

    pub(in crate::shell) fn check_queue_run(&self) -> Result<(), Error> {
        if let Some(blocker) = self.queue_blocker() {
            return Err(Error::type_error(blocker.message()));
        }
        Ok(())
    }

    pub(in crate::shell) fn queue_readiness(&self) -> String {
        let blocker = self.queue_blocker().map(QueueBlocker::label);
        match (self.queue_paused, blocker) {
            (true, Some(blocker)) => format!("paused; {blocker}"),
            (true, None) => "paused".to_owned(),
            (false, Some(blocker)) => blocker.to_owned(),
            (false, None) => "ready".to_owned(),
        }
    }

    pub(in crate::shell) fn queue_outcome(&self) -> Result<Option<Value>, Error> {
        let Some(outcome) = self.display.get("lastQueueOutcome") else {
            return Ok(None);
        };
        let mut safe = outcome.clone();
        for name in ["text", "detail"] {
            if let Some(value) = outcome.get(name).and_then(Value::as_string) {
                domain::put(
                    &mut safe,
                    name,
                    Value::string(&self.redact_text(&value.to_utf8()?)?),
                )?;
            }
        }
        Ok(Some(safe))
    }

    pub(super) fn queue_preview(&self, text: &str, limit: usize) -> Result<String, Error> {
        let safe = self.redact_text(text)?;
        Ok(Self::single_line_preview(&safe, limit))
    }

    fn single_line_preview(safe: &str, limit: usize) -> String {
        let clean = crate::shell::render::strip_vt_only(safe);
        let printable = clean
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>();
        printable
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(limit)
            .collect()
    }

    pub(in crate::shell) fn brief_queue(
        count: usize,
        readiness: &str,
        next: Option<&str>,
        outcome: Option<&Value>,
    ) -> String {
        let preview = match next {
            Some(text) => Self::single_line_preview(text, 120),
            None if count == 0 => "none".to_owned(),
            None => "use /queue show 1".to_owned(),
        };
        format!(
            "Queue: {count}/16 ({readiness})\nNext Ask: {preview}\n{}\n",
            Self::format_queue_outcome(outcome)
        )
    }

    fn set_queue_outcome(
        &mut self,
        outcome: QueueOutcome,
        text: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), Error> {
        let previous = self.display.get("lastQueueOutcome");
        let text = match text {
            Some(text) => self.queue_preview(text, 120)?,
            None => match previous
                .and_then(|value| value.get("text"))
                .and_then(Value::as_string)
            {
                Some(text) => self.queue_preview(&text.to_utf8()?, 120)?,
                None => String::new(),
            },
        };
        let detail = match detail {
            Some(detail) => Some(self.queue_preview(detail, 240)?),
            None => outcome.detail().map(str::to_owned),
        };
        let mut entries = vec![
            ("outcome", Value::string(outcome.label())),
            ("text", Value::string(&text)),
        ];
        if let Some(detail) = detail.filter(|detail| !detail.is_empty()) {
            entries.push(("detail", Value::string(&detail)));
        }
        let value = Value::object(entries);
        domain::put(&mut self.display, "lastQueueOutcome", value.clone())?;
        if let Some(reader) = &self.live_reader {
            let mut display = reader
                .display
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            domain::put(&mut display, "lastQueueOutcome", value)?;
        }
        Ok(())
    }

    pub(in crate::shell) fn take_next_queued_ask(
        &mut self,
        explicit: bool,
    ) -> Result<Option<String>, Error> {
        self.check_queue_run()?;
        if self.ask_queue.is_empty() || (!explicit && self.queue_paused) {
            return Ok(None);
        }
        let Some(next) = self.ask_queue.first().cloned() else {
            return Ok(None);
        };
        self.set_queue_outcome(QueueOutcome::Started, Some(&next), None)?;
        self.ask_queue.remove(0);
        Ok(Some(next))
    }

    fn current_queue_outcome(&self) -> Option<&'static str> {
        let outcome = self
            .display
            .get("lastQueueOutcome")
            .and_then(|value| value.get("outcome"))
            .and_then(Value::as_string)
            .and_then(|text| text.to_utf8().ok());
        match outcome.as_deref() {
            Some("started") => Some("started"),
            Some("completed") => Some("completed"),
            Some("waiting") => Some("waiting"),
            Some("failed") => Some("failed"),
            Some("blocked") => Some("blocked"),
            Some("cancelled") => Some("cancelled"),
            _ => None,
        }
    }

    fn queue_waiting_for(&self, wait: QueueWait) -> bool {
        self.current_queue_outcome() == Some("waiting")
            && self
                .display
                .get("lastQueueOutcome")
                .and_then(|value| value.get("detail"))
                .is_some_and(|value| domain::is_text(Some(value), wait.label()))
    }

    pub(in crate::shell) fn finish_queue_attempt(
        &mut self,
        result: Result<(), &Error>,
    ) -> Result<(), Error> {
        let current = self.current_queue_outcome();
        let cancellation = result.as_ref().is_err_and(|error| {
            matches!(error.code, Some("ROSTER_CANCELLED" | "ROSTER_TASK_TIMEOUT"))
        });
        if current != Some("started")
            && !(cancellation && matches!(current, Some("completed" | "waiting")))
        {
            return Ok(());
        }
        let (outcome, detail) = match result {
            Err(error) => {
                let outcome = match error.code {
                    Some("ROSTER_CANCELLED") => QueueOutcome::Cancelled,
                    _ if error.name == "PermissionDenied" => QueueOutcome::Blocked,
                    _ => QueueOutcome::Failed,
                };
                (outcome, Some(error.message.as_str()))
            }
            Ok(()) => match self.queue_blocker() {
                Some(blocker @ QueueBlocker::Waiting(_)) => {
                    (blocker.outcome(), blocker.outcome().detail())
                }
                Some(blocker) => (
                    blocker.outcome(),
                    Some(match blocker {
                        QueueBlocker::Failed => "run reported failed",
                        QueueBlocker::Blocked => "run reported blocked",
                        QueueBlocker::Cancelled => "run reported cancelled",
                        QueueBlocker::Waiting(_) => "",
                    }),
                ),
                None => (QueueOutcome::Completed, None),
            },
        };
        if matches!(
            outcome,
            QueueOutcome::Failed | QueueOutcome::Blocked | QueueOutcome::Cancelled
        ) {
            domain::put(&mut self.display, "state", Value::string(outcome.label()))?;
        }
        self.set_queue_outcome(outcome, None, detail)
    }

    pub(in crate::shell) fn finish_queue_permission(
        &mut self,
        result: Result<bool, &Error>,
    ) -> Result<(), Error> {
        if !self.queue_waiting_for(QueueWait::Permission) {
            return Ok(());
        }
        let (outcome, detail) = match result {
            Ok(true) => (QueueOutcome::Completed, None),
            Ok(false) if domain::is_text(self.display.get("state"), "failed") => {
                (QueueOutcome::Failed, Some("permission action failed"))
            }
            Ok(false) => (QueueOutcome::Blocked, Some("permission denied")),
            Err(_) if self.pending_permission.is_some() => {
                return Ok(());
            }
            Err(error) => (QueueOutcome::Failed, Some(error.message.as_str())),
        };
        if matches!(outcome, QueueOutcome::Failed | QueueOutcome::Blocked) {
            domain::put(&mut self.display, "state", Value::string(outcome.label()))?;
        }
        self.set_queue_outcome(outcome, None, detail)
    }

    pub(in crate::shell) fn finish_queue_clarification(
        &mut self,
        result: Result<(), &Error>,
    ) -> Result<(), Error> {
        if !self.queue_waiting_for(QueueWait::Clarification) {
            return Ok(());
        }
        match result {
            Err(error) => {
                domain::put(&mut self.display, "state", Value::string("failed"))?;
                self.set_queue_outcome(QueueOutcome::Failed, None, Some(&error.message))
            }
            Ok(()) if self.pending_clarification.is_none() => {
                let (outcome, detail) = match self.queue_blocker() {
                    Some(QueueBlocker::Waiting(wait)) => {
                        (QueueOutcome::Waiting(wait), Some(wait.label()))
                    }
                    Some(QueueBlocker::Failed) => {
                        (QueueOutcome::Failed, Some("run reported failed"))
                    }
                    Some(QueueBlocker::Blocked) => {
                        (QueueOutcome::Blocked, Some("run reported blocked"))
                    }
                    Some(QueueBlocker::Cancelled) => {
                        (QueueOutcome::Cancelled, Some("run reported cancelled"))
                    }
                    None => (QueueOutcome::Completed, None),
                };
                self.set_queue_outcome(outcome, None, detail)
            }
            Ok(()) => Ok(()),
        }
    }

    pub(in crate::shell) fn cancel_queue_clarification(&mut self) -> Result<(), Error> {
        if self.queue_waiting_for(QueueWait::Clarification) {
            domain::put(&mut self.display, "state", Value::string("cancelled"))?;
            self.set_queue_outcome(
                QueueOutcome::Cancelled,
                None,
                Some("clarification cancelled"),
            )?;
        }
        Ok(())
    }

    pub(in crate::shell) async fn start_next_queued_ask(
        &mut self,
    ) -> Result<Option<String>, Error> {
        let Some(next) = self.take_next_queued_ask(true)? else {
            return Ok(None);
        };
        let result = self.run_queued_ask(&next).await;
        self.finish_queue_attempt(result.as_ref().map(|_| ()))?;
        let out = result?;
        Ok(Some(format!(
            "Starting queued Ask: {}\n{out}",
            self.redact_text(&next)?
        )))
    }

    fn validate_queue_text(&self, text: &str) -> Result<(), Error> {
        if text.trim().is_empty() || text.len() > 4096 || self.redact_text(text)? != text {
            return Err(Error::type_error(
                "Queued Ask is empty, longer than 4096 bytes, or contains secret material.",
            ));
        }
        Ok(())
    }

    pub(super) fn enqueue_ask(&mut self, text: &str) -> Result<String, Error> {
        self.validate_queue_text(text)?;
        if self.ask_queue.len() >= 16 {
            return Err(Error::type_error(
                "Ask queue is full (16). Use /queue drop N or /queue clear.",
            ));
        }
        self.ask_queue.push(text.to_owned());
        let preview: String = text.chars().take(120).collect();
        Ok(format!("Queued Ask {}: {preview}\n", self.ask_queue.len()))
    }

    fn validate_steering_text(&self, text: &str) -> Result<(), Error> {
        if text.trim().is_empty() || text.len() > 2048 || self.redact_text(text)? != text {
            return Err(Error::type_error(
                "Steering note is empty, longer than 2048 bytes, or contains secret material.",
            ));
        }
        Ok(())
    }

    pub(super) fn enqueue_steering(&self, text: &str) -> Result<String, Error> {
        self.validate_steering_text(text)?;
        let mut guard = self
            .steering_inbox
            .lock()
            .map_err(|_| Error::type_error("Cannot inspect pending steering notes."))?;
        if guard.len() >= 16 {
            return Err(Error::type_error("Steering full (16); use /steer clear."));
        }
        guard.push_back(text.to_owned());
        let count = guard.len();
        let preview: String = text.chars().take(120).collect();
        Ok(format!(
            "Queued steering note #{count} (applies on next coder turn or shell model decision; Allowed Files and TASK.md remain unchanged): {preview}\n"
        ))
    }

    pub(super) async fn command_queue(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args == "list --brief" {
            let next = self
                .ask_queue
                .first()
                .map(|ask| self.redact_text(ask))
                .transpose()?;
            return Ok(ShellAction::Continue(Self::brief_queue(
                self.ask_queue.len(),
                &self.queue_readiness(),
                next.as_deref(),
                self.queue_outcome()?.as_ref(),
            )));
        }
        if raw_args == "list --json" {
            let asks = self
                .ask_queue
                .iter()
                .enumerate()
                .map(|(index, ask)| {
                    Ok(Value::object(vec![
                        ("position", Value::Number((index + 1) as f64)),
                        ("text", Value::string(&self.redact_text(ask)?)),
                    ]))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            return Ok(ShellAction::Continue(format!(
                "{}\n",
                Value::object(vec![
                    ("paused", Value::Boolean(self.queue_paused)),
                    ("readiness", Value::string(&self.queue_readiness())),
                    ("asks", Value::Array(asks)),
                    ("lastOutcome", self.queue_outcome()?.unwrap_or(Value::Null)),
                ])
                .json()
            )));
        }
        if raw_args.is_empty() || raw_args == "list" {
            let mut out = match (self.queue_paused, self.queue_blocker()) {
                (true, Some(_)) => {
                    String::from("[Queue paused — resolve the blocker before /queue run]\n")
                }
                (true, None) => String::from("[Queue paused — use /queue resume or /queue run]\n"),
                (false, _) => String::new(),
            };
            if self.ask_queue.is_empty() {
                out.push_str("No Asks queued.\n");
            }
            for (idx, ask) in self.ask_queue.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", idx + 1, self.redact_text(ask)?));
            }
            if let Some(blocker) = self.queue_blocker() {
                out.push_str(&format!("Queue: {}.\n", blocker.label()));
            }
            if let Some(outcome) = self.queue_outcome()? {
                out.push_str(&format!("{}\n", Self::format_queue_outcome(Some(&outcome))));
            }
            return Ok(ShellAction::Continue(out));
        }
        if raw_args == "clear" {
            self.ask_queue.clear();
            return Ok(ShellAction::Continue("Ask queue cleared.\n".to_owned()));
        }
        if raw_args == "pause" {
            self.queue_paused = true;
            let blocker = self.queue_blocker().map(|blocker| {
                format!(
                    " Queue: {}. Resolve it before /queue run.\n",
                    blocker.label()
                )
            });
            let hint = if blocker.is_some() {
                "Use /queue resume to unpause."
            } else {
                "Use /queue resume or /queue run."
            };
            return Ok(ShellAction::Continue(format!(
                "Ask queue paused ({} pending). {hint}\n{}",
                self.ask_queue.len(),
                blocker.unwrap_or_default()
            )));
        }
        if raw_args == "resume" {
            self.queue_paused = false;
            let blocker = self
                .queue_blocker()
                .map(|blocker| {
                    format!(
                        " Queue: {}. Resolve it before queued work can start.\n",
                        blocker.label()
                    )
                })
                .unwrap_or_default();
            return Ok(ShellAction::Continue(format!(
                "Ask queue resumed ({} pending).\n{blocker}",
                self.ask_queue.len()
            )));
        }
        if raw_args == "run" {
            let out = self
                .start_next_queued_ask()
                .await?
                .unwrap_or_else(|| "No Asks queued.\n".to_owned());
            return Ok(ShellAction::Continue(out));
        }
        if let Some(("steer", number)) = raw_args.split_once(char::is_whitespace) {
            let index = position(number.trim(), self.ask_queue.len()).ok_or_else(|| {
                Error::type_error("Use /queue steer N with a valid queue position.")
            })?;
            let ask = self
                .ask_queue
                .get(index - 1)
                .ok_or_else(|| Error::type_error("Queued Ask disappeared."))?;
            let queued = self.enqueue_steering(ask)?;
            self.ask_queue.remove(index - 1);
            return Ok(ShellAction::Continue(format!(
                "Moved queued Ask {index} to steering.\n{queued}"
            )));
        }
        if let Some(number) = raw_args.strip_prefix("show ").map(str::trim) {
            let index = position(number, self.ask_queue.len()).ok_or_else(|| {
                Error::type_error("Use /queue show N with a valid queue position.")
            })?;
            let text = self.redact_text(&self.ask_queue[index - 1])?;
            return Ok(ShellAction::Continue(format!(
                "Queued Ask {index}:\n{text}\n"
            )));
        }
        if let Some(arguments) = raw_args.strip_prefix("edit ").map(str::trim) {
            let (index, text) = positioned_text(arguments).ok_or_else(|| {
                Error::type_error("Use /queue edit N TEXT with a valid queue position.")
            })?;
            if !(1..=self.ask_queue.len()).contains(&index) {
                return Err(Error::type_error(
                    "Use /queue edit N TEXT with a valid queue position.",
                ));
            }
            self.validate_queue_text(text)?;
            self.ask_queue[index - 1] = text.to_owned();
            let preview: String = text.chars().take(120).collect();
            return Ok(ShellAction::Continue(format!(
                "Edited queued Ask {index}: {preview}\n"
            )));
        }
        if let Some(number) = raw_args.strip_prefix("duplicate ").map(str::trim) {
            let index = position(number, self.ask_queue.len()).ok_or_else(|| {
                Error::type_error("Use /queue duplicate N with a valid queue position.")
            })?;
            if self.ask_queue.len() >= 16 {
                return Err(Error::type_error(
                    "Ask queue is full (16). Use /queue drop N or /queue clear.",
                ));
            }
            let text = self.ask_queue[index - 1].clone();
            self.ask_queue.push(text.clone());
            let preview: String = self.redact_text(&text)?.chars().take(120).collect();
            return Ok(ShellAction::Continue(format!(
                "Duplicated queued Ask {index} -> {}: {preview}\n",
                self.ask_queue.len()
            )));
        }
        if let Some(number) = raw_args.strip_prefix("recall ").map(str::trim) {
            let index = position(number, self.ask_queue.len()).ok_or_else(|| {
                Error::type_error("Use /queue recall N with a valid queue position.")
            })?;
            if self.pending_confirm
                || self.pending_clarification.is_some()
                || self.pending_permission.is_some()
                || self.pending_secret.is_some()
            {
                return Err(Error::type_error(
                    "Resolve the pending plan, clarification, permission, or secret before recalling an Ask.",
                ));
            }
            return Ok(ShellAction::RecallQueue {
                position: index,
                text: self.ask_queue[index - 1].clone(),
            });
        }
        if let Some(num_str) = raw_args.strip_prefix("next ").map(str::trim) {
            if let Some(idx) = position(num_str, self.ask_queue.len()) {
                let item = self.ask_queue.remove(idx - 1);
                let message = format!(
                    "Promoted queued Ask {idx} -> 1: {}\n",
                    self.redact_text(&item)?
                );
                self.ask_queue.insert(0, item);
                return Ok(ShellAction::Continue(message));
            }
            return Err(Error::type_error(
                "Use /queue next N with a valid queue position. Use /queue list.",
            ));
        }
        if let Some(move_args) = raw_args.strip_prefix("move ").map(str::trim) {
            let mut parts = move_args.split_whitespace();
            let from = parts
                .next()
                .and_then(|word| position(word, self.ask_queue.len()));
            let to = parts
                .next()
                .and_then(|word| position(word, self.ask_queue.len()));
            if let (Some(from), Some(to), None) = (from, to, parts.next()) {
                let item = self.ask_queue.remove(from - 1);
                let message = format!(
                    "Moved queued Ask {from} -> {to}: {}\n",
                    self.redact_text(&item)?
                );
                self.ask_queue.insert(to - 1, item);
                return Ok(ShellAction::Continue(message));
            }
            return Err(Error::type_error(
                "Use /queue move FROM TO with valid queue positions. Use /queue list.",
            ));
        }
        if let Some(num_str) = raw_args.strip_prefix("drop ").map(str::trim) {
            if let Ok(idx) = num_str.parse::<usize>() {
                if (1..=16).contains(&idx) {
                    if idx > self.ask_queue.len() {
                        return Err(Error::type_error(
                            "No queued Ask at that number. Use /queue list.",
                        ));
                    }
                    let removed = self.ask_queue.remove(idx - 1);
                    return Ok(ShellAction::Continue(format!(
                        "Dropped {idx}. {}\n",
                        self.redact_text(&removed)?
                    )));
                }
            }
        }
        if matches!(
            raw_args.split_whitespace().next(),
            Some(
                "drop"
                    | "next"
                    | "move"
                    | "pause"
                    | "resume"
                    | "list"
                    | "run"
                    | "clear"
                    | "show"
                    | "edit"
                    | "duplicate"
                    | "recall"
                    | "steer"
            )
        ) {
            return Err(Error::type_error(
                "Invalid queue command. Use /help queue for syntax.",
            ));
        }
        self.enqueue_ask(raw_args).map(ShellAction::Continue)
    }

    pub(super) fn command_stop(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /stop."));
        }
        if self.pending_confirm {
            self.clear_confirmation();
            if self.queue_waiting_for(QueueWait::Plan) {
                self.set_queue_outcome(QueueOutcome::Cancelled, None, Some("plan cancelled"))?;
                domain::put(&mut self.display, "state", Value::string("cancelled"))?;
            } else {
                domain::put(&mut self.display, "state", Value::string("idle"))?;
            }
            return Ok(ShellAction::Continue("Run cancelled.\n".to_owned()));
        }
        Ok(ShellAction::Continue("No active run.\n".to_owned()))
    }

    pub(in crate::shell) fn format_steering_list(
        inbox: &SteeringInbox,
        config: &redaction::Config,
        json: bool,
    ) -> Result<(usize, String), Error> {
        let notes = {
            let guard = inbox.lock().unwrap_or_else(|error| error.into_inner());
            if guard.len() > 16 || guard.iter().any(|note| note.len() > 2048) {
                return Err(Error::type_error(
                    "Cannot list more than 16 steering notes or notes over 2048 bytes.",
                ));
            }
            guard.clone()
        };
        let mut out = String::new();
        let mut rows = Vec::new();
        for (index, note) in notes.iter().enumerate() {
            let clean = crate::ask::strip_vt_and_controls(note);
            let safe = redaction::evidence(&Text::from(clean.as_str()), config).to_utf8()?;
            let position = index + 1;
            if json {
                rows.push(Value::object(vec![
                    ("position", Value::Number(position as f64)),
                    ("text", Value::string(&safe)),
                ]));
            } else {
                out.push_str(&format!("{position}. {safe}\n"));
            }
        }
        if json {
            out = format!(
                "{}\n",
                Value::object(vec![("notes", Value::Array(rows))]).json()
            );
        } else if notes.is_empty() {
            out.push_str("No pending steering notes.\n");
        }
        Ok((notes.len(), out))
    }

    pub(super) fn command_steer(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let arg = raw_args.trim();
        if arg.is_empty() {
            return Err(Error::type_error(
                "Use /steer TEXT, /steer list, /steer show N, /steer edit N TEXT, /steer queue N, /steer drop N, or /steer clear.",
            ));
        }
        if arg == "list" || arg == "list --json" {
            let (_, out) = Self::format_steering_list(
                &self.steering_inbox,
                &self.redaction_config()?,
                arg == "list --json",
            )?;
            return Ok(ShellAction::Continue(out));
        }
        if arg == "clear" {
            let cleared = match self.steering_inbox.lock() {
                Ok(mut guard) => {
                    let n = guard.len();
                    guard.clear();
                    n
                }
                Err(poisoned) => {
                    let mut guard = poisoned.into_inner();
                    let n = guard.len();
                    guard.clear();
                    n
                }
            };
            return Ok(ShellAction::Continue(format!(
                "Cleared {cleared} pending steering note(s).\n"
            )));
        }
        if let Some(("queue", number)) = arg.split_once(char::is_whitespace) {
            let inbox = self.steering_inbox.clone();
            let mut guard = inbox
                .lock()
                .map_err(|_| Error::type_error("Cannot inspect pending steering notes."))?;
            let index = position(number.trim(), guard.len()).ok_or_else(|| {
                Error::type_error("Use /steer queue N with a valid steering position.")
            })?;
            let note = guard
                .get(index - 1)
                .ok_or_else(|| Error::type_error("Steering note disappeared."))?;
            let queued = self.enqueue_ask(note)?;
            guard.remove(index - 1);
            return Ok(ShellAction::Continue(format!(
                "Moved steering note {index} to the Ask queue.\n{queued}"
            )));
        }
        if let Some(number) = arg.strip_prefix("show ").map(str::trim) {
            let guard = self
                .steering_inbox
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let index = position(number, guard.len()).ok_or_else(|| {
                Error::type_error("Use /steer show N with a valid steering position.")
            })?;
            let note = guard
                .get(index - 1)
                .ok_or_else(|| Error::type_error("Steering note disappeared."))?;
            return Ok(ShellAction::Continue(format!(
                "Steering note {index}:\n{}\n",
                self.redact_text(note)?
            )));
        }
        if let Some(arguments) = arg.strip_prefix("edit ").map(str::trim) {
            let (index, text) = positioned_text(arguments).ok_or_else(|| {
                Error::type_error("Use /steer edit N TEXT with a valid steering position.")
            })?;
            self.validate_steering_text(text)?;
            let mut guard = self
                .steering_inbox
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !(1..=guard.len()).contains(&index) {
                return Err(Error::type_error(
                    "Use /steer edit N TEXT with a valid steering position.",
                ));
            }
            let note = guard
                .get_mut(index - 1)
                .ok_or_else(|| Error::type_error("Steering note disappeared."))?;
            *note = text.to_owned();
            let preview: String = text.chars().take(120).collect();
            return Ok(ShellAction::Continue(format!(
                "Edited steering note {index}: {preview}\n"
            )));
        }
        if let Some(number) = arg.strip_prefix("drop ").map(str::trim) {
            let mut guard = self
                .steering_inbox
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let index = position(number, guard.len()).ok_or_else(|| {
                Error::type_error("Use /steer drop N with a valid steering position.")
            })?;
            let note = guard
                .remove(index - 1)
                .ok_or_else(|| Error::type_error("Steering note disappeared."))?;
            return Ok(ShellAction::Continue(format!(
                "Dropped steering note {index}: {}\n",
                self.redact_text(&note)?
                    .chars()
                    .take(120)
                    .collect::<String>()
            )));
        }
        if matches!(
            arg.split_whitespace().next(),
            Some("show" | "edit" | "drop" | "queue")
        ) {
            return Err(Error::type_error(
                "Invalid steering command. Use /help steer.",
            ));
        }
        self.enqueue_steering(arg).map(ShellAction::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::permissions::PendingPermission;
    use crate::shell::repl::submit_line;
    use crate::state::files;
    use std::fs;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Result<(Self, ShellSession), Box<dyn std::error::Error>> {
            let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join(format!("roster-queue-{}", files::nonce()?));
            files::create_private_directories(&root)?;
            let env = Value::object(vec![
                (
                    "ROSTER_MACHINE_HOME",
                    Value::string(&root.display().to_string()),
                ),
                ("API_KEY", Value::string("private-example")),
            ]);
            let mut session = ShellSession::new(&root, &root, &env, false)?;
            session.config = crate::config::defaults()?.as_value().clone();
            Ok((Self(root), session))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn output(action: ShellAction) -> Result<String, Box<dyn std::error::Error>> {
        match action {
            ShellAction::Continue(out) => Ok(out),
            _ => Err("Expected a text response".into()),
        }
    }

    fn json(text: &str) -> Result<Value, Error> {
        crate::json::parse(&crate::text::Text::from(text.trim()))
    }

    #[test]
    fn live_steering_lists_match_idle_and_follow_the_coder_drain()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        let inbox = session.steering_inbox.clone();
        let queue = std::sync::Arc::new(std::sync::Mutex::new(vec!["Separate Ask".to_owned()]));
        let config = session.redaction_config()?;
        let send = |line: &str| {
            crate::shell::terminal::route_busy(line, &inbox, &queue, &config, 0)
                .ok_or("missing live response")
        };
        session.enqueue_steering("First note")?;
        inbox
            .lock()
            .map_err(|_| "lock")?
            .push_back("\x1b[31mSecond\x1b[0m\nprivate-example".to_owned());
        let pending = inbox.lock().map_err(|_| "lock")?.clone();
        let text = send("/steer list")?;
        let (header, notes) = text.split_once('\n').ok_or("missing live count header")?;
        assert!(header.contains("Queue: 1/16 (running) | Steering: 2 pending"));
        assert_eq!(notes, "1. First note\n2. Second\n[redacted]\n");
        assert_eq!(notes, output(session.command_steer("list")?)?);
        let report = send("/steer list --json")?;
        assert_eq!(report, output(session.command_steer("list --json")?)?);
        assert_eq!(
            json(&report)?,
            json(
                r#"{"notes":[{"position":1,"text":"First note"},{"position":2,"text":"Second\n[redacted]"}]}"#
            )?
        );
        assert_eq!(
            send("/steer show 2")?,
            "Steering note 2:\nSecond\n[redacted]\n"
        );
        assert_eq!(*inbox.lock().map_err(|_| "lock")?, pending);
        let drained = crate::seats::coder::drain_steering_notes(&Some(inbox.clone()), &config);
        assert_eq!(drained.len(), 2);
        let empty = send("/steer list")?;
        assert!(empty.contains("Steering: 0 pending"));
        assert!(empty.ends_with("\nNo pending steering notes.\n"));
        assert_eq!(send("/steer list --json")?, "{\"notes\":[]}\n");
        assert_eq!(*queue.lock().map_err(|_| "lock")?, ["Separate Ask"]);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn idle_transfers_append_literal_text_without_running_or_changing_pending_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        let boundary = "é".repeat(1024);
        session.ask_queue = vec!["First".to_owned(), "clear".to_owned(), boundary.clone()];
        session.dispatch_line("/steer run").await?;
        session.dispatch_line("/steer Keep\nboth lines").await?;
        session.pending_confirm = true;
        session.queue_paused = true;
        let (action, work) = submit_line(&mut session, "/queue steer 2", false).await?;
        assert!(!work);
        assert!(output(action)?.contains("Allowed Files and TASK.md remain unchanged"));
        assert_eq!(session.ask_queue, ["First", boundary.as_str()]);
        assert_eq!(
            *session.steering_inbox.lock().map_err(|_| "lock")?,
            ["run", "Keep\nboth lines", "clear"]
        );
        for line in ["/qs steer 2", "/steer queue 1", "/steer queue 1"] {
            let (_, work) = submit_line(&mut session, line, false).await?;
            assert!(!work);
        }
        assert_eq!(session.ask_queue, ["First", "run", "Keep\nboth lines"]);
        assert_eq!(
            *session.steering_inbox.lock().map_err(|_| "lock")?,
            ["clear", boundary.as_str()]
        );
        assert!(session.queue_paused && session.pending_confirm);
        assert!(session.queue_outcome()?.is_none());
        assert!(session.last_ask_text.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejected_transfers_leave_both_lists_intact() -> Result<(), Box<dyn std::error::Error>>
    {
        let (_fixture, mut session) = Fixture::new()?;
        session.ask_queue = vec![
            "First".to_owned(),
            "é".repeat(1025),
            "New credential".to_owned(),
        ];
        session.dispatch_line("/steer Keep").await?;
        session.dispatch_line("/steer New credential").await?;
        domain::put(
            &mut session.environment,
            "API_KEY",
            Value::string("New credential"),
        )?;
        let before = session.ask_queue.clone();
        let notes = session.steering_inbox.lock().map_err(|_| "lock")?.clone();
        for line in [
            "/queue steer",
            "/queue steer 0",
            "/queue steer 1 extra",
            "/queue steer 2",
            "/queue steer 3",
            "/queue steer 4",
            "/steer queue",
            "/steer queue 0",
            "/steer queue 1 extra",
            "/steer queue 2",
            "/steer queue 3",
        ] {
            let error = session
                .dispatch_line(line)
                .await
                .err()
                .ok_or("Unexpected transfer")?;
            assert!(!error.message.contains("New credential"), "{line}");
        }
        assert_eq!(session.ask_queue, before);
        assert_eq!(*session.steering_inbox.lock().map_err(|_| "lock")?, notes);
        session.ask_queue.resize(16, "Full".to_owned());
        session
            .steering_inbox
            .lock()
            .map_err(|_| "lock")?
            .resize(16, "Full".to_owned());
        let before = session.ask_queue.clone();
        let notes = session.steering_inbox.lock().map_err(|_| "lock")?.clone();
        assert!(session.dispatch_line("/queue steer 1").await.is_err());
        assert!(session.dispatch_line("/steer queue 1").await.is_err());
        assert_eq!(session.ask_queue, before);
        assert_eq!(*session.steering_inbox.lock().map_err(|_| "lock")?, notes);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_run_preserves_queue_for_every_pending_or_terminal_blocker()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        session.ask_queue = vec!["First".to_owned(), "Second".to_owned()];
        for (state, expected) in [
            ("failed", "blocked (failed)"),
            ("blocked", "blocked"),
            ("cancelled", "cancelled"),
        ] {
            domain::put(&mut session.display, "state", Value::string(state))?;
            let error = submit_line(&mut session, "/queue run", false)
                .await
                .err()
                .ok_or("Failed state was bypassed")?;
            assert!(error.message.contains("previous run"));
            assert_eq!(session.display.get("state"), Some(&Value::string(state)));
            assert_eq!(session.ask_queue, ["First", "Second"]);
            assert_eq!(session.queue_readiness(), expected);
            assert!(session.queue_outcome()?.is_none());
        }
        domain::put(&mut session.display, "state", Value::string("idle"))?;
        session.pending_confirm = true;
        assert!(submit_line(&mut session, "/qs run", false).await.is_err());
        assert_eq!(session.queue_readiness(), "waiting (plan)");
        session.pending_confirm = false;
        session.pending_clarification = Some("Missing scope".to_owned());
        assert!(session.dispatch_line("/queue run").await.is_err());
        assert_eq!(session.queue_readiness(), "waiting (clarification)");
        session.pending_clarification = None;
        session.pending_permission = Some(PendingPermission::Shell("echo queue-test".to_owned()));
        assert!(
            submit_line(&mut session, "/queue run", false)
                .await
                .is_err()
        );
        assert_eq!(session.queue_readiness(), "waiting (permission)");
        session.pending_permission = None;
        session.pending_secret = Some("API_KEY".to_owned());
        assert!(session.dispatch_line("/qs run").await.is_err());
        assert!(
            submit_line(&mut session, "/queue run", false)
                .await
                .is_err()
        );
        assert_eq!(session.pending_secret.as_deref(), Some("API_KEY"));
        assert_eq!(session.queue_readiness(), "waiting (secret)");
        assert!(output(session.dispatch_line("/status").await?)?.contains("waiting (secret)"));
        assert!(output(session.dispatch_line("/queue list").await?)?.contains("waiting (secret)"));
        let brief = output(session.dispatch_line("/queue list --brief").await?)?;
        assert!(
            brief.contains("Queue: 2/16 (waiting (secret))") && brief.contains("Next Ask: First")
        );
        assert!(!brief.contains("Second"));
        for command in [
            "/ask --turns",
            "/ask --reuse 1 --steer",
            "/queue steer 1",
            "/steer queue 1",
            "/settings assist change verbosity",
        ] {
            assert!(
                session
                    .dispatch_line(command)
                    .await
                    .is_err_and(|error| error.message.contains("Secret input is pending"))
            );
        }
        assert_eq!(session.pending_secret.as_deref(), Some("API_KEY"));
        assert_eq!(session.ask_queue, ["First", "Second"]);
        assert!(session.queue_outcome()?.is_none());
        assert!(output(session.dispatch_line("/cancel").await?)?.contains("Nothing stored"));
        assert!(session.pending_secret.is_none());
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn paused_explicit_run_starts_only_head_and_status_stays_read_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let (fixture, mut session) = Fixture::new()?;
        fs::write(fixture.0.join("README.md"), "Queue evidence\n")?;
        let question =
            "How does README.md describe queue evidence?\n\n## Files allowed\n- README.md";
        session.dispatch_line(&format!("/queue {question}")).await?;
        session.dispatch_line("/queue Keep second").await?;
        session.dispatch_line("/queue pause").await?;
        assert!(session.take_next_queued_ask(false)?.is_none());
        assert_eq!(session.ask_queue.len(), 2);
        let (action, work) = submit_line(&mut session, "/qs run", false).await?;
        assert!(work);
        let out = output(action)?;
        assert!(out.contains("Starting queued Ask"));
        assert!(out.contains("Offline source evidence"));
        assert_eq!(session.ask_queue, ["Keep second"]);
        assert!(session.queue_paused);
        assert_eq!(session.queue_readiness(), "paused");
        let outcome = session.queue_outcome()?.ok_or("No queue outcome")?;
        assert_eq!(outcome.get("outcome"), Some(&Value::string("completed")));
        assert!(outcome.get("text").is_some_and(|value| domain::is_text(
            Some(value),
            "How does README.md describe queue evidence? ## Files allowed - README.md"
        )));
        let status = output(session.dispatch_line("/status").await?)?;
        assert!(status.contains("Queue: 1/16 (paused)"));
        assert!(status.contains("Last queue outcome: completed: How does README.md"));
        assert_eq!(session.ask_queue, ["Keep second"]);
        let list = json(&output(session.dispatch_line("/queue list --json").await?)?)?;
        assert_eq!(list.get("readiness"), Some(&Value::string("paused")));
        assert_eq!(list.get("lastOutcome"), Some(&outcome));
        assert_eq!(session.ask_queue, ["Keep second"]);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_attempt_is_reported_without_restarting_it_or_losing_fifo()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        session
            .dispatch_line("/queue copy the repository from source to .git")
            .await?;
        session.dispatch_line("/queue Keep second").await?;
        let error = session
            .dispatch_line("/queue run")
            .await
            .err()
            .ok_or("Invalid queued copy did not fail")?;
        assert!(error.message.contains("protected directories"));
        assert_eq!(session.ask_queue, ["Keep second"]);
        assert_eq!(session.display.get("state"), Some(&Value::string("failed")));
        assert!(!session.can_drain_queue());
        let outcome = session.queue_outcome()?.ok_or("No queue outcome")?;
        assert_eq!(outcome.get("outcome"), Some(&Value::string("failed")));
        assert!(outcome.get("detail").is_some_and(|value| domain::is_text(
            Some(value),
            "Choose a new directory outside the source and protected directories."
        )));
        let status = output(session.dispatch_line("/status --offline").await?)?;
        assert!(status.contains("Queue: 1/16 (blocked (failed))"));
        assert!(status.contains("Last queue outcome: failed"));
        assert!(status.contains("protected directories"));
        let resumed = output(session.dispatch_line("/queue resume").await?)?;
        assert!(resumed.contains("blocked (failed)"));
        assert_eq!(session.ask_queue, ["Keep second"]);
        assert!(
            submit_line(&mut session, "/queue run", false)
                .await
                .is_err()
        );
        assert_eq!(session.display.get("state"), Some(&Value::string("failed")));
        assert_eq!(output(session.dispatch_line("").await?)?, "");
        assert_eq!(session.ask_queue, ["Keep second"]);
        session.dispatch_line("/queue clear").await?;
        assert!(
            submit_line(&mut session, "/queue run", false)
                .await
                .is_err()
        );
        assert_eq!(session.display.get("state"), Some(&Value::string("failed")));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_permission_and_clarification_are_visible_without_repeating_execution()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        session
            .dispatch_line("/queue copy the repository from source to destination")
            .await?;
        session.dispatch_line("/queue Keep second").await?;
        let action = output(session.dispatch_line("/queue run").await?)?;
        assert!(action.contains("Permission Required"));
        assert!(session.pending_permission.is_some());
        let outcome = session.queue_outcome()?.ok_or("No queue outcome")?;
        assert_eq!(outcome.get("outcome"), Some(&Value::string("waiting")));
        assert_eq!(outcome.get("detail"), Some(&Value::string("permission")));
        let status = output(session.dispatch_line("/status").await?)?;
        assert!(status.contains("waiting (permission)"));
        assert!(status.contains("Last queue outcome: waiting (permission)"));
        assert!(
            output(session.dispatch_line("/queue list").await?)?.contains("waiting (permission)")
        );
        assert!(session.pending_permission.is_some());
        assert!(session.dispatch_line("/queue run").await.is_err());
        assert_eq!(session.ask_queue, ["Keep second"]);
        assert!(session.decide_permission(false).await?.contains("Denied"));
        session.finish_queue_permission(Ok(false))?;
        assert_eq!(
            session.display.get("state"),
            Some(&Value::string("blocked"))
        );
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("outcome").cloned()),
            Some(Value::string("blocked"))
        );
        assert!(session.dispatch_line("/queue run").await.is_err());
        assert_eq!(session.ask_queue, ["Keep second"]);

        domain::put(&mut session.display, "state", Value::string("idle"))?;
        session.ask_queue.clear();
        session.dispatch_line("/queue Clarify this").await?;
        let action = output(session.dispatch_line("/queue run").await?)?;
        assert!(action.contains("Checkpoint saved privately"));
        assert!(session.pending_clarification.is_some());
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("outcome").cloned()),
            Some(Value::string("waiting"))
        );
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("detail").cloned()),
            Some(Value::string("clarification"))
        );
        assert!(session.ask_queue.is_empty());
        assert!(session.dispatch_line("/queue run").await.is_err());
        assert!(output(session.dispatch_line("/clarify cancel").await?)?.contains("cancelled"));
        assert!(session.pending_clarification.is_none());
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("outcome").cloned()),
            Some(Value::string("cancelled"))
        );
        assert_eq!(
            session.display.get("state"),
            Some(&Value::string("cancelled"))
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn last_outcome_redacts_late_secrets_and_empty_run_keeps_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        session.ask_queue.push("Later secret".to_owned());
        assert_eq!(
            session.take_next_queued_ask(true)?.as_deref(),
            Some("Later secret")
        );
        session.finish_queue_attempt(Ok(()))?;
        domain::put(
            &mut session.environment,
            "API_KEY",
            Value::string("Later secret"),
        )?;
        let outcome = session.queue_outcome()?.ok_or("No queue outcome")?;
        assert!(!outcome.json().contains("Later secret"));
        assert!(!ShellSession::format_queue_outcome(Some(&outcome)).contains("Later secret"));
        let empty = output(session.dispatch_line("/queue run").await?)?;
        assert_eq!(empty, "No Asks queued.\n");
        assert!(session.queue_outcome()?.is_some());
        let list = json(&output(session.dispatch_line("/queue list --json").await?)?)?;
        assert_eq!(list.get("readiness"), Some(&Value::string("ready")));
        assert!(
            list.get("lastOutcome")
                .is_some_and(|value| *value != Value::Null)
        );
        assert!(!list.json().contains("Later secret"));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_is_distinct_from_failure_and_keeps_remaining_asks()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_fixture, mut session) = Fixture::new()?;
        session.ask_queue = vec!["Cancelled ask".to_owned(), "Remaining".to_owned()];
        session.take_next_queued_ask(false)?;
        let cancellation = crate::cancel::Reason::Cancelled.error();
        session.finish_queue_attempt(Err(&cancellation))?;
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("outcome").cloned()),
            Some(Value::string("cancelled"))
        );
        assert_eq!(
            session.display.get("state"),
            Some(&Value::string("cancelled"))
        );
        assert_eq!(session.ask_queue, ["Remaining"]);
        assert!(session.check_queue_run().is_err());
        domain::put(&mut session.display, "state", Value::string("idle"))?;
        session.take_next_queued_ask(false)?;
        let timeout = crate::cancel::Reason::TaskTimeout(10).error();
        session.finish_queue_attempt(Err(&timeout))?;
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("outcome").cloned()),
            Some(Value::string("failed"))
        );
        assert_eq!(session.display.get("state"), Some(&Value::string("failed")));
        assert!(
            session
                .queue_outcome()?
                .is_some_and(|value| value.get("detail").is_some())
        );
        domain::put(&mut session.display, "state", Value::string("idle"))?;
        session.ask_queue.push("Planned ask".to_owned());
        session.take_next_queued_ask(false)?;
        session.pending_confirm = true;
        session.finish_queue_attempt(Ok(()))?;
        assert!(output(session.dispatch_line("/stop").await?)?.contains("cancelled"));
        assert_eq!(
            session
                .queue_outcome()?
                .and_then(|value| value.get("outcome").cloned()),
            Some(Value::string("cancelled"))
        );
        assert_eq!(
            session.display.get("state"),
            Some(&Value::string("cancelled"))
        );
        Ok(())
    }
}
