use crate::ask::strip_vt_and_controls;
use crate::json::Value;
use crate::llm::redact::Redactor;
use crate::state::redaction;
use crate::text::Text;
use crate::{Error, MAX_SAFE_INTEGER, domain};

const STEP_DOT: &str = " \u{00b7} ";
const STEP_MAX: usize = 200;

pub(super) fn ansi_paint(value: &str, color: &str, enabled: bool) -> String {
    if !enabled {
        return value.to_owned();
    }
    let code = match color {
        "label" => "\x1b[96m",
        "white" => "\x1b[97m",
        "warn" | "yellow" => "\x1b[93m",
        "orange" => "\x1b[38;5;208m",
        "red" => "\x1b[91m",
        "green" => "\x1b[92m",
        "dim" => "\x1b[2m",
        _ => return value.to_owned(),
    };
    format!("{code}{value}\x1b[0m")
}

pub fn strip_vt_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut stripped = String::with_capacity(source.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            match bytes.get(index + 1).copied() {
                Some(b'[') => {
                    let mut scan = index + 2;
                    while scan < bytes.len() && (0x20..=0x3f).contains(&bytes[scan]) {
                        scan += 1;
                    }
                    if scan < bytes.len() && (0x40..=0x7e).contains(&bytes[scan]) {
                        index = scan + 1;
                        continue;
                    }
                }
                Some(b']') => {
                    let mut scan = index + 2;
                    let mut terminated = None;
                    while scan < bytes.len() {
                        if bytes[scan] == 0x07 {
                            terminated = Some(scan + 1);
                            break;
                        }
                        if bytes[scan] == 0x1b && bytes.get(scan + 1) == Some(&b'\\') {
                            terminated = Some(scan + 2);
                            break;
                        }
                        scan += 1;
                    }
                    if let Some(next_index) = terminated {
                        index = next_index;
                        continue;
                    }
                }
                Some(next) if (0x40..=0x5f).contains(&next) => {
                    index += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = source[index..].chars().next() else {
            break;
        };
        index += ch.len_utf8();
        stripped.push(ch);
    }
    stripped
}

pub(crate) fn clean_display(value: Option<&Value>, default_text: &str) -> String {
    let raw = match value.filter(|v| **v != Value::Null) {
        Some(Value::String(text)) => text.to_utf8().unwrap_or_else(|_| default_text.to_owned()),
        Some(other) => other.json(),
        None => default_text.to_owned(),
    };
    let no_vt = strip_vt_only(&raw);
    let cleaned: String = no_vt
        .chars()
        .filter(|ch| !matches!(*ch, '\x00'..='\x1f' | '\x7f'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        default_text.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn format_context_readout(
    measured: Option<&Value>,
    pack_budget_chars: Option<u64>,
    env: Option<&Value>,
) -> Result<String, Error> {
    let redaction_cfg = redaction::Config {
        environment: env
            .cloned()
            .unwrap_or_else(crate::ask::environment_value_from_process),
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let safe = |field: &str| -> Result<String, Error> {
        let raw = match measured
            .and_then(|m| m.get(field))
            .filter(|v| **v != Value::Null)
        {
            Some(Value::String(text)) => text.to_utf8()?,
            Some(other) => other.json(),
            None => "-".to_owned(),
        };
        let redacted = redaction::evidence(&Text::from(raw.as_str()), &redaction_cfg).to_utf8()?;
        let stripped = strip_vt_and_controls(&redacted);
        Ok(stripped
            .chars()
            .map(|ch| {
                if matches!(ch, '\x00'..='\x1f' | '\x7f') {
                    '?'
                } else {
                    ch
                }
            })
            .take(240)
            .collect())
    };
    let count = |val: Option<&Value>| -> Result<String, Error> {
        let Some(val) = val.filter(|v| **v != Value::Null) else {
            return Ok("-".to_owned());
        };
        let num = domain::safe_integer(Some(val))
            .ok_or_else(|| Error::type_error("Context readout count is invalid"))?;
        Ok(num.to_string())
    };
    let included = match measured.and_then(|m| m.get("priorFeedbackIncluded")) {
        None => "-",
        Some(Value::Boolean(true)) => "yes",
        Some(Value::Boolean(false)) => "no",
        Some(_) => return Err(Error::type_error("Context feedback metadata is invalid")),
    };
    let budget_val = measured
        .and_then(|m| m.get("packBudgetChars"))
        .filter(|v| **v != Value::Null);
    let budget_str = match budget_val {
        Some(val) => count(Some(val))?,
        None => match pack_budget_chars {
            None => "-".to_owned(),
            Some(n) if n <= MAX_SAFE_INTEGER => n.to_string(),
            Some(_) => return Err(Error::type_error("Context readout count is invalid")),
        },
    };
    Ok(format!(
        "Seat: {}\nProvider: {}\nModel: {}\nEffort: {}\nInput: {}\nOutput: {}\nContext max: {}\nFinish reason: {}\nPack budget (characters): {budget_str}\nPrior feedback included: {included}\n",
        safe("seat")?,
        safe("provider")?,
        safe("model")?,
        safe("effort")?,
        count(measured.and_then(|m| m.get("input")))?,
        count(measured.and_then(|m| m.get("output")))?,
        count(measured.and_then(|m| m.get("contextMax")))?,
        safe("finishReason")?,
    ))
}

pub fn format_session_status(state: &Value, env: Option<&Value>) -> Result<String, Error> {
    let empty = Value::object(Vec::new());
    let display = state.get("display").unwrap_or(&empty);
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let redactor = Redactor::new(&env_val, None);
    let safe = |val: Option<&Value>, default_str: &str| -> Result<String, Error> {
        let raw = match val.filter(|v| **v != Value::Null) {
            Some(Value::String(text)) => {
                let s = text.to_utf8()?;
                if s.is_empty() {
                    default_str.to_owned()
                } else {
                    s
                }
            }
            Some(other) => other.json(),
            None => default_str.to_owned(),
        };
        let redacted = redactor.redact(&Text::from(raw.as_str()), None).to_utf8()?;
        let no_vt = strip_vt_only(&redacted);
        Ok(no_vt
            .chars()
            .map(|ch| {
                if matches!(ch, '\x00'..='\x1f' | '\x7f') {
                    '?'
                } else {
                    ch
                }
            })
            .take(240)
            .collect())
    };
    let issue_str = match display.get("issue") {
        None | Some(Value::Null) => "local".to_owned(),
        Some(val) => format!("#{}", safe(Some(val), "-")?),
    };
    let raw_effort = safe(display.get("effort"), "-")?;
    let effort_expanded = match raw_effort.as_str() {
        "l" => "low",
        "m" => "medium",
        "h" => "high",
        "x" => "max",
        other => other,
    };
    let mut out = format!(
        "Issue: {issue_str}\nBranch: {}\nSeat: {}\nState: {}\nModel: {}\nHost: {}\nEffort: {effort_expanded}\nLast finish reason: {}\nLast test name: {}\nReview: {}\n",
        safe(display.get("branch"), "-")?,
        safe(display.get("seat"), "-")?,
        safe(display.get("state"), "-")?,
        safe(display.get("model"), "-")?,
        safe(display.get("host"), "-")?,
        safe(display.get("lastFinishReason"), "-")?,
        safe(display.get("lastTestName"), "-")?,
        safe(display.get("review"), "-")?,
    );
    if let Some(waves) = display
        .get("waves")
        .and_then(domain::items)
        .filter(|w| !w.is_empty())
    {
        out.push_str("Child waves:\n");
        for row in waves {
            let issue_num = safe(row.get("issue"), "-")?;
            let wave_num = safe(row.get("wave"), "-")?;
            let seat = safe(row.get("seat"), "-")?;
            let st = safe(row.get("state"), "-")?;
            let model = safe(row.get("model"), "-")?;
            out.push_str(&format!(
                "  #{issue_num} wave:{wave_num} {seat} {st} {model}\n"
            ));
        }
    }
    if let Some(wt) = state
        .get("lastRun")
        .and_then(|r| r.get("worktreePath"))
        .filter(|v| **v != Value::Null)
    {
        out.push_str(&format!("Worktree: {}\n", safe(Some(wt), "-")?));
    }
    Ok(out)
}

pub fn format_step(parts: &[&str]) -> String {
    let cleaned = parts
        .iter()
        .map(|part| {
            let no_vt = strip_vt_only(part);
            let filtered: String = no_vt
                .chars()
                .filter(|ch| !matches!(*ch, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f'))
                .collect();
            filtered
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(STEP_MAX)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(STEP_DOT);
    cleaned.chars().take(STEP_MAX).collect()
}

pub fn wrap_narration(text: &str, columns: usize) -> Vec<String> {
    let width = if columns > 1 {
        (columns - 1).max(20)
    } else {
        79
    };
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut rest = paragraph;
        while rest.chars().count() > width {
            let byte_at_width = rest
                .char_indices()
                .nth(width)
                .map_or(rest.len(), |(idx, _)| idx);
            let search_end = rest
                .char_indices()
                .nth(width + 1)
                .map_or(rest.len(), |(idx, _)| idx);
            let prefix = &rest[..search_end];
            let cut = match prefix.rfind(' ') {
                Some(space_idx) if prefix[..space_idx].chars().count() >= width / 2 => space_idx,
                _ => byte_at_width,
            };
            lines.push(rest[..cut].to_owned());
            rest = rest[cut..].strip_prefix(' ').unwrap_or(&rest[cut..]);
        }
        lines.push(rest.to_owned());
    }
    lines
}
