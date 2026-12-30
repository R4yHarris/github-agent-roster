use crate::execution::checklist;
use crate::json::Value;
use crate::state::redaction;
use crate::{Error, domain};

pub(in crate::shell) fn clear_todos(display: &mut Value) -> Result<(), Error> {
    domain::put(display, "acceptance", Value::Null)?;
    domain::put(display, "checklist", Value::Null)
}

pub(in crate::shell) fn observe_todos(display: &mut Value, snapshot: &Value) -> Result<(), Error> {
    if snapshot == &Value::Null {
        return clear_todos(display);
    }
    let done = domain::safe_integer(snapshot.get("done"));
    let total = domain::safe_integer(snapshot.get("total"));
    let (Some(done), Some(total)) = (done, total) else {
        return Err(Error::type_error("Incomplete coder checklist."));
    };
    let counts = checklist::progress(snapshot)?;
    if counts.get("done") != snapshot.get("done") || counts.get("total") != snapshot.get("total") {
        return Err(Error::type_error("Inconsistent coder checklist counts."));
    }
    if total == 0 {
        return clear_todos(display);
    }
    domain::put(display, "acceptance", snapshot.clone())?;
    domain::put(
        display,
        "checklist",
        Value::string(&format!("{done}/{total}")),
    )
}

pub(in crate::shell) fn format_todos(
    display: &Value,
    args: &str,
    config: &redaction::Config,
) -> Result<String, Error> {
    let json = match args {
        "" => false,
        "--json" => true,
        _ => return Err(Error::type_error("Use /todos [--json].")),
    };
    let Some(snapshot) = display
        .get("acceptance")
        .filter(|value| **value != Value::Null)
    else {
        return Ok(if json {
            "{\"checklist\":null}\n".to_owned()
        } else {
            "No coder checklist observed for this run. Use /status for the current phase.\n"
                .to_owned()
        });
    };
    let mut out = format!(
        "Coder checks: {} done (last observed, not a review verdict)\n",
        crate::shell::clean_display(display.get("checklist"), "-")
    );
    let mut rows = Vec::new();
    let items = snapshot
        .get("items")
        .and_then(domain::items)
        .ok_or_else(|| Error::type_error("Missing coder checklist items."))?;
    for item in items {
        let id = domain::safe_integer(item.get("id"))
            .ok_or_else(|| Error::type_error("Missing coder check number."))?;
        let status = item
            .get("status")
            .and_then(Value::as_string)
            .ok_or_else(|| Error::type_error("Missing coder check status."))?
            .to_utf8()?;
        if !checklist::STATUSES.contains(&status.as_str()) {
            return Err(Error::type_error("Invalid coder check status."));
        }
        let check = item
            .get("check")
            .and_then(Value::as_string)
            .ok_or_else(|| Error::type_error("Missing coder check label."))?;
        let check = checklist::display_label(check, config)?;
        if json {
            rows.push(Value::object(vec![
                ("id", Value::Number(id as f64)),
                ("status", Value::string(&status)),
                ("check", Value::String(check)),
            ]));
        } else {
            out.push_str(&format!(
                "{id}. [{}] {}\n",
                status.replace('_', " "),
                check.to_utf8()?
            ));
        }
    }
    if json {
        let mut report = checklist::progress(snapshot)?;
        domain::put(&mut report, "items", Value::Array(rows))?;
        return Ok(format!(
            "{}\n",
            Value::object(vec![("checklist", report)]).json()
        ));
    }
    Ok(out)
}
