use crate::json::Value;
use crate::shell::{ShellAction, ShellSession};
use crate::{Error, domain};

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
    fn validate_queue_text(&self, text: &str) -> Result<(), Error> {
        if text.is_empty() || text.len() > 4096 || self.redact_text(text)? != text {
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
        if text.is_empty() || text.len() > 2048 || self.redact_text(text)? != text {
            return Err(Error::type_error(
                "Steering note is empty, longer than 2048 bytes, or contains secret material.",
            ));
        }
        Ok(())
    }

    pub(super) async fn command_queue(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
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
                    ("asks", Value::Array(asks)),
                ])
                .json()
            )));
        }
        if raw_args.is_empty() || raw_args == "list" {
            if self.ask_queue.is_empty() {
                return Ok(ShellAction::Continue("No Asks queued.\n".to_owned()));
            }
            let mut out = if self.queue_paused {
                String::from("[Queue paused — use /queue resume or /queue run]\n")
            } else {
                String::new()
            };
            for (idx, ask) in self.ask_queue.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", idx + 1, self.redact_text(ask)?));
            }
            return Ok(ShellAction::Continue(out));
        }
        if raw_args == "clear" {
            self.ask_queue.clear();
            return Ok(ShellAction::Continue("Ask queue cleared.\n".to_owned()));
        }
        if raw_args == "pause" {
            self.queue_paused = true;
            return Ok(ShellAction::Continue(format!(
                "Ask queue paused ({} pending). Use /queue resume or /queue run.\n",
                self.ask_queue.len()
            )));
        }
        if raw_args == "resume" {
            self.queue_paused = false;
            return Ok(ShellAction::Continue(format!(
                "Ask queue resumed ({} pending).\n",
                self.ask_queue.len()
            )));
        }
        if raw_args == "run" {
            if self.pending_confirm || self.pending_clarification.is_some() {
                return Err(Error::type_error(
                    "Resolve the plan or clarification before starting another Ask.",
                ));
            }
            if self.ask_queue.is_empty() {
                return Ok(ShellAction::Continue("No Asks queued.\n".to_owned()));
            }
            let next = self.ask_queue.remove(0);
            let out = self.run_queued_ask(&next).await?;
            return Ok(ShellAction::Continue(format!(
                "Starting queued Ask: {next}\n{out}"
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
            domain::put(&mut self.display, "state", Value::string("idle"))?;
            return Ok(ShellAction::Continue("Run cancelled.\n".to_owned()));
        }
        Ok(ShellAction::Continue("No active run.\n".to_owned()))
    }

    pub(super) fn command_steer(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let arg = raw_args.trim();
        if arg.is_empty() {
            return Err(Error::type_error(
                "Use /steer TEXT, /steer list, /steer show N, /steer edit N TEXT, /steer drop N, or /steer clear.",
            ));
        }
        if arg == "list" || arg == "list --json" {
            let notes = match self.steering_inbox.lock() {
                Ok(guard) => guard.iter().cloned().collect::<Vec<_>>(),
                Err(poisoned) => poisoned.into_inner().iter().cloned().collect::<Vec<_>>(),
            };
            if arg == "list --json" {
                let notes = notes
                    .iter()
                    .enumerate()
                    .map(|(index, note)| {
                        Ok(Value::object(vec![
                            ("position", Value::Number((index + 1) as f64)),
                            ("text", Value::string(&self.redact_text(note)?)),
                        ]))
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                return Ok(ShellAction::Continue(format!(
                    "{}\n",
                    Value::object(vec![("notes", Value::Array(notes))]).json()
                )));
            }
            if notes.is_empty() {
                return Ok(ShellAction::Continue(
                    "No pending steering notes.\n".to_owned(),
                ));
            }
            let mut out = String::new();
            for (idx, note) in notes.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", idx + 1, self.redact_text(note)?));
            }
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
            Some("show" | "edit" | "drop")
        ) {
            return Err(Error::type_error(
                "Invalid steering command. Use /help steer.",
            ));
        }
        self.validate_steering_text(arg)?;
        let mut guard = self
            .steering_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 16 {
            return Err(Error::type_error("Steering full (16); use /steer clear."));
        }
        guard.push_back(arg.to_owned());
        let count = guard.len();
        let preview: String = arg.chars().take(120).collect();
        Ok(ShellAction::Continue(format!(
            "Queued steering note #{count} (applies on next coder turn; Allowed Files and TASK.md remain unchanged): {preview}\n"
        )))
    }
}
