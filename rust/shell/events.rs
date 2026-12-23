use crate::json::Value;
use crate::{MAX_SAFE_INTEGER, domain};

#[derive(Debug, Clone)]
struct PendingToolEvent {
    name: String,
    target: String,
    count: u64,
}

#[derive(Debug, Clone)]
pub struct EventSink {
    phase: Option<String>,
    finish_reason: Option<String>,
    current: Option<PendingToolEvent>,
    dirty: bool,
    last_tool_at: f64,
    written: Vec<String>,
    streaming: bool,
    coalesce_ms: f64,
    emitted: Vec<Value>,
}

impl EventSink {
    pub fn new(coalesce_ms: f64) -> Self {
        Self {
            phase: None,
            finish_reason: None,
            current: None,
            dirty: false,
            last_tool_at: f64::NEG_INFINITY,
            written: Vec::new(),
            streaming: false,
            coalesce_ms,
            emitted: Vec::new(),
        }
    }

    pub fn phase(&self) -> Option<&str> {
        self.phase.as_deref()
    }

    pub fn take_emitted(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.emitted)
    }

    fn send(&mut self, event: Value) {
        if let Some(kind) = event
            .get("kind")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        {
            if ["phase", "tool", "verdict", "wait"].contains(&kind.as_str()) {
                self.streaming = false;
            }
        }
        self.emitted.push(event);
    }

    pub fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(current) = self.current.clone() else {
            return;
        };
        self.dirty = false;
        self.send(Value::object(vec![
            ("kind", Value::string("tool")),
            ("name", Value::string(&current.name)),
            ("target", Value::string(&current.target)),
            ("count", Value::Number(current.count as f64)),
        ]));
    }

    fn send_phase(&mut self, name: Option<&str>, issue: Option<u64>) {
        let Some(name) = name.filter(|s| !s.is_empty()) else {
            return;
        };
        if self.phase.as_deref() == Some(name) {
            return;
        }
        self.phase = Some(name.to_owned());
        self.flush();
        self.current = None;
        self.send(Value::object(vec![
            ("kind", Value::string("phase")),
            (
                "issue",
                issue.map_or(Value::Null, |n| Value::Number(n as f64)),
            ),
            ("phase", Value::string(name)),
        ]));
    }

    fn record_tool(&mut self, name: &str, target: &str, now_ms: f64) {
        if let Some(cur) = &mut self.current {
            if cur.name == name && cur.target == target {
                cur.count += 1;
            } else {
                self.flush();
                self.current = Some(PendingToolEvent {
                    name: name.to_owned(),
                    target: target.to_owned(),
                    count: 1,
                });
            }
        } else {
            self.flush();
            self.current = Some(PendingToolEvent {
                name: name.to_owned(),
                target: target.to_owned(),
                count: 1,
            });
        }
        self.dirty = true;
        if now_ms - self.last_tool_at >= self.coalesce_ms {
            self.last_tool_at = now_ms;
            self.flush();
        }
    }

    fn record_verdict(&mut self, result: &str, issue: Option<u64>) {
        self.flush();
        let files_val = if self.written.is_empty() {
            Value::Null
        } else {
            Value::Array(self.written.iter().map(|s| Value::string(s)).collect())
        };
        let phase_val = self.phase.as_deref().map_or(Value::Null, Value::string);
        let reason_val = self
            .finish_reason
            .as_deref()
            .map_or(Value::Null, Value::string);
        self.send(Value::object(vec![
            ("kind", Value::string("verdict")),
            (
                "issue",
                issue.map_or(Value::Null, |n| Value::Number(n as f64)),
            ),
            ("phase", phase_val),
            ("verdict", Value::string(result)),
            ("reason", reason_val),
            ("files", files_val),
        ]));
        self.written.clear();
        self.current = None;
        self.phase = None;
    }

    pub fn receive(&mut self, event: &Value, issue: Option<u64>, now_ms: f64) {
        let Some(event_type) = event
            .get("type")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        else {
            return;
        };
        let count_val = |v: Option<&Value>| -> Value {
            match v {
                Some(Value::Number(n))
                    if n.is_finite()
                        && *n >= 0.0
                        && n.fract() == 0.0
                        && *n <= MAX_SAFE_INTEGER as f64 =>
                {
                    Value::Number(*n)
                }
                _ => Value::Null,
            }
        };
        match event_type.as_str() {
            "seat-start" => {
                self.written.clear();
                self.current = None;
                let seat_phase = match event
                    .get("seat")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .as_deref()
                {
                    Some("planner") => Some("plan"),
                    Some("coder") => Some("draft"),
                    Some("reviewer") => Some("review"),
                    _ => None,
                };
                self.send_phase(seat_phase, issue);
            }
            "seat" => {
                let seat = event
                    .get("seat")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                let status = event
                    .get("status")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                if (seat == "coder" && status == "finalizing") || seat == "reviewer" {
                    self.send_phase(Some("review"), issue);
                }
            }
            "tool" | "seat-tool" => {
                if let Some(seat) = event
                    .get("seat")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                {
                    let seat_phase = match seat.as_str() {
                        "planner" => Some("plan"),
                        "coder" => Some("draft"),
                        "reviewer" => Some("review"),
                        _ => None,
                    };
                    self.send_phase(seat_phase, issue);
                }
                let name = event
                    .get("name")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                let target = event
                    .get("path")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                if name == "run_test" {
                    self.send_phase(Some("test"), issue);
                }
                self.record_tool(&name, &target, now_ms);
            }
            "wrote" => {
                if let Some(p) = event
                    .get("path")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                {
                    if !self.written.contains(&p) {
                        self.written.push(p);
                    }
                }
            }
            "waiting" => {
                self.flush();
                let seconds = domain::safe_integer(event.get("elapsedSeconds")).unwrap_or(0);
                let local = event.get("local") == Some(&Value::Boolean(true));
                self.send(Value::object(vec![
                    ("kind", Value::string("wait")),
                    ("seconds", Value::Number(seconds as f64)),
                    ("local", Value::Boolean(local)),
                ]));
            }
            "completion" | "finish-reason" => {
                self.finish_reason = event
                    .get("reason")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok());
            }
            "http" => {
                if !domain::is_text(event.get("phase"), "start") {
                    return;
                }
                self.streaming = false;
                let thinking = match event.get("thinking") {
                    Some(Value::Boolean(b)) => Value::Boolean(*b),
                    _ => Value::Null,
                };
                self.emitted.push(Value::object(vec![
                    ("kind", Value::string("usage")),
                    ("thinking", thinking),
                    ("maxTokens", count_val(event.get("maxTokens"))),
                ]));
            }
            "delta" => {
                let Some(text) = event
                    .get("text")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                if !self.streaming {
                    self.flush();
                }
                let start = !self.streaming;
                self.streaming = true;
                self.send(Value::object(vec![
                    ("kind", Value::string("delta")),
                    ("text", Value::string(&text)),
                    ("start", Value::Boolean(start)),
                ]));
            }
            "seat-measurement" => {
                let finish_reason = event
                    .get("finishReason")
                    .and_then(Value::as_string)
                    .cloned()
                    .map_or(Value::Null, Value::String);
                self.emitted.push(Value::object(vec![
                    ("kind", Value::string("usage")),
                    ("input", count_val(event.get("input"))),
                    ("output", count_val(event.get("output"))),
                    ("contextMax", count_val(event.get("contextMax"))),
                    ("finishReason", finish_reason),
                ]));
            }
            "usage" => {
                self.emitted.push(Value::object(vec![
                    ("kind", Value::string("usage")),
                    ("input", count_val(event.get("input"))),
                    ("output", count_val(event.get("output"))),
                    ("cached", count_val(event.get("cached"))),
                ]));
            }
            "seat-end" => {
                if let Some(verdict) = event
                    .get("verdict")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .filter(|s| !s.is_empty())
                {
                    let v = if verdict == "pass" { "pass" } else { "fail" };
                    self.record_verdict(v, issue);
                } else {
                    self.flush();
                }
            }
            "seat-error" => {
                self.record_verdict("fail", issue);
            }
            _ => {}
        }
    }
}
