use crate::Error;
use crate::json::Value;
use crate::shell::{ShellSession, clean_display, format_usage};
use crate::state::redaction;
use crate::text::Text;
use std::io::{Read, Write};
use std::process::Command as StdCommand;

pub fn route_live_run_line(
    raw_line: &str,
    steering_inbox: &crate::seats::coder::SteeringInbox,
    live_queue: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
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
    let line = ShellSession::format_queue_outcome(display.get("lastQueueOutcome"));
    redaction::evidence(&Text::from(line.as_str()), config)
        .to_utf8()
        .unwrap_or_else(|_| "Last queue outcome: unavailable".to_owned())
}

pub(in crate::shell) fn route_busy(
    raw_line: &str,
    steering_inbox: &crate::seats::coder::SteeringInbox,
    live_queue: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    config: &redaction::Config,
    queued: usize,
) -> Option<String> {
    let clean = crate::attachments::strip_leaked_terminal_sequences(raw_line);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(
        trimmed,
        "/status" | "/queue" | "/queue list" | "/qs" | "/qs list" | "/steer list"
    ) {
        let count = live_queue.lock().unwrap_or_else(|e| e.into_inner()).len() + queued;
        let notes = steering_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        return Some(format!(
            "[Running] Queue: {count}/16 | Steering: {notes} pending | /steer TEXT, /queue TEXT, /stop\n"
        ));
    }
    if trimmed == "/steer list --json" {
        return Some(
            "Use /steer list for live counts; --json is available when idle.\n".to_owned(),
        );
    }
    if trimmed.starts_with("/ask ")
        && matches!(
            trimmed.split_whitespace().nth(1),
            Some("--last" | "--reuse")
        )
    {
        return Some(
            "Last Ask inspection and reuse are available when idle; use /status while running.\n"
                .to_owned(),
        );
    }
    if trimmed.starts_with("/agents show ") || trimmed.starts_with("/processes show ") {
        return Some(
            "Child worktree inspection is available when idle; use /status while running.\n"
                .to_owned(),
        );
    }
    let input = Text::from(trimmed);
    if redaction::evidence(&input, config) != input {
        return Some("[Not saved: input contains secret material]\n".to_owned());
    }
    if let Some(ask) = trimmed
        .strip_prefix("/queue ")
        .or_else(|| trimmed.strip_prefix("/qs "))
        .or_else(|| trimmed.strip_prefix("q:"))
        .map(str::trim)
    {
        if ask.is_empty()
            || ask.len() > 4096
            || matches!(
                ask.split_whitespace().next(),
                Some(
                    "pause"
                        | "resume"
                        | "clear"
                        | "next"
                        | "move"
                        | "drop"
                        | "run"
                        | "list"
                        | "show"
                        | "edit"
                        | "duplicate"
                        | "recall"
                )
            )
        {
            return Some(
                "Use /queue TEXT (max 4096 bytes); edit the queue when idle.\n".to_owned(),
            );
        }
        let mut guard = live_queue.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() + queued >= 16 {
            return Some("[Queue full (16); use /queue drop N after current run]\n".to_owned());
        }
        guard.push(ask.to_owned());
        let n = queued + guard.len();
        let preview: String = ask.chars().take(100).collect();
        return Some(format!("[Queued Ask #{n}]: {preview}\n"));
    }
    let note = trimmed
        .strip_prefix("/steer ")
        .map(str::trim)
        .unwrap_or(trimmed);
    if trimmed == "/steer clear" {
        steering_inbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        return Some("Pending steering notes cleared.\n".to_owned());
    }
    if let Some(number) = trimmed.strip_prefix("/steer show ").map(str::trim) {
        let guard = steering_inbox.lock().unwrap_or_else(|e| e.into_inner());
        let index = number
            .parse::<usize>()
            .ok()
            .filter(|index| (1..=guard.len()).contains(index));
        return Some(match index.and_then(|index| guard.get(index - 1)) {
            Some(note) => format!("Steering note {}:\n{note}\n", index.unwrap_or(0)),
            None => "No pending steering note at that position.\n".to_owned(),
        });
    }
    if matches!(trimmed.split_whitespace().nth(1), Some("edit" | "drop"))
        && trimmed.starts_with("/steer ")
    {
        return Some(
            "Edit or drop steering notes when idle; /steer clear is available while running.\n"
                .to_owned(),
        );
    }
    if note.starts_with('/') || note.is_empty() || note.len() > 2048 {
        return Some(
            "[Busy] Use /steer TEXT (max 2048 bytes), /queue TEXT, /status or /stop.\n".to_owned(),
        );
    }
    let mut guard = steering_inbox.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 16 {
        return Some("[Steering full (16); use /steer clear]\n".to_owned());
    }
    guard.push_back(note.to_owned());
    let n = guard.len();
    let preview: String = note.chars().take(100).collect();
    Some(format!(
        "[Steer #{n} queued -> next coder turn (or model decision in a shell Ask); Allowed Files & TASK.md unchanged]: {preview}\n"
    ))
}

pub(in crate::shell) struct LiveRunInputGuard {
    pub(in crate::shell) live_queue: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    pub(in crate::shell) display: std::sync::Arc<std::sync::Mutex<Value>>,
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
        live_queue: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Result<Option<Self>, Error> {
        use std::io::IsTerminal;
        use std::process::Stdio;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Ok(None);
        }
        let steering_inbox = session.steering_inbox.clone();
        let queued = session.ask_queue.len();
        let display = std::sync::Arc::new(std::sync::Mutex::new(session.display.clone()));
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
                                        let line = line.trim();
                                        if matches!(line, "/status" | "/usage") {
                                            let state = busy_display
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            if line == "/usage" {
                                                let now = std::time::SystemTime::now()
                                                    .duration_since(std::time::UNIX_EPOCH)
                                                    .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                                                Some(format_usage(&state, None, now))
                                            } else {
                                                let counts = route_busy(
                                                    line,
                                                    &steering_inbox,
                                                    &queue,
                                                    &config,
                                                    queued,
                                                )
                                                .unwrap_or_default();
                                                let phase =
                                                    clean_display(state.get("agentPhase"), "");
                                                let step =
                                                    clean_display(state.get("agentStep"), "");
                                                let phase = if phase.is_empty() {
                                                    String::new()
                                                } else {
                                                    format!(" | Step {step}: {phase}")
                                                };
                                                Some(format!(
                                                    "{} | {}{phase} | {} | {}\n",
                                                    clean_display(state.get("seat"), "-"),
                                                    clean_display(state.get("state"), "running"),
                                                    counts.trim_end(),
                                                    live_queue_outcome(&state, &config),
                                                ))
                                            }
                                        } else if matches!(
                                            line,
                                            "/queue" | "/queue list" | "/qs" | "/qs list"
                                        ) {
                                            route_busy(
                                                line,
                                                &steering_inbox,
                                                &queue,
                                                &config,
                                                queued,
                                            )
                                            .map(
                                                |counts| {
                                                    let state = busy_display
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    format!(
                                                        "{} | {}\n",
                                                        counts.trim_end(),
                                                        live_queue_outcome(&state, &config)
                                                    )
                                                },
                                            )
                                        } else {
                                            route_busy(
                                                line,
                                                &steering_inbox,
                                                &queue,
                                                &config,
                                                queued,
                                            )
                                        }
                                    } else {
                                        Some("Invalid UTF-8; nothing queued.\n".to_owned())
                                    };
                                    overflow = false;
                                    if let Some(msg) = msg {
                                        let mut out = std::io::stdout();
                                        let _ = out.write_all(b"\r\n");
                                        let _ = out.write_all(msg.as_bytes());
                                        let _ = out.flush();
                                    }
                                }
                                127 | 8 => {
                                    while line_buf.pop().is_some_and(|b| b & 0xc0 == 0x80) {}
                                }
                                c if !c.is_ascii_control() => {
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
