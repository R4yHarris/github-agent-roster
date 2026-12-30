use crate::Error;
use crate::json::Value;
use crate::seats::coder::SteeringInbox;
use crate::shell::session::AgentSnapshot;
use crate::shell::{ShellSession, clean_display, format_usage};
use crate::state::redaction;
use crate::text::Text;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};

pub fn route_live_run_line(
    raw_line: &str,
    steering_inbox: &SteeringInbox,
    live_queue: &Arc<Mutex<Vec<String>>>,
) -> Option<String> {
    route_busy(
        raw_line,
        steering_inbox,
        live_queue,
        &redaction::Config::default(),
        0,
    )
}

fn live_queue_outcome(display: &Value, config: &redaction::Config) -> String {
    let outcome = display
        .get("lastQueueOutcome")
        .map(|value| redaction::record(value, config));
    match outcome.transpose() {
        Ok(safe) => ShellSession::format_queue_outcome(safe.as_ref()),
        Err(_) => "Last queue outcome: unavailable".to_owned(),
    }
}

pub(in crate::shell) fn route_busy(
    raw_line: &str,
    steering_inbox: &SteeringInbox,
    live_queue: &Arc<Mutex<Vec<String>>>,
    config: &redaction::Config,
    queued: usize,
) -> Option<String> {
    LiveInput {
        display: &Value::Null,
        active_ask: None,
        last_seat: None,
        last_worktree: None,
        steering_inbox,
        queue: &mut live_queue.lock().unwrap_or_else(|e| e.into_inner()),
        offset: queued,
        paused: None,
        config,
    }
    .route(raw_line)
}

pub(in crate::shell) struct LiveQueue {
    pub(in crate::shell) active_ask: Option<String>,
    entries: Vec<String>,
    initial_len: usize,
    paused: bool,
}

impl LiveQueue {
    pub(in crate::shell) fn new(session: &ShellSession, taking_head: bool) -> Self {
        let entries = session
            .ask_queue
            .iter()
            .skip(usize::from(taking_head))
            .cloned()
            .collect::<Vec<_>>();
        Self {
            active_ask: None,
            initial_len: entries.len(),
            entries,
            paused: session.queue_paused,
        }
    }

    pub(in crate::shell) fn finish(&mut self, session: &mut ShellSession) {
        session.queue_paused = self.paused;
        session.ask_queue.extend(
            std::mem::take(&mut self.entries)
                .into_iter()
                .skip(self.initial_len),
        );
    }
}

struct LiveInput<'a> {
    display: &'a Value,
    active_ask: Option<&'a str>,
    last_seat: Option<&'a Value>,
    last_worktree: Option<&'a Path>,
    steering_inbox: &'a SteeringInbox,
    queue: &'a mut Vec<String>,
    offset: usize,
    paused: Option<&'a mut bool>,
    config: &'a redaction::Config,
}

impl LiveInput<'_> {
    fn safe(&self, text: &str) -> Result<String, Error> {
        let clean = crate::ask::strip_vt_and_controls(text);
        redaction::evidence(&Text::from(clean.as_str()), self.config).to_utf8()
    }

    fn snapshot(&self) -> AgentSnapshot<'_> {
        let steering = self
            .steering_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        self.snapshot_with_steering(steering)
    }

    fn snapshot_with_steering(&self, steering: usize) -> AgentSnapshot<'_> {
        let paused = self.paused.as_deref().copied().unwrap_or(false);
        AgentSnapshot {
            display: self.display,
            last_seat: self
                .display
                .get("lastMeasuredSeat")
                .filter(|seat| seat.as_string().is_some())
                .or(self.last_seat),
            last_worktree: self.last_worktree,
            queue_count: self.offset + self.queue.len(),
            queue_paused: paused,
            queue_readiness: if paused { "paused; running" } else { "running" },
            steering,
            config: self.config,
        }
    }

    fn counts(snapshot: &AgentSnapshot<'_>) -> String {
        format!(
            "[Running] Queue: {}/16 ({}) | Steering: {} pending | /steer TEXT, /queue TEXT, /agents tree, /stop",
            snapshot.queue_count, snapshot.queue_readiness, snapshot.steering,
        )
    }

    fn queue_list(&self, json: bool) -> Result<String, Error> {
        if json {
            let snapshot = self.snapshot();
            let asks = self
                .queue
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    Ok(Value::object(vec![
                        ("position", Value::Number((self.offset + i + 1) as f64)),
                        ("text", Value::string(&self.safe(text)?)),
                    ]))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let outcome = self
                .display
                .get("lastQueueOutcome")
                .map(|value| redaction::record(value, self.config))
                .transpose()?;
            return Ok(format!(
                "{}\n",
                Value::object(vec![
                    ("paused", Value::Boolean(snapshot.queue_paused)),
                    ("readiness", Value::string(snapshot.queue_readiness)),
                    ("asks", Value::Array(asks)),
                    ("lastOutcome", outcome.unwrap_or(Value::Null)),
                ])
                .json()
            ));
        }
        let mut out = format!("{}\n", Self::counts(&self.snapshot()));
        if self.queue.is_empty() && self.offset == 0 {
            out.push_str("No Asks queued.\n");
        }
        for (i, text) in self.queue.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", self.offset + i + 1, self.safe(text)?));
        }
        out.push_str(&format!(
            "{}\n",
            live_queue_outcome(self.display, self.config)
        ));
        Ok(out)
    }

    fn queue_command(&mut self, args: &str) -> Result<String, Error> {
        const IDLE: &str = "Use /queue list [--json], /queue show N or /queue pause|resume. Edit or run the queue when idle.\n";
        let mut words = args.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (None | Some("list"), None, _) => self.queue_list(false),
            (Some("list"), Some("--json"), None) => self.queue_list(true),
            (Some("list"), Some("--brief"), None) => {
                let snapshot = self.snapshot();
                let next = self
                    .queue
                    .first()
                    .filter(|_| self.offset == 0)
                    .map(|ask| self.safe(ask))
                    .transpose()?;
                let outcome = self
                    .display
                    .get("lastQueueOutcome")
                    .map(|value| redaction::record(value, self.config))
                    .transpose()?;
                Ok(ShellSession::brief_queue(
                    snapshot.queue_count,
                    snapshot.queue_readiness,
                    next.as_deref(),
                    outcome.as_ref(),
                ))
            }
            (Some("show"), Some(number), None) => {
                let Some(position) = number
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > self.offset && n <= self.offset + self.queue.len())
                else {
                    return Ok("Use /queue show N with a valid queue position.\n".to_owned());
                };
                let text = self
                    .queue
                    .get(position - self.offset - 1)
                    .ok_or_else(|| Error::type_error("Queue changed; use /queue list."))?;
                Ok(format!("Queued Ask {position}:\n{}\n", self.safe(text)?))
            }
            (Some(action @ ("pause" | "resume")), None, _) => {
                let Some(paused) = self.paused.as_deref_mut() else {
                    return Ok(
                        "Use /queue pause or resume in the attached terminal or when idle.\n"
                            .to_owned(),
                    );
                };
                *paused = action == "pause";
                let state = if *paused { "paused" } else { "resumed" };
                Ok(format!(
                    "Ask queue {state} ({} pending). Current run unchanged; all blockers still apply.\n",
                    self.queue.len()
                ))
            }
            (
                Some(
                    "pause" | "resume" | "clear" | "next" | "move" | "drop" | "run" | "list"
                    | "show" | "edit" | "duplicate" | "recall" | "steer",
                ),
                _,
                _,
            ) => Ok(IDLE.to_owned()),
            _ if args.starts_with("--") || args.len() > 4096 => {
                Ok("Use /queue TEXT (max 4096 bytes); edit the queue when idle.\n".to_owned())
            }
            _ => {
                let count = self.queue.len() + self.offset;
                if count >= 16 {
                    return Ok(
                        "[Queue full (16); use /queue drop N after current run]\n".to_owned()
                    );
                }
                self.queue.push(args.to_owned());
                let preview: String = args.chars().take(100).collect();
                Ok(format!("[Queued Ask #{}]: {preview}\n", count + 1))
            }
        }
    }

    fn route(&mut self, raw_line: &str) -> Option<String> {
        let clean = crate::attachments::strip_leaked_terminal_sequences(raw_line);
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(
            self.command(trimmed)
                .unwrap_or_else(|error| format!("{}\n", error.message)),
        )
    }

    fn command(&mut self, trimmed: &str) -> Result<String, Error> {
        let (name, args) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let args = args.trim();
        if name == "/ask" && args.starts_with("--") {
            if let Some(ask) = self.active_ask
                && matches!(args, "--last" | "--last --json")
            {
                let safe = self.safe(ask)?;
                return Ok(if args == "--last --json" {
                    format!(
                        "{}\n",
                        Value::object(vec![("text", Value::string(&safe))]).json()
                    )
                } else {
                    format!("Last Ask:\n{safe}\n")
                });
            }
            return Ok(
                "Ask controls are available when idle; use /status while running.\n".to_owned(),
            );
        }
        if matches!(name, "/agents" | "/processes") {
            return self.snapshot().live_agents(args);
        }
        if name == "/todos" {
            return crate::shell::commands::format_todos(self.display, args, self.config);
        }
        if trimmed == "/status" {
            let phase = clean_display(self.display.get("agentPhase"), "");
            let step = clean_display(self.display.get("agentStep"), "-");
            let phase = if phase.is_empty() {
                String::new()
            } else {
                format!(" | Step {step}: {phase}")
            };
            return self.safe(&format!(
                "{} | {}{phase} | {} | {}\n",
                clean_display(self.display.get("seat"), "shell orchestrator"),
                clean_display(self.display.get("state"), "running"),
                Self::counts(&self.snapshot()),
                live_queue_outcome(self.display, self.config),
            ));
        }
        if trimmed == "/usage" {
            return self.safe(&format_usage(
                self.display,
                None,
                crate::clock::now_milliseconds()? as f64,
            ));
        }
        if self.safe(trimmed)? != trimmed {
            return Ok(
                "[Not saved: input contains secret material or terminal controls]\n".to_owned(),
            );
        }
        if matches!(name, "/queue" | "/qs") {
            return self.queue_command(args);
        }
        if let Some(ask) = trimmed.strip_prefix("q:") {
            return self.queue_command(ask.trim());
        }
        let note = if name == "/steer" {
            let mut words = args.split_whitespace();
            match (words.next(), words.next(), words.next()) {
                (Some("list"), flag @ (None | Some("--json")), None) => {
                    let json = flag.is_some();
                    let (count, out) =
                        ShellSession::format_steering_list(self.steering_inbox, self.config, json)?;
                    if json {
                        return Ok(out);
                    }
                    let counts = Self::counts(&self.snapshot_with_steering(count));
                    return Ok(format!("{counts}\n{out}"));
                }
                (Some("clear"), None, _) => {
                    self.steering_inbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    return Ok("Pending steering notes cleared.\n".to_owned());
                }
                (Some("show"), Some(number), None) => {
                    let guard = self
                        .steering_inbox
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let index = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
                    return match index.and_then(|i| guard.get(i).map(|note| (i + 1, note))) {
                        Some((position, note)) => {
                            Ok(format!("Steering note {position}:\n{}\n", self.safe(note)?))
                        }
                        None => Ok("No pending steering note at that position.\n".to_owned()),
                    };
                }
                (Some("edit" | "drop" | "queue" | "list" | "clear" | "show"), _, _) => {
                    return Ok("Use /steer list [--json], /steer show N or /steer clear; other steering controls are available when idle.\n".to_owned());
                }
                _ => args,
            }
        } else {
            trimmed
        };
        if note.starts_with(['/', '!'])
            || (name == "/steer" && note.starts_with("--"))
            || note.is_empty()
            || note.len() > 2048
        {
            return Ok("[Busy] Use /steer TEXT (max 2048 bytes), /queue TEXT, /todos, /agents tree, /status or /stop.\n".to_owned());
        }
        let mut guard = self
            .steering_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.len() >= 16 {
            return Ok("[Steering full (16); use /steer clear]\n".to_owned());
        }
        guard.push_back(note.to_owned());
        let n = guard.len();
        let preview: String = note.chars().take(100).collect();
        Ok(format!(
            "[Steer #{n} queued -> next coder turn (or model decision in a shell Ask); Allowed Files & TASK.md unchanged]: {preview}\n"
        ))
    }
}

#[derive(Default)]
struct LiveTray {
    frame: String,
    rows: usize,
    interrupted: bool,
}

pub(in crate::shell) struct LiveDisplay {
    state: Mutex<Value>,
    tray: Mutex<LiveTray>,
}

impl LiveDisplay {
    fn new(state: Value) -> Self {
        Self {
            state: Mutex::new(state),
            tray: Mutex::default(),
        }
    }

    pub(in crate::shell) fn lock(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, Value>> {
        self.state.lock()
    }

    pub(in crate::shell) fn remember_frame(&self, frame: &str, rows: usize) {
        let mut tray = self.tray.lock().unwrap_or_else(|e| e.into_inner());
        frame.clone_into(&mut tray.frame);
        tray.rows = rows;
    }

    pub(in crate::shell) fn take_interruption(&self) -> bool {
        let mut tray = self.tray.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut tray.interrupted)
    }

    fn write_response(&self, out: &mut impl Write, message: &str) -> std::io::Result<()> {
        let mut tray = self.tray.lock().unwrap_or_else(|e| e.into_inner());
        tray.interrupted = true;
        if tray.frame.is_empty() {
            out.write_all(b"\r\n")?;
        } else {
            out.write_all(b"\r\x1b[2K")?;
            if tray.rows > 0 {
                write!(out, "\x1b[{}A\r\x1b[J", tray.rows)?;
            }
        }
        out.write_all(message.as_bytes())?;
        out.write_all(tray.frame.as_bytes())?;
        out.flush()
    }
}

pub(in crate::shell) struct LiveRunInputGuard {
    pub(in crate::shell) live_queue: Arc<Mutex<LiveQueue>>,
    pub(in crate::shell) display: Arc<LiveDisplay>,
    #[cfg(unix)]
    saved_stty: String,
    #[cfg(windows)]
    reader: std::process::Child,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LiveRunInputGuard {
    pub(in crate::shell) fn enter(
        session: &ShellSession,
        live_queue: Arc<Mutex<LiveQueue>>,
    ) -> Result<Option<Self>, Error> {
        use std::io::IsTerminal;
        use std::process::Stdio;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Ok(None);
        }
        let steering_inbox = session.steering_inbox.clone();
        let last_seat = session
            .last_measured_seat
            .as_ref()
            .and_then(|v| v.get("seat"))
            .cloned();
        let last_worktree = session
            .last_worktree
            .clone()
            .or_else(|| {
                session
                    .workspace_context
                    .as_ref()
                    .and_then(|context| context.worktree.clone())
            })
            .or_else(|| {
                crate::paths::repository_paths(&session.cwd)
                    .ok()
                    .map(|paths| paths.worktree)
            });
        let display = Arc::new(LiveDisplay::new(session.display.clone()));
        let busy_display = display.clone();
        let config = session.redaction_config()?;
        let cancellation = session.cancellation.clone();
        let failure = |e| Error::new("TerminalError", format!("Cannot enable live input: {e}"));
        #[cfg(unix)]
        let (saved_stty, mut input) = {
            let out = StdCommand::new("stty")
                .arg("-g")
                .stdin(Stdio::inherit())
                .output()
                .map_err(failure)?;
            let saved = String::from_utf8(out.stdout)
                .map_err(|_| Error::type_error("Invalid stty output"))?
                .trim()
                .to_owned();
            if !out.status.success()
                || saved.is_empty()
                || !StdCommand::new("stty")
                    .args(["-icanon", "-echo", "-isig", "min", "0", "time", "1"])
                    .stdin(Stdio::inherit())
                    .status()
                    .map_err(failure)?
                    .success()
            {
                return Err(Error::new(
                    "TerminalError",
                    "Cannot configure terminal input.",
                ));
            }
            (saved, std::io::stdin())
        };
        #[cfg(windows)]
        let (reader, mut input) = {
            let mut reader = StdCommand::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); while ($true) { $k=[Console]::ReadKey($true); if ($k.KeyChar -ne 0) { [Console]::Write($k.KeyChar) } }"])
                .stdin(Stdio::inherit()).stdout(Stdio::piped()).spawn().map_err(failure)?;
            let Some(input) = reader.stdout.take() else {
                let _ = reader.kill();
                reader.wait().map_err(failure)?;
                return Err(Error::new("TerminalError", "Missing console input pipe."));
            };
            (reader, input)
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop);
        let queue = live_queue.clone();
        let handle = std::thread::spawn(move || {
            let mut buf = [0_u8; 64];
            let mut line_buf = Vec::new();
            let mut overflow = false;
            while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                match input.read(&mut buf) {
                    Ok(0) if cfg!(windows) => break,
                    Ok(0) => continue,
                    Ok(n) => {
                        for &ch in &buf[..n] {
                            match ch {
                                b'\r' | b'\n' | 3 => {
                                    let submitted = std::mem::take(&mut line_buf);
                                    let msg = if ch == 3 || submitted == b"/stop" {
                                        match cancellation.cancel(crate::cancel::Reason::Cancelled)
                                        {
                                            Ok(_) => Some(
                                                "Cancellation requested; waiting for cleanup.\n"
                                                    .to_owned(),
                                            ),
                                            Err(e) => Some(format!("{}\n", e.message)),
                                        }
                                    } else if overflow {
                                        Some("Input too long; nothing queued.\n".to_owned())
                                    } else if let Ok(line) = std::str::from_utf8(&submitted) {
                                        let state = busy_display
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .clone();
                                        let mut pending =
                                            queue.lock().unwrap_or_else(|e| e.into_inner());
                                        let LiveQueue {
                                            entries,
                                            paused,
                                            active_ask,
                                            ..
                                        } = &mut *pending;
                                        LiveInput {
                                            display: &state,
                                            active_ask: active_ask.as_deref(),
                                            last_seat: last_seat.as_ref(),
                                            last_worktree: last_worktree.as_deref(),
                                            steering_inbox: &steering_inbox,
                                            queue: entries,
                                            paused: Some(paused),
                                            offset: 0,
                                            config: &config,
                                        }
                                        .route(line)
                                    } else {
                                        Some("Invalid UTF-8; nothing queued.\n".to_owned())
                                    };
                                    overflow = false;
                                    if let Some(msg) = msg {
                                        if let Err(error) = busy_display
                                            .write_response(&mut std::io::stdout().lock(), &msg)
                                        {
                                            eprintln!("Cannot display live status: {error}");
                                        }
                                    }
                                }
                                127 | 8 => {
                                    while line_buf.pop().is_some_and(|b| b & 0xc0 == 0x80) {}
                                }
                                c if c == b'\t' || !c.is_ascii_control() => {
                                    if line_buf.len() < 4112 {
                                        line_buf.push(c);
                                    } else {
                                        overflow = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("Live input stopped: {e}");
                        break;
                    }
                }
            }
        });
        Ok(Some(Self {
            live_queue,
            display,
            #[cfg(unix)]
            saved_stty,
            #[cfg(windows)]
            reader,
            stop,
            handle: Some(handle),
        }))
    }
}

impl Drop for LiveRunInputGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        #[cfg(windows)]
        {
            if let Err(e) = self.reader.kill().and_then(|()| self.reader.wait()) {
                eprintln!("Cannot stop live console reader: {e}");
            }
        }
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                eprintln!("Live console reader failed.");
            }
        }
        #[cfg(unix)]
        if !StdCommand::new("stty")
            .arg(&self.saved_stty)
            .stdin(std::process::Stdio::inherit())
            .status()
            .is_ok_and(|s| s.success())
        {
            eprintln!("Cannot restore terminal; run stty sane.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain;
    use crate::llm::control::Observer;
    use crate::shell::observer::ShellLiveObserver;
    use crate::state::files;

    #[tokio::test(flavor = "current_thread")]
    async fn live_tree_follows_observed_seats_and_does_not_dispatch_child_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut display = Value::object(vec![
            ("model", Value::string("served-model")),
            ("agentPhase", Value::string("previous step")),
            ("agentStep", Value::Number(8.0)),
            (
                "waves",
                Value::Array(vec![Value::object(vec![
                    ("issue", Value::Number(42.0)),
                    ("wave", Value::Number(2.0)),
                    ("seat", Value::string("reviewer")),
                    ("state", Value::string("waiting")),
                    ("model", Value::string("private-example")),
                    ("pid", Value::Number(99.0)),
                ])]),
            ),
        ]);
        let shared = Arc::new(LiveDisplay::new(display.clone()));
        let mut measured = None;
        let mut reason = None;
        let mut visible = false;
        let mut bars = 0;
        let mut observer = ShellLiveObserver::new(
            &mut display,
            &mut measured,
            &mut reason,
            &[],
            false,
            false,
            false,
            false,
            &mut visible,
            &mut bars,
            None,
        );
        observer.busy_display = Some(shared.clone());
        let config = redaction::Config {
            environment: Value::object(vec![("API_KEY", Value::string("private-example"))]),
            ..Default::default()
        };
        let inbox = crate::seats::coder::new_steering_inbox();
        inbox
            .lock()
            .map_err(|_| "lock")?
            .push_back("note".to_owned());
        let mut queue = vec!["first".to_owned()];
        let mut paused = true;
        let mut inspect = |line: &str| -> Result<String, Box<dyn std::error::Error>> {
            let state = shared.lock().map_err(|_| "lock")?;
            LiveInput {
                display: &state,
                active_ask: Some("Implement A\nprivate-example"),
                last_seat: Some(&Value::string("planner")),
                last_worktree: None,
                steering_inbox: &inbox,
                queue: &mut queue,
                offset: 0,
                paused: Some(&mut paused),
                config: &config,
            }
            .route(line)
            .ok_or_else(|| "missing live response".into())
        };
        assert!(inspect("/status")?.contains("shell orchestrator | running"));
        assert_eq!(
            inspect("/ask --last")?,
            "Last Ask:\nImplement A\n[redacted]\n"
        );
        assert_eq!(
            inspect("/ask --last --json")?,
            "{\"text\":\"Implement A\\n[redacted]\"}\n"
        );
        assert!(inspect("/ask --reuse")?.contains("when idle"));
        assert!(inspect("/agents tree")?.contains("Active: shell orchestrator | running"));
        assert_eq!(inspect("/todos --json")?, "{\"checklist\":null}\n");
        let checks = Value::object(vec![
            ("done", Value::Number(1.0)),
            ("total", Value::Number(4.0)),
            (
                "items",
                Value::Array(
                    ["done", "in_progress", "blocked", "pending"]
                        .iter()
                        .enumerate()
                        .map(|(i, status)| {
                            Value::object(vec![
                                ("id", Value::Number((i + 1) as f64)),
                                ("status", Value::string(status)),
                                (
                                    "check",
                                    Value::string("Review \x1b[31mprivate-example\x1b[0m\nhere"),
                                ),
                                ("evidence", Value::string("internal only")),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]);
        observer
            .emit(Value::object(vec![
                ("type", Value::string("seat-tool")),
                ("seat", Value::string("coder")),
                ("acceptance", checks),
                ("name", Value::string("run_test")),
                ("worktree", Value::string(r"D:\private-example\issue-42")),
            ]))
            .await?;
        let todos = inspect("/todos")?;
        assert!(todos.contains("Coder checks: 1/4 done") && todos.contains("not a review verdict"));
        for expected in [
            "1. [done]",
            "2. [in progress]",
            "3. [blocked]",
            "4. [pending]",
        ] {
            assert!(
                todos.contains(&format!("{expected} Review [redacted] here")),
                "{todos}"
            );
        }
        assert_eq!(inspect("/todos clear")?, "Use /todos [--json].\n");
        assert_eq!(
            shared.lock().map_err(|_| "lock")?.get("checklist"),
            Some(&Value::string("1/4"))
        );
        let tree = inspect("/agents tree")?;
        for expected in [
            "Active: coder | testing",
            "Phase: testing | Elapsed: ",
            "Last measured seat: planner",
            "#42 wave:2 | reviewer | waiting",
            "Queue: 1/16 (paused; running)",
            "Steering: 1 pending",
            "issue-42",
            "current run only",
        ] {
            assert!(tree.contains(expected), "{tree}");
        }
        assert!(!tree.contains("Elapsed: -") && !tree.contains("previous step"));
        assert!(!tree.contains("private-example"));
        observer
            .emit(Value::object(vec![
                ("type", Value::string("seat-start")),
                ("seat", Value::string("reviewer")),
            ]))
            .await?;
        let report = inspect("/todos --json")?;
        for sensitive in ["private-example", "internal only", "evidence", "\\u001b"] {
            assert!(!report.contains(sensitive) && !todos.contains(sensitive));
        }
        let report = crate::json::parse(&Text::from(report.trim()))?;
        let checks = report.get("checklist").ok_or("missing checks")?;
        assert_eq!(domain::safe_integer(checks.get("done")), Some(1));
        let rows = checks
            .get("items")
            .and_then(domain::items)
            .ok_or("missing items")?;
        assert_eq!(rows.len(), 4);
        assert!(domain::is_text(
            rows.get(1).and_then(|row| row.get("status")),
            "in_progress"
        ));
        let json = inspect("/processes --json")?;
        assert!(!json.contains("private-example") && !json.contains("\"pid\""));
        let parsed = crate::json::parse(&Text::from(json.trim()))?;
        assert!(domain::is_text(parsed.get("seat"), "reviewer"));
        assert!(domain::is_text(parsed.get("phase"), "reviewing"));
        assert!(domain::is_text(parsed.get("worktreeSource"), "observed"));
        assert_eq!(
            parsed
                .get("children")
                .and_then(domain::items)
                .map(<[Value]>::len),
            Some(1)
        );
        assert!(inspect("/processes --json show 42")?.contains("when idle"));
        assert!(inspect("/agents stop 42")?.contains("Use /agents"));
        assert_eq!(queue, ["first"]);
        assert_eq!(*inbox.lock().map_err(|_| "lock")?, ["note"]);
        Ok(())
    }

    #[test]
    fn live_steering_lists_accept_full_notes_but_refuse_oversized_snapshots()
    -> Result<(), Box<dyn std::error::Error>> {
        let inbox = crate::seats::coder::new_steering_inbox();
        let queue = Arc::new(Mutex::new(Vec::new()));
        let send = |line| route_live_run_line(line, &inbox, &queue).ok_or("missing live response");
        let note = "é".repeat(1024);
        inbox.lock().map_err(|_| "lock")?.resize(16, note.clone());
        let list = send("/steer list")?;
        assert!(list.contains("Steering: 16 pending"));
        assert!(list.ends_with(&format!("\n16. {note}\n")));
        inbox
            .lock()
            .map_err(|_| "lock")?
            .push_back("extra".to_owned());
        assert!(send("/steer list --json")?.starts_with("Cannot list"));
        assert!(send("/steer clear")?.contains("cleared"));
        inbox
            .lock()
            .map_err(|_| "lock")?
            .push_back(format!("{note}!"));
        assert!(send("/steer list")?.starts_with("Cannot list"));
        assert_eq!(inbox.lock().map_err(|_| "lock")?.len(), 1);
        Ok(())
    }

    #[test]
    fn live_queue_omits_active_head_preserves_order_and_applies_pause_after_join()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = crate::paths::absolute(
            &Path::new("target").join(format!("live-queue-{}", files::nonce()?)),
        )?;
        files::create_private_directories(&root)?;
        let environment = Value::object(vec![
            ("API_KEY", Value::string("private-example")),
            (
                "ROSTER_MACHINE_HOME",
                Value::string(root.to_str().ok_or("fixture path")?),
            ),
        ]);
        let mut session = ShellSession::new(&root, &root, &environment, false)?;
        let config = session.redaction_config()?;
        session.ask_queue = vec![
            "running ask".to_owned(),
            "First\nprivate-example".to_owned(),
        ];
        let mut pending = LiveQueue::new(&session, true);
        assert_eq!(
            session.take_next_queued_ask(true)?.as_deref(),
            Some("running ask")
        );
        let mut send = |line: &str| {
            LiveInput {
                display: &session.display,
                active_ask: pending.active_ask.as_deref(),
                last_seat: None,
                last_worktree: None,
                steering_inbox: &session.steering_inbox,
                queue: &mut pending.entries,
                paused: Some(&mut pending.paused),
                offset: 0,
                config: &config,
            }
            .route(line)
            .ok_or("missing live response")
        };
        assert!(send("/qs Second")?.contains("#2"));
        assert!(send("/queue pause")?.contains("paused"));
        let brief = send("/queue list --brief")?;
        assert!(
            brief.contains("Queue: 2/16 (paused; running)")
                && brief.contains("Next Ask: First [redacted]")
        );
        assert!(!brief.contains("Second") && !brief.contains("private-example"));
        let list = send("/queue list")?;
        assert!(list.contains("1. First\n[redacted]\n2. Second"));
        assert!(list.contains("Last queue outcome: started: running ask"));
        assert!(!list.contains("private-example"));
        assert_eq!(send("/qs show 2")?, "Queued Ask 2:\nSecond\n");
        assert!(!send("/queue show 1")?.contains("private-example"));
        assert!(send("/queue show 0")?.contains("valid queue position"));
        let json = send("/qs list --json")?;
        assert!(!json.contains("private-example"));
        let parsed = crate::json::parse(&Text::from(json.trim()))?;
        assert_eq!(parsed.get("paused"), Some(&Value::Boolean(true)));
        assert_eq!(
            parsed
                .get("asks")
                .and_then(domain::items)
                .map(<[Value]>::len),
            Some(2)
        );
        for command in [
            "/queue steer 1",
            "/qs steer 1",
            "q:steer 1",
            "/steer queue 1",
            "/ask --future",
            "/queue run",
            "/queue clear",
            "/steer list extra",
            "/steer list --json extra",
            "/steer list --unknown",
            "/steer edit 1 changed",
            "/steer drop 1",
            "/steer show 1 extra",
            "/steer clear extra",
            "/queue pause extra",
        ] {
            assert!(send(command)?.contains("when idle"), "{command}");
        }
        assert!(!session.queue_paused);
        assert!(
            session
                .steering_inbox
                .lock()
                .map_err(|_| "lock")?
                .is_empty()
        );
        pending.finish(&mut session);
        assert!(session.queue_paused && !session.can_drain_queue());
        assert_eq!(session.ask_queue, ["First\nprivate-example", "Second"]);
        let mut pending = LiveQueue::new(&session, false);
        session.pending_secret = Some("API_KEY".to_owned());
        let mut input = LiveInput {
            display: &session.display,
            active_ask: pending.active_ask.as_deref(),
            last_seat: None,
            last_worktree: None,
            steering_inbox: &session.steering_inbox,
            queue: &mut pending.entries,
            paused: Some(&mut pending.paused),
            offset: 0,
            config: &config,
        };
        assert!(
            input
                .route("/qs resume")
                .is_some_and(|s| s.contains("resumed"))
        );
        pending.finish(&mut session);
        assert!(!session.queue_paused && !session.can_drain_queue());
        assert_eq!(session.ask_queue.len(), 2);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn live_response_restores_one_tray_and_breaks_stream_replacement() -> Result<(), Error> {
        let display = LiveDisplay::new(Value::Null);
        display.remember_frame("rail\nsteer> ", 1);
        let mut output = Vec::new();
        display
            .write_response(&mut output, "queued\n")
            .map_err(|error| Error::new("TestError", error.to_string()))?;
        assert_eq!(output, b"\r\x1b[2K\x1b[1A\r\x1b[Jqueued\nrail\nsteer> ");
        assert!(display.take_interruption());
        assert!(!display.take_interruption());
        Ok(())
    }

    #[test]
    fn live_queue_outcome_is_bounded_and_redacted() -> Result<(), Error> {
        let config = redaction::Config {
            environment: Value::object(vec![("API_KEY", Value::string("private-example"))]),
            ..Default::default()
        };
        let display = Value::object(vec![(
            "lastQueueOutcome",
            Value::object(vec![
                ("outcome", Value::string("waiting")),
                ("text", Value::string("private-example")),
                ("detail", Value::string("permission")),
            ]),
        )]);
        let out = live_queue_outcome(&display, &config);
        assert!(out.contains("Last queue outcome: waiting (permission)"));
        assert!(!out.contains("private-example"));
        assert!(!out.contains('\n'));
        assert_eq!(
            live_queue_outcome(&Value::object(Vec::new()), &config),
            "Last queue outcome: -"
        );
        let display = Value::object(vec![(
            "lastQueueOutcome",
            Value::object(vec![
                ("outcome", Value::string("started")),
                ("text", Value::string(&"x".repeat(200))),
            ]),
        )]);
        assert_eq!(
            live_queue_outcome(&display, &config),
            format!("Last queue outcome: started: {}", "x".repeat(120))
        );
        Ok(())
    }
}
