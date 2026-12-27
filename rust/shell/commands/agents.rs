use crate::json::Value;
use crate::shell::{ShellAction, ShellSession, clean_display};
use crate::{Error, domain};

fn child_rows(display: &Value) -> Vec<Value> {
    display
        .get("waves")
        .and_then(domain::items)
        .unwrap_or(&[])
        .iter()
        .map(|row| {
            Value::object(vec![
                (
                    "issue",
                    domain::safe_integer(row.get("issue"))
                        .map_or(Value::Null, |number| Value::Number(number as f64)),
                ),
                (
                    "wave",
                    domain::safe_integer(row.get("wave"))
                        .map_or(Value::Null, |number| Value::Number(number as f64)),
                ),
                ("seat", Value::string(&clean_display(row.get("seat"), "-"))),
                (
                    "state",
                    Value::string(&clean_display(row.get("state"), "-")),
                ),
                (
                    "model",
                    Value::string(&clean_display(row.get("model"), "-")),
                ),
            ])
        })
        .collect()
}

impl ShellSession {
    pub(super) fn command_agents(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let mut tree = false;
        let mut json = false;
        let mut mode = false;
        for word in raw_args.split_whitespace() {
            match word {
                "status" if !mode => mode = true,
                "tree" if !mode => {
                    mode = true;
                    tree = true;
                }
                "--json" if !json => json = true,
                _ => {
                    return Err(Error::type_error(
                        "Use /agents [status|tree] [--json] or /processes.",
                    ));
                }
            }
        }
        let state = clean_display(self.display.get("state"), "idle");
        let active = self.display.get("busy") == Some(&Value::Boolean(true))
            || matches!(
                state.as_str(),
                "running" | "planning" | "drafting" | "testing" | "reviewing" | "waiting"
            );
        let seat = if active {
            clean_display(self.display.get("seat"), "-")
        } else {
            "-".to_owned()
        };
        let last_seat = self
            .last_measured_seat
            .as_ref()
            .and_then(|value| value.get("seat"))
            .map(|value| clean_display(Some(value), "-"))
            .unwrap_or_else(|| "-".to_owned());
        let model = clean_display(self.display.get("model"), "-");
        let worktree = self
            .last_worktree
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "-".to_owned());
        let steering = self
            .steering_inbox
            .lock()
            .map_err(|_| Error::new("Error", "Cannot inspect steering notes"))?
            .len();
        let queue_readiness = self.queue_readiness();
        let queue_outcome = self.queue_outcome()?;
        let children = child_rows(&self.display);
        if json {
            let value = Value::object(vec![
                (
                    "topology",
                    Value::Array(
                        ["planner", "coder", "reviewer"]
                            .into_iter()
                            .map(Value::string)
                            .collect(),
                    ),
                ),
                ("active", Value::Boolean(active)),
                ("seat", Value::string(&seat)),
                ("lastSeat", Value::string(&last_seat)),
                ("state", Value::string(&state)),
                ("model", Value::string(&model)),
                ("worktree", Value::string(&worktree)),
                (
                    "queue",
                    Value::object(vec![
                        ("count", Value::Number(self.ask_queue.len() as f64)),
                        ("paused", Value::Boolean(self.queue_paused)),
                        ("readiness", Value::string(&queue_readiness)),
                        ("lastOutcome", queue_outcome.clone().unwrap_or(Value::Null)),
                    ]),
                ),
                ("steering", Value::Number(steering as f64)),
                ("children", Value::Array(children)),
            ]);
            return Ok(ShellAction::Continue(format!(
                "{}\n",
                self.redact_text(&value.json())?
            )));
        }
        let mut out = format!(
            "Agents (native sequential seats)\nTopology: planner -> coder -> reviewer\nActive: {} | {state}\nLast measured seat: {last_seat}\nModel: {model}\nWorktree: {worktree}\nQueue: {}/16 ({}) | Steering: {steering} pending\nChildren: {} observed\n",
            if active { seat.as_str() } else { "none" },
            self.ask_queue.len(),
            queue_readiness,
            children.len(),
        );
        out.push_str(&format!(
            "{}\n",
            Self::format_queue_outcome(queue_outcome.as_ref())
        ));
        if tree {
            if children.is_empty() {
                out.push_str("No child waves observed in this session.\n");
            } else {
                out.push_str("Children (observed issue waves):\n");
                for child in children {
                    let issue = clean_display(child.get("issue"), "-");
                    let wave = clean_display(child.get("wave"), "-");
                    let seat = clean_display(child.get("seat"), "-");
                    let state = clean_display(child.get("state"), "-");
                    let model = clean_display(child.get("model"), "-");
                    out.push_str(&format!(
                        "  #{issue} wave:{wave} | {seat} | {state} | {model}\n"
                    ));
                }
            }
        }
        out.push_str("Use /status, /worktrees or /stop. No separate agent runtime or OS PID list is started.\n");
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }
}
