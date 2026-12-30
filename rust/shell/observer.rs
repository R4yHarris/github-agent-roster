use crate::json::Value;
use crate::shell::render::ansi_paint;
use crate::shell::session::Verbosity;
use crate::shell::terminal::{LiveDisplay, terminal_columns};
use crate::shell::{
    EventSink, clean_display, format_step, render_tray_block, strip_vt_only, wrap_narration,
};
use crate::{Error, domain};
use std::io::Write;

pub(super) struct ShellLiveObserver<'a> {
    display: &'a mut Value,
    pub(super) busy_display: Option<std::sync::Arc<LiveDisplay>>,
    last_measured_seat: &'a mut Option<Value>,
    last_finish_reason: &'a mut Option<String>,
    ask_queue: &'a [String],
    statusbar: bool,
    debug: bool,
    color: bool,
    live_output: bool,
    pub(super) verbosity: Verbosity,
    tray_visible: &'a mut bool,
    bar_lines: &'a mut usize,
    issue: Option<u64>,
    sink: EventSink,
    last_key: Option<String>,
    last_rows: usize,
    stream_acc: String,
}

impl<'a> ShellLiveObserver<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        display: &'a mut Value,
        last_measured_seat: &'a mut Option<Value>,
        last_finish_reason: &'a mut Option<String>,
        ask_queue: &'a [String],
        statusbar: bool,
        debug: bool,
        color: bool,
        live_output: bool,
        tray_visible: &'a mut bool,
        bar_lines: &'a mut usize,
        issue: Option<u64>,
    ) -> Self {
        Self {
            display,
            busy_display: None,
            last_measured_seat,
            last_finish_reason,
            ask_queue,
            statusbar,
            debug,
            color,
            live_output,
            verbosity: Verbosity::Normal,
            tray_visible,
            bar_lines,
            issue,
            sink: EventSink::new(200.0),
            last_key: None,
            last_rows: 0,
            stream_acc: String::new(),
        }
    }

    pub(super) fn write_live(&mut self, text: &str, replace: bool, key: Option<&str>) {
        if !self.live_output {
            return;
        }
        if self.verbosity == Verbosity::Quiet && self.busy_display.is_none() {
            return;
        }
        let cols = terminal_columns();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let mut stdout = std::io::stdout().lock();
        let was_visible = *self.tray_visible;
        if was_visible {
            let _ = stdout.write_all(b"\r\x1b[2K");
            if *self.bar_lines > 0 {
                let _ = stdout.write_all(format!("\x1b[{}A\r\x1b[J", *self.bar_lines).as_bytes());
            }
            *self.tray_visible = false;
        }
        let interrupted = self
            .busy_display
            .as_ref()
            .is_some_and(|display| display.take_interruption());
        if replace && was_visible && !interrupted && self.last_rows > 0 {
            let _ = stdout.write_all(format!("\x1b[{}A\r\x1b[J", self.last_rows).as_bytes());
        }
        let _ = stdout.write_all(text.as_bytes());
        let plain = strip_vt_only(text);
        let trimmed = plain.strip_suffix('\n').unwrap_or(&plain);
        self.last_rows = trimmed
            .split('\n')
            .map(|line| {
                let len = line.chars().count();
                if len == 0 {
                    1
                } else {
                    len.div_ceil(cols.max(1))
                }
            })
            .sum::<usize>()
            .max(1);
        self.last_key = key.map(str::to_owned);
        self.paint_tray(&mut stdout, cols, now_ms);
    }

    fn repaint_rail(&mut self) {
        if !self.live_output {
            return;
        }
        let cols = terminal_columns();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let mut stdout = std::io::stdout().lock();
        if *self.tray_visible {
            let _ = stdout.write_all(b"\r\x1b[2K");
            if *self.bar_lines > 0 {
                let _ = stdout.write_all(format!("\x1b[{}A\r\x1b[J", *self.bar_lines).as_bytes());
            }
        }
        self.paint_tray(&mut stdout, cols, now_ms);
    }

    fn paint_tray(&mut self, stdout: &mut impl Write, cols: usize, now_ms: f64) {
        let (mut tray_block, prompt, new_bar_lines) = render_tray_block(
            self.display,
            self.ask_queue,
            self.statusbar,
            self.debug,
            cols,
            self.color,
            now_ms,
        );
        if let Some(display) = &self.busy_display {
            tray_block.push_str(&ansi_paint("steer> ", "label", self.color));
            display.remember_frame(&tray_block, new_bar_lines);
        } else {
            tray_block.push_str(&prompt);
        }
        let _ = stdout.write_all(tray_block.as_bytes());
        let _ = stdout.flush();
        *self.bar_lines = new_bar_lines;
        *self.tray_visible = true;
    }
}

impl crate::llm::control::Observer for ShellLiveObserver<'_> {
    async fn emit(&mut self, event: Value) -> Result<(), Error> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let kind = event
            .get("type")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let seat = clean_display(event.get("seat"), "");
        if !seat.is_empty()
            && (kind == "seat-start" || !domain::is_text(self.display.get("seat"), &seat))
        {
            let state = match seat.as_str() {
                "planner" => "planning",
                "coder" => "drafting",
                "reviewer" => "reviewing",
                _ => "running",
            };
            domain::put(self.display, "seat", Value::string(&seat))?;
            domain::put(self.display, "state", Value::string(state))?;
            domain::put(self.display, "agentPhase", Value::Null)?;
            domain::put(self.display, "agentStep", Value::Null)?;
            domain::put(self.display, "startedAt", Value::Number(now_ms))?;
            domain::put(self.display, "contextUsed", Value::Null)?;
            domain::put(self.display, "outputTokens", Value::Null)?;
            domain::put(self.display, "toolCount", Value::Number(0.0))?;
        }
        if let Some(worktree) = event.get("worktree").and_then(Value::as_string) {
            domain::put(self.display, "worktree", Value::String(worktree.clone()))?;
        }
        let mut needs_repaint = false;
        if seat == "coder"
            && let Some(snapshot) = event.get("acceptance")
        {
            let previous_count = self.display.get("checklist").cloned();
            crate::shell::commands::observe_todos(self.display, snapshot)?;
            needs_repaint = previous_count.as_ref() != self.display.get("checklist");
        }
        match kind.as_str() {
            "seat" => {
                let status = clean_display(event.get("status"), "");
                if (seat == "coder" && status == "finalizing") || seat == "reviewer" {
                    let _ = domain::put(self.display, "state", Value::string("reviewing"));
                }
            }
            "tool" | "seat-tool" => {
                if seat == "coder" {
                    let _ = domain::put(self.display, "state", Value::string("drafting"));
                } else if seat == "reviewer" {
                    let _ = domain::put(self.display, "state", Value::string("reviewing"));
                }
                let count = domain::safe_integer(self.display.get("toolCount")).unwrap_or(0) + 1;
                let _ = domain::put(self.display, "toolCount", Value::Number(count as f64));
                let tool_name = clean_display(event.get("name"), "");
                if tool_name == "run_test" {
                    let _ = domain::put(self.display, "state", Value::string("testing"));
                    let _ = domain::put(self.display, "lastTestName", Value::string("run_test"));
                }
            }
            "http" => {
                if clean_display(event.get("phase"), "") == "start" {
                    if let Some(th) = event.get("thinking").cloned() {
                        let _ = domain::put(self.display, "thinking", th);
                    }
                    if let Some(mt) = domain::safe_integer(event.get("maxTokens")) {
                        let _ = domain::put(self.display, "maxTokens", Value::Number(mt as f64));
                    }
                }
            }
            "finish-reason" | "completion" => {
                let reason = clean_display(event.get("reason"), "");
                if !reason.is_empty() {
                    let _ = domain::put(self.display, "lastFinishReason", Value::string(&reason));
                    *self.last_finish_reason = Some(reason);
                }
            }
            "seat-measurement" => {
                *self.last_measured_seat = Some(event.clone());
                domain::put(self.display, "lastMeasuredSeat", Value::string(&seat))?;
                if let Some(inp) = domain::safe_integer(event.get("input")) {
                    let _ = domain::put(self.display, "contextUsed", Value::Number(inp as f64));
                }
                if let Some(out) = domain::safe_integer(event.get("output")) {
                    let _ = domain::put(self.display, "outputTokens", Value::Number(out as f64));
                }
                if let Some(cm) = domain::safe_integer(event.get("contextMax")) {
                    let _ = domain::put(self.display, "contextMax", Value::Number(cm as f64));
                }
            }
            "usage" => {
                if let Some(inp) = domain::safe_integer(event.get("input")) {
                    let _ = domain::put(self.display, "contextUsed", Value::Number(inp as f64));
                }
                if let Some(out) = domain::safe_integer(event.get("output")) {
                    let _ = domain::put(self.display, "outputTokens", Value::Number(out as f64));
                }
                if let Some(ca) = domain::safe_integer(event.get("cached")) {
                    let _ = domain::put(self.display, "cachedTokens", Value::Number(ca as f64));
                }
            }
            "seat-end" => {
                if let Some(inp) = domain::safe_integer(event.get("input")) {
                    let _ = domain::put(self.display, "contextUsed", Value::Number(inp as f64));
                }
                if let Some(out) = domain::safe_integer(event.get("output")) {
                    let _ = domain::put(self.display, "outputTokens", Value::Number(out as f64));
                }
                let verdict = clean_display(event.get("verdict"), "");
                if !verdict.is_empty() {
                    let _ = domain::put(
                        self.display,
                        "state",
                        Value::string(if verdict == "pass" {
                            "passed"
                        } else {
                            "failed"
                        }),
                    );
                    let _ = domain::put(self.display, "review", Value::string(&verdict));
                }
            }
            "seat-error" | "seat-stopped" => {
                let _ = domain::put(self.display, "state", Value::string("failed"));
            }
            _ => {}
        }

        if let Some(display) = self.busy_display.as_ref().filter(|_| kind != "delta") {
            *display
                .lock()
                .map_err(|_| Error::new("Error", "Cannot update live status"))? =
                self.display.clone();
        }
        self.sink.receive(&event, self.issue, now_ms);
        for step in self.sink.take_emitted() {
            let skind = clean_display(step.get("kind"), "");
            if !self.verbosity.shows(&skind) {
                continue;
            }
            needs_repaint = false;
            match skind.as_str() {
                "phase" => {
                    self.stream_acc.clear();
                    let issue_part = match step
                        .get("issue")
                        .and_then(|v| domain::safe_integer(Some(v)))
                    {
                        Some(n) => format!("#{n}"),
                        None => "local".to_owned(),
                    };
                    let phase_part = clean_display(step.get("phase"), "");
                    let line = format!("{issue_part} {phase_part}");
                    let painted = ansi_paint(&line, "white", self.color);
                    self.write_live(&format!("{painted}\n"), false, Some("phase"));
                }
                "tool" => {
                    self.stream_acc.clear();
                    let name = clean_display(step.get("name"), "");
                    let target = clean_display(step.get("target"), "");
                    let count = domain::safe_integer(step.get("count")).unwrap_or(1);
                    let head = if target.is_empty() {
                        name.clone()
                    } else {
                        format!("{name} {target}")
                    };
                    let count_str = count.to_string();
                    let line = if count > 1 {
                        format_step(&[&head, &count_str])
                    } else {
                        format_step(&[&head])
                    };
                    let key = format!("tool:{name}:{target}");
                    let replace = self.last_key.as_deref() == Some(key.as_str());
                    let painted = ansi_paint(&line, "dim", self.color);
                    self.write_live(&format!("{painted}\n"), replace, Some(&key));
                }
                "delta" => {
                    let start = step.get("start") == Some(&Value::Boolean(true));
                    if start {
                        self.stream_acc.clear();
                    }
                    let text_chunk = step
                        .get("text")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    self.stream_acc.push_str(&text_chunk);
                    let trimmed_acc = self.stream_acc.trim_start();
                    if !trimmed_acc.starts_with('{')
                        && !trimmed_acc.starts_with('<')
                        && !trimmed_acc.starts_with("```")
                        && !trimmed_acc.to_lowercase().contains("<!doctype")
                        && !trimmed_acc.contains("<html")
                        && !trimmed_acc.contains("<section")
                    {
                        let wrapped =
                            wrap_narration(&self.stream_acc, terminal_columns()).join("\n");
                        if !wrapped.is_empty() {
                            let replace = !start && self.last_key.as_deref() == Some("stream");
                            let painted = ansi_paint(&wrapped, "white", self.color);
                            self.write_live(&format!("{painted}\n"), replace, Some("stream"));
                        }
                    }
                }
                "wait" => {
                    let secs = domain::safe_integer(step.get("seconds")).unwrap_or(0);
                    let secs_part = format!("{}s", secs);
                    let local = step.get("local") == Some(&Value::Boolean(true));
                    let line = if local {
                        format_step(&[
                            "waiting",
                            &secs_part,
                            "local hardware can take minutes after idle",
                        ])
                    } else {
                        format_step(&["waiting", &secs_part])
                    };
                    let replace = self.last_key.as_deref() == Some("wait");
                    let painted = ansi_paint(&line, "yellow", self.color);
                    self.write_live(&format!("{painted}\n"), replace, Some("wait"));
                }
                "verdict" => {
                    self.stream_acc.clear();
                    let issue_part = match step
                        .get("issue")
                        .and_then(|v| domain::safe_integer(Some(v)))
                    {
                        Some(n) => format!("#{n}"),
                        None => "local".to_owned(),
                    };
                    let phase_part = clean_display(step.get("phase"), "");
                    let head = if phase_part.is_empty() || phase_part == "-" {
                        issue_part
                    } else {
                        format!("{issue_part} {phase_part}")
                    };
                    let v = clean_display(step.get("verdict"), "");
                    let reason = clean_display(step.get("reason"), "");
                    let files_str = step
                        .get("files")
                        .and_then(domain::items)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|i| i.as_string()?.to_utf8().ok())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    let mut parts = vec![head.as_str(), v.as_str()];
                    if !reason.is_empty() && reason != "-" {
                        parts.push(reason.as_str());
                    }
                    if !files_str.is_empty() {
                        parts.push(files_str.as_str());
                    }
                    let line = format_step(&parts);
                    let style = if v == "pass" { "green" } else { "red" };
                    let painted = ansi_paint(&line, style, self.color);
                    self.write_live(&format!("{painted}\n"), false, None);
                }
                "usage" => {
                    self.repaint_rail();
                }
                _ => {}
            }
        }
        if needs_repaint && self.busy_display.is_some() && self.statusbar {
            self.repaint_rail();
        }
        Ok(())
    }
}
