use crate::json::Value;
use crate::shell::render::ansi_paint;
use crate::shell::{clean_display, strip_vt_only};
use crate::{MAX_SAFE_INTEGER, domain};

const BAR_CELLS: usize = 10;
const FULL_COLUMNS: usize = 76;
const PERCENT_COLUMNS: usize = 52;
const RULE_CHAR: &str = "\u{2500}";
const SEPARATOR: &str = " \u{2502} ";

pub fn format_tokens(value: Option<u64>) -> String {
    let Some(value) = value.filter(|v| *v <= MAX_SAFE_INTEGER) else {
        return "-".to_owned();
    };
    if value >= 1_000_000 {
        format!("{:.1}m", value as f64 / 1_000_000.0)
    } else if value >= 1000 {
        format!("{:.1}k", value as f64 / 1000.0)
    } else {
        value.to_string()
    }
}

pub fn context_tone(used: Option<u64>, max: Option<u64>) -> Option<&'static str> {
    let used = used.filter(|v| *v <= MAX_SAFE_INTEGER)?;
    let max = max.filter(|v| (1..=MAX_SAFE_INTEGER).contains(v))?;
    let percent = ((used as f64 / max as f64) * 100.0).min(100.0);
    if percent >= 95.0 {
        Some("red")
    } else if percent >= 80.0 {
        Some("orange")
    } else if percent >= 50.0 {
        Some("yellow")
    } else {
        Some("green")
    }
}

pub fn format_context_percent(used: Option<u64>, max: Option<u64>) -> String {
    let Some(used) = used.filter(|v| *v <= MAX_SAFE_INTEGER) else {
        return "-".to_owned();
    };
    let Some(max) = max.filter(|v| (1..=MAX_SAFE_INTEGER).contains(v)) else {
        return "-".to_owned();
    };
    let percent = ((used as f64 / max as f64) * 100.0).min(100.0).round() as u64;
    format!("{percent}%")
}

pub fn format_context_bar(used: Option<u64>, max: Option<u64>, color: bool) -> String {
    let Some(tone) = context_tone(used, max) else {
        return format!("[{}]", "-".repeat(BAR_CELLS));
    };
    let used = used.unwrap_or(0) as f64;
    let max = max.unwrap_or(1) as f64;
    let percent = ((used / max) * 100.0).min(100.0);
    let filled = (((percent / 100.0) * BAR_CELLS as f64).round() as usize).min(BAR_CELLS);
    format!(
        "[{}{}]",
        ansi_paint(&"#".repeat(filled), tone, color),
        "-".repeat(BAR_CELLS - filled)
    )
}

pub fn format_tray_context(
    used: Option<u64>,
    max: Option<u64>,
    color: bool,
    detail: &str,
) -> String {
    let tone = context_tone(used, max);
    if detail == "percent" {
        return match tone {
            None => "-".to_owned(),
            Some(tone) => ansi_paint(&format_context_percent(used, max), tone, color),
        };
    }
    let Some(tone) = tone else {
        return format!("- / {}", format_tokens(max));
    };
    format!(
        "{}/{} {} {}",
        format_tokens(used),
        format_tokens(max),
        format_context_bar(used, max, color),
        ansi_paint(&format_context_percent(used, max), tone, color)
    )
}

pub fn format_elapsed(started_at_ms: Option<f64>, now_ms: f64) -> String {
    let Some(started) = started_at_ms.filter(|v| v.is_finite()) else {
        return "-".to_owned();
    };
    if !now_ms.is_finite() {
        return "-".to_owned();
    }
    let seconds = (((now_ms - started) / 1000.0).floor().max(0.0)) as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayFrame {
    pub rule: String,
    pub rail: String,
    pub detail: Option<String>,
    pub prompt: String,
}

pub fn format_tray(
    display: &Value,
    columns: usize,
    color: bool,
    now_ms: f64,
    debug: bool,
) -> TrayFrame {
    let width = if columns > 0 {
        (columns - 1).max(8)
    } else {
        79
    };
    let terminal = if columns > 0 { columns } else { 80 };
    let state_raw = clean_display(display.get("state"), "idle");
    let state = if state_raw == "-" { "idle" } else { &state_raw };
    let phase = match state {
        "idle" => "idle",
        "planning" => "plan",
        "drafting" => "draft",
        "testing" => "test",
        "reviewing" => "review",
        "passed" => "pass",
        "failed" => "fail",
        "published" => "done",
        other => other,
    };
    let issue_label = match display.get("issue").filter(|v| **v != Value::Null) {
        Some(val) => format!("#{}", clean_display(Some(val), "-")),
        None => "local".to_owned(),
    };
    let checklist_raw = clean_display(display.get("checklist"), "");
    let checklist =
        if regex_lite::Regex::new(r"^\d+/\d+$").is_ok_and(|re| re.is_match(&checklist_raw)) {
            format!(" \u{2713}{checklist_raw}")
        } else {
            String::new()
        };
    let where_str = if state == "idle" {
        "idle".to_owned()
    } else {
        format!("{issue_label} {phase}{checklist}")
    };
    let effort = clean_display(display.get("effort"), "-");
    let id = clean_display(display.get("model"), "-");
    let effort_char = if effort == "-" {
        "-".to_owned()
    } else {
        effort.chars().next().unwrap_or('-').to_string()
    };
    let model = format!("{id} {effort_char}");
    let failed = state == "failed";
    let finish_reason = display
        .get("lastFinishReason")
        .filter(|v| **v != Value::Null)
        .map(|v| clean_display(Some(v), ""))
        .filter(|s| !s.is_empty() && s != "-");
    let started_at = display.get("startedAt").and_then(Value::as_number);
    let tail = if failed && finish_reason.is_some() {
        finish_reason.unwrap_or_else(|| "-".to_owned())
    } else if state == "idle" {
        "-".to_owned()
    } else {
        format_elapsed(started_at, now_ms)
    };
    let used = domain::safe_integer(display.get("contextUsed"));
    let max = domain::safe_integer(display.get("contextMax"));
    let detail_level = if terminal >= FULL_COLUMNS {
        "full"
    } else if terminal >= PERCENT_COLUMNS {
        "percent"
    } else {
        "none"
    };
    let context = if detail_level == "none" {
        None
    } else {
        Some(format_tray_context(used, max, color, detail_level))
    };
    let where_color = if failed {
        "red"
    } else if state == "passed" {
        "green"
    } else {
        "white"
    };
    let tail_color = if failed { "red" } else { "white" };
    let mut fields = vec![
        ansi_paint(&where_str, where_color, color),
        ansi_paint(&model, "white", color),
    ];
    if let Some(ctx) = &context {
        fields.push(ctx.clone());
    }
    let debug_star = if debug {
        ansi_paint("*", "label", color)
    } else {
        String::new()
    };
    fields.push(format!(
        "{}{debug_star}",
        ansi_paint(&tail, tail_color, color)
    ));
    let mut rail = fields.join(SEPARATOR);
    let drop_indices = if context.is_some() {
        vec![2_usize, 1_usize]
    } else {
        vec![1_usize]
    };
    for idx in drop_indices {
        if strip_vt_only(&rail).chars().count() <= width {
            break;
        }
        if idx < fields.len() {
            fields.remove(idx);
            rail = fields.join(SEPARATOR);
        }
    }
    let rule = ansi_paint(&RULE_CHAR.repeat(width), "label", color);
    let prompt = ansi_paint("roster> ", "label", color);
    let detail = if debug {
        let thinking = match display.get("thinking") {
            Some(Value::Boolean(true)) => "on",
            Some(Value::Boolean(false)) => "off",
            _ => "-",
        };
        let max_tokens = domain::safe_integer(display.get("maxTokens"))
            .map_or_else(|| "-".to_owned(), |n| n.to_string());
        Some(ansi_paint(
            &format!("thinking {thinking}{SEPARATOR}max_tokens {max_tokens}"),
            "white",
            color,
        ))
    } else {
        None
    };
    TrayFrame {
        rule,
        rail,
        detail,
        prompt,
    }
}

pub fn format_usage(display: &Value, measured: Option<&Value>, now_ms: f64) -> String {
    let get_field = |m_key: &str, d_key: &str| -> Option<&Value> {
        measured
            .and_then(|m| m.get(m_key))
            .filter(|v| **v != Value::Null)
            .or_else(|| display.get(d_key).filter(|v| **v != Value::Null))
    };
    let count_str = |val: Option<&Value>| -> String {
        domain::safe_integer(val).map_or_else(|| "-".to_owned(), |n| n.to_string())
    };
    let effort_raw = clean_display(get_field("effort", "effort"), "-");
    let effort_label = match effort_raw.as_str() {
        "l" => "low",
        "m" => "medium",
        "h" => "high",
        "x" => "max",
        "none" => "none",
        other => other,
    };
    let thinking = match display.get("thinking") {
        Some(Value::Boolean(true)) => "enabled",
        Some(Value::Boolean(false)) => "disabled",
        _ => "-",
    };
    let started_at = display.get("startedAt").and_then(Value::as_number);
    let rows = [
        ("Model", clean_display(get_field("model", "model"), "-")),
        ("Endpoint", clean_display(display.get("host"), "-")),
        (
            "Prompt tokens",
            count_str(get_field("input", "contextUsed")),
        ),
        (
            "Cached prompt tokens",
            count_str(display.get("cachedTokens")),
        ),
        (
            "Completion tokens",
            count_str(get_field("output", "outputTokens")),
        ),
        (
            "Context max",
            count_str(get_field("contextMax", "contextMax")),
        ),
        ("Effort", effort_label.to_owned()),
        (
            "Finish reason",
            clean_display(get_field("finishReason", "lastFinishReason"), "-"),
        ),
        ("Tool calls", count_str(display.get("toolCount"))),
        ("Elapsed", format_elapsed(started_at, now_ms)),
        ("Thinking", thinking.to_owned()),
        ("Max completion tokens", count_str(display.get("maxTokens"))),
    ];
    let mut out = String::new();
    for (label, value) in rows {
        out.push_str(&format!("{label}: {value}\n"));
    }
    out
}

pub fn format_operator_badges(
    attachments: usize,
    steering: usize,
    queued: usize,
    queue_paused: bool,
    color: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if attachments > 0 {
        parts.push(ansi_paint(
            &format!("[Attachments: {attachments}]"),
            "green",
            color,
        ));
    }
    if steering > 0 {
        parts.push(ansi_paint(
            &format!("[Steer: {steering} pending]"),
            "warn",
            color,
        ));
    }
    if queued > 0 {
        let label = if queue_paused {
            format!("[Queue: {queued} paused]")
        } else {
            format!("[Queue: {queued} pending]")
        };
        parts.push(ansi_paint(&label, "label", color));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" \u{00b7} "))
    }
}

pub fn queue_lines(asks: &[String], width: usize, color: bool) -> Vec<String> {
    if asks.is_empty() {
        return Vec::new();
    }
    let header = ansi_paint(
        "/queue list  \u{00b7}  /queue edit N  \u{00b7}  Shift+Left recall",
        "label",
        color,
    );
    let mut rows = vec![header];
    for (idx, ask) in asks.iter().take(8).enumerate() {
        let collapsed = ask.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = format!("{}. {collapsed}", idx + 1);
        let truncated = if line.chars().count() > width {
            let take = width.saturating_sub(1).max(1);
            format!("{}\u{2026}", line.chars().take(take).collect::<String>())
        } else {
            line
        };
        rows.push(ansi_paint(&truncated, "white", color));
    }
    rows
}

pub fn render_tray_block(
    display: &Value,
    ask_queue: &[String],
    statusbar: bool,
    debug: bool,
    columns: usize,
    color: bool,
    now_ms: f64,
) -> (String, String, usize) {
    let frame = format_tray(display, columns, color, now_ms, debug);
    let queued = queue_lines(ask_queue, columns, color);
    let children = if statusbar {
        display
            .get("waves")
            .and_then(domain::items)
            .map(|items| {
                items
                    .iter()
                    .map(|row| {
                        let issue = domain::safe_integer(row.get("issue")).unwrap_or(0);
                        let wave = domain::safe_integer(row.get("wave")).unwrap_or(1);
                        let seat = clean_display(row.get("seat"), "-");
                        let state = clean_display(row.get("state"), "-");
                        let model = clean_display(row.get("model"), "-");
                        let line = format!("#{issue} wave:{wave} {seat} {state} {model}");
                        line.chars()
                            .take(columns.saturating_sub(1).max(8))
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut block = String::new();
    if !queued.is_empty() {
        block.push_str(&queued.join("\n"));
        block.push('\n');
    }
    let bar_lines = if statusbar {
        let detail_count = usize::from(frame.detail.is_some());
        3 + detail_count + queued.len() + children.len()
    } else {
        queued.len()
    };
    if statusbar {
        block.push_str(&frame.rule);
        block.push('\n');
        block.push_str(&frame.rail);
        block.push('\n');
        for child in &children {
            block.push_str(child);
            block.push('\n');
        }
        block.push_str(&frame.rule);
        block.push('\n');
        if let Some(detail) = &frame.detail {
            block.push_str(detail);
            block.push('\n');
        }
    }
    (block, frame.prompt, bar_lines)
}
