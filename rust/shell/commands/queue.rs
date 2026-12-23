use crate::json::Value;
use crate::shell::{ShellAction, ShellSession};
use crate::{Error, domain};

impl ShellSession {
    pub(super) async fn command_queue(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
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
                out.push_str(&format!("{}. {ask}\n", idx + 1));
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
        let position = |word: &str| {
            word.parse::<usize>()
                .ok()
                .filter(|n| (1..=self.ask_queue.len()).contains(n))
        };
        if let Some(num_str) = raw_args.strip_prefix("next ").map(str::trim) {
            if let Some(idx) = position(num_str) {
                let item = self.ask_queue.remove(idx - 1);
                let message = format!("Promoted queued Ask {idx} -> 1: {item}\n");
                self.ask_queue.insert(0, item);
                return Ok(ShellAction::Continue(message));
            }
            return Err(Error::type_error(
                "Use /queue next N with a valid queue position. Use /queue list.",
            ));
        }
        if let Some(move_args) = raw_args.strip_prefix("move ").map(str::trim) {
            let mut parts = move_args.split_whitespace();
            let from = parts.next().and_then(position);
            let to = parts.next().and_then(position);
            if let (Some(from), Some(to), None) = (from, to, parts.next()) {
                let item = self.ask_queue.remove(from - 1);
                let message = format!("Moved queued Ask {from} -> {to}: {item}\n");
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
                    return Ok(ShellAction::Continue(format!("Dropped {idx}. {removed}\n")));
                }
            }
        }
        if matches!(
            raw_args.split_whitespace().next(),
            Some("drop" | "next" | "move" | "pause" | "resume" | "list" | "run" | "clear")
        ) {
            return Err(Error::type_error(
                "Invalid queue command. Use /help queue for syntax.",
            ));
        }
        if raw_args.len() > 4096 || self.redact_text(raw_args)? != raw_args {
            return Err(Error::type_error(
                "Queued Ask is empty, longer than 4096 bytes, or contains secret material.",
            ));
        }
        if self.ask_queue.len() >= 16 {
            return Err(Error::type_error(
                "Ask queue is full (16). Use /queue drop N or /queue clear.",
            ));
        }
        self.ask_queue.push(raw_args.to_owned());
        let preview: String = raw_args.chars().take(120).collect();
        Ok(ShellAction::Continue(format!(
            "Queued Ask {}: {preview}\n",
            self.ask_queue.len()
        )))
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
                "Use /steer TEXT, /steer list, or /steer clear.",
            ));
        }
        if arg == "list" {
            let notes = match self.steering_inbox.lock() {
                Ok(guard) => guard.iter().cloned().collect::<Vec<_>>(),
                Err(poisoned) => poisoned.into_inner().iter().cloned().collect::<Vec<_>>(),
            };
            if notes.is_empty() {
                return Ok(ShellAction::Continue(
                    "No pending steering notes.\n".to_owned(),
                ));
            }
            let mut out = String::new();
            for (idx, note) in notes.iter().enumerate() {
                out.push_str(&format!("{}. {note}\n", idx + 1));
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
        if arg.len() > 2048 || self.redact_text(arg)? != arg {
            return Err(Error::type_error(
                "Steering note is longer than 2048 bytes or contains secret material.",
            ));
        }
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
