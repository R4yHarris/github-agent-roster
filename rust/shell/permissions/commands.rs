use super::policy::{Action, Effect, Kind, Scope as RuleScope};
use super::rules::{Access, Rule};
use super::store::Scope as GrantScope;
use crate::shell::{ShellSession, local_tasks};
use crate::{Error, paths};
use std::path::Path;

const USAGE: &str = "Use /permissions [status|prompt|list|rules|dirs|sandbox|mode MODE|allow RULE|ask RULE|deny RULE|test ACTION TARGET [--json]|remove ID|revoke ID|clear SCOPE|reset].";
const DIRECTORY_USAGE: &str = "Use /directory [list|add PATH [--read-only|--write] [--scope session|project|machine]|remove PATH|ID].";

pub(super) fn permissions(session: &mut ShellSession, raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    let (command, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    let command = command.to_ascii_lowercase();
    let rest = rest.trim();
    if matches!(
        command.as_str(),
        "allow" | "deny" | "remove" | "revoke" | "clear" | "reset"
    ) || (command == "ask" && !rest.is_empty())
    {
        session.require_passkey()?;
    }
    match command.as_str() {
        "" | "status" => status(session),
        "prompt" | "interactive" => mode(session, "prompt"),
        "ask" if rest.is_empty() => mode(session, "prompt"),
        "mode" => mode(session, rest),
        "list" => list(session),
        "rules" => rules(session),
        "dirs" | "directories" => directory(session, "list"),
        "sandbox" => sandbox(session, rest),
        "allow" | "ask" | "deny" => add_rule(session, &command, rest),
        "test" | "explain" | "why" => test(session, rest),
        "remove" => remove_rule(session, rest),
        "revoke" => revoke(session, rest),
        "clear" => clear(session, rest),
        "reset" => reset(session),
        _ => Err(Error::type_error(USAGE)),
    }
}

pub(super) fn directory(session: &mut ShellSession, raw: &str) -> Result<String, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("list")
        || trimmed.eq_ignore_ascii_case("show")
    {
        session.permission_rules.refresh()?;
        let mut lines = vec![format!(
            "Directory grants (project: {}):",
            session.permission_rules.project().display()
        )];
        for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
            for grant in session.permission_rules.directories(scope) {
                lines.push(format!(
                    "{} {} {} {}",
                    grant.short_id(),
                    grant.scope.label(),
                    grant.access.label(),
                    session.redact_text(&grant.path.to_string_lossy())?
                ));
            }
        }
        if lines.len() == 1 {
            lines.push("None. Use /directory add PATH [--read-only|--write] [--scope session|project|machine].".to_owned());
        }
        return Ok(format!("{}\n", lines.join("\n")));
    }
    session.require_passkey()?;
    let (command, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    if command.eq_ignore_ascii_case("remove")
        || command.eq_ignore_ascii_case("rm")
        || command.eq_ignore_ascii_case("revoke")
    {
        let target = rest.trim().trim_matches(['"', '\'']);
        if target.is_empty() {
            return Err(Error::type_error(DIRECTORY_USAGE));
        }
        if target.len() >= 8 && target.chars().all(|c| c.is_ascii_hexdigit()) {
            let count = session.permission_rules.remove(target)?;
            return Ok(format!("Revoked {count} directory or rule grant(s).\n"));
        }
        let path = local_tasks::local_path(&session.cwd, target)?;
        session.permission_rules.refresh()?;
        let mut ids = Vec::new();
        for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
            for grant in session.permission_rules.directories(scope) {
                if same_path(&grant.path, &path) {
                    ids.push(grant.id.clone());
                }
            }
        }
        let mut count = 0;
        for id in ids {
            count += session.permission_rules.remove(&id)?;
        }
        return Ok(format!("Revoked {count} directory grant(s).\n"));
    }
    let body = if command.eq_ignore_ascii_case("add") {
        rest
    } else {
        trimmed
    };
    let (body, scope) = split_scope(body, RuleScope::Session)?;
    let mut access = Access::Read;
    let mut selected = false;
    let mut path = body.trim().to_owned();
    for (flag, value) in [
        ("--read-only", Access::Read),
        ("--ro", Access::Read),
        ("--write", Access::Write),
        ("--rw", Access::Write),
    ] {
        if let Some(clean) = strip_flag(&path, flag) {
            if selected {
                return Err(Error::type_error(
                    "Choose one directory access: --read-only or --write.",
                ));
            }
            access = value;
            selected = true;
            path = clean;
        }
    }
    let path = path.trim().trim_matches(['"', '\'']);
    if path.is_empty() {
        return Err(Error::type_error(DIRECTORY_USAGE));
    }
    let resolved = local_tasks::local_path(&session.cwd, path)?;
    let grant = session
        .permission_rules
        .add_directory(&resolved, access, scope)?;
    Ok(format!(
        "Granted {} {} access to {} ({}; ID {}).\nThis does not grant shell, elevation, network or publication authority.\n",
        grant.scope.label(),
        grant.access.label(),
        grant.path.display(),
        scope.label(),
        grant.short_id()
    ))
}

fn status(session: &mut ShellSession) -> Result<String, Error> {
    session.permission_store.refresh()?;
    session.permission_rules.refresh()?;
    let mut lines = vec![
        format!("Permission gate mode: {}", session.permission_mode),
        session.passkey_status()?,
        "Precedence: managed deny > operator deny > ask > allow > directory grant > exact grant > mode > default ask.".to_owned(),
        "Default: deny selection; no timeout; no blanket auto/YOLO. Protected edits and secrets stay denied.".to_owned(),
        "Storage: owner-only private state; permission rules never store passwords or key contents.".to_owned(),
        format!("Session: {}; {} session / {} permanent exact grants.", session.permission_store.session_id(), session.permission_store.grants(GrantScope::Session).len(), session.permission_store.grants(GrantScope::Permanent).len()),
    ];
    for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
        lines.push(format!(
            "{}: {} rules / {} directory grants ({})",
            scope.label(),
            session.permission_rules.rules(scope).len(),
            session.permission_rules.directories(scope).len(),
            session.permission_rules.path(scope).display()
        ));
    }
    lines.push(format!(
        "Permanent exact grants: {}",
        session
            .permission_store
            .path(GrantScope::Permanent)
            .display()
    ));
    lines.push("Use /permissions rules, /permissions test ACTION TARGET, /permissions sandbox, /directory list or /permissions reset.".to_owned());
    lines.push("Sandbox status is informational; it does not enable containment.".to_owned());
    Ok(format!("{}\n", lines.join("\n")))
}

fn mode(session: &mut ShellSession, raw: &str) -> Result<String, Error> {
    let value = match raw.trim().to_ascii_lowercase().as_str() {
        "" | "status" => {
            return Ok(format!(
                "Permission gate mode: {} (process only).\n",
                session.permission_mode
            ));
        }
        "prompt" | "manual" => "prompt",
        "read-only" | "readonly" | "plan" => "read-only",
        "accept-edits" | "accept_edits" => "accept-edits",
        "auto" | "always" | "yolo" | "bypass" => {
            return Err(Error::type_error(
                "Blanket auto/YOLO/bypass is refused. Use prompt, read-only or accept-edits; managed denies remain immutable.",
            ));
        }
        _ => {
            return Err(Error::type_error(
                "Use /permissions mode prompt|read-only|accept-edits.",
            ));
        }
    };
    if value == "accept-edits" {
        session.require_passkey()?;
    }
    session.permission_mode = value.to_owned();
    Ok(format!(
        "Permission gate mode: {value} (process only).{}\n",
        if value == "accept-edits" {
            " Only bounded workspace file edits are accepted; shell, Git, delete, network and publication still ask."
        } else {
            ""
        }
    ))
}

fn list(session: &mut ShellSession) -> Result<String, Error> {
    session.permission_store.refresh()?;
    session.permission_rules.refresh()?;
    let mut lines = vec![format!(
        "Recorded permissions (session {}):",
        session.permission_store.session_id()
    )];
    for scope in [GrantScope::Session, GrantScope::Permanent] {
        for grant in session.permission_store.grants(scope) {
            lines.push(format!(
                "{} {} {}",
                grant.short_id(),
                grant.scope.label(),
                session.redact_text(&grant.description)?
            ));
        }
    }
    lines.push("Rules:".to_owned());
    for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
        for rule in session.permission_rules.rules(scope) {
            lines.push(format!(
                "{} {} {}({}) {}",
                rule.short_id(),
                rule.effect.label(),
                rule.kind.label(),
                session.redact_text(&rule.pattern)?,
                rule.scope.label()
            ));
        }
    }
    lines.push("Directories:".to_owned());
    for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
        for directory in session.permission_rules.directories(scope) {
            lines.push(format!(
                "{} {} {} {}",
                directory.short_id(),
                directory.scope.label(),
                directory.access.label(),
                session.redact_text(&directory.path.to_string_lossy())?
            ));
        }
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn rules(session: &mut ShellSession) -> Result<String, Error> {
    session.permission_rules.refresh()?;
    let mut lines = vec!["Permission rules (deny > ask > allow):".to_owned()];
    for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
        for rule in session.permission_rules.rules(scope) {
            lines.push(format!(
                "{} {} {}({}) {}",
                rule.short_id(),
                rule.effect.label(),
                rule.kind.label(),
                session.redact_text(&rule.pattern)?,
                rule.scope.label()
            ));
        }
    }
    if lines.len() == 1 {
        lines.push("None. Use /permissions allow|ask|deny Kind(pattern) [--scope session|project|machine].".to_owned());
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn sandbox(session: &ShellSession, raw: &str) -> Result<String, Error> {
    if !matches!(raw.trim().to_ascii_lowercase().as_str(), "" | "status") {
        return Err(Error::type_error(
            "Sandbox status is read-only. Use /doctor openshell --opt-in for actual sandbox readiness; /permissions mode read-only changes permission behavior only.",
        ));
    }
    let config = session.config.get("openshell");
    let enabled = config
        .and_then(|value| value.get("enabled"))
        .is_some_and(|value| value == &crate::json::Value::Boolean(true));
    let runtime = config
        .and_then(|value| value.get("runtime_path"))
        .and_then(crate::json::Value::as_string)
        .and_then(|value| value.to_utf8().ok())
        .unwrap_or_else(|| "-".to_owned());
    Ok(format!(
        "Sandbox status: OpenShell {} (runtime: {}).\nNative shell actions run as the current OS user; this status does not prove containment.\nUse /doctor openshell --opt-in for readiness. Permission mode: {}.\n",
        if enabled { "enabled" } else { "disabled" },
        runtime,
        session.permission_mode
    ))
}

fn add_rule(session: &mut ShellSession, effect: &str, raw: &str) -> Result<String, Error> {
    let effect = Effect::parse(effect).ok_or_else(|| Error::type_error(USAGE))?;
    let (pattern, scope) = split_scope(raw, RuleScope::Session)?;
    if pattern.is_empty() {
        return Err(Error::type_error(
            "Use /permissions allow|ask|deny Kind(pattern) [--scope session|project|machine].",
        ));
    }
    if session.redact_text(&pattern)? != pattern {
        return Err(Error::type_error(
            "Permission rules cannot store secret material.",
        ));
    }
    let rule = Rule::parse(effect, &pattern, scope)?;
    let rule = session.permission_rules.add_rule(rule)?;
    Ok(format!(
        "Recorded {} {}({}) in {} (ID {}).\nDeny > ask > allow; managed denies remain immutable.\n",
        rule.effect.label(),
        rule.kind.label(),
        rule.pattern,
        rule.scope.label(),
        rule.short_id()
    ))
}

fn test(session: &mut ShellSession, raw: &str) -> Result<String, Error> {
    let (raw, json) = if let Some(clean) = strip_flag(raw, "--json") {
        (clean, true)
    } else {
        (raw.trim().to_owned(), false)
    };
    let raw = raw.trim();
    let (kind, target) = if let Some((kind, tail)) = raw.split_once('(') {
        let target = tail.strip_suffix(')').ok_or_else(|| Error::type_error("Use /permissions test Kind(target), for example /permissions test Shell(git status)."))?;
        (kind.trim(), target.trim())
    } else {
        raw.split_once(char::is_whitespace).ok_or_else(|| Error::type_error("Use /permissions test ACTION TARGET, for example /permissions test fs:write src/lib.rs."))?
    };
    let kind = Kind::parse(kind).ok_or_else(|| {
        Error::type_error(
            "Unknown permission action. Use Read, Write, Delete, Shell, Git, Network, Mcp or Tool.",
        )
    })?;
    let target = target.trim().trim_matches(['"', '\'']);
    let target = if kind.path() {
        local_tasks::local_path(&session.cwd, target)?
            .to_string_lossy()
            .into_owned()
    } else {
        target.to_owned()
    };
    let action = Action::parse(kind.label(), &target)?;
    let decision = session.evaluate_actions(std::slice::from_ref(&action))?;
    if json {
        return Ok(format!(
            "{}\n",
            crate::json::Value::object(vec![
                ("action", crate::json::Value::string(kind.label())),
                ("target", crate::json::Value::string(&target)),
                (
                    "effect",
                    crate::json::Value::string(decision.effect.label())
                ),
                ("reason", crate::json::Value::string(&decision.reason)),
                ("source", crate::json::Value::string(&decision.source)),
            ])
            .json()
        ));
    }
    Ok(format!(
        "Permission evaluation (no action executed):\nAction: {}({target})\nDecision: {}\nReason: {}\nSource: {}\n",
        kind.label(),
        decision.effect.label(),
        decision.reason,
        decision.source
    ))
}

fn remove_rule(session: &mut ShellSession, id: &str) -> Result<String, Error> {
    if id.is_empty() {
        return Err(Error::type_error("Use /permissions remove ID."));
    }
    let count = session.permission_rules.remove(id)?;
    Ok(format!("Removed {count} rule or directory grant(s).\n"))
}

fn revoke(session: &mut ShellSession, raw: &str) -> Result<String, Error> {
    let (scope, id) = if let Some((scope, id)) = raw.split_once(char::is_whitespace) {
        (Some(scope), id.trim())
    } else {
        (None, raw.trim())
    };
    if id.is_empty() {
        return Err(Error::type_error(
            "Use /permissions revoke [session|permanent] ID.",
        ));
    }
    if matches!(scope, Some("project")) {
        let count = session
            .permission_rules
            .remove_scoped(RuleScope::Project, id)?;
        return Ok(format!(
            "Revoked {count} project rule(s) or directory grant(s).\n"
        ));
    }
    if matches!(scope, Some("machine")) {
        let mut count = session
            .permission_store
            .revoke(id, Some(GrantScope::Permanent))?;
        if count == 0 {
            count += session
                .permission_rules
                .remove_scoped(RuleScope::Machine, id)?;
        }
        return Ok(format!("Revoked {count} machine permission(s).\n"));
    }
    let grant_scope = match scope {
        Some("session") => Some(GrantScope::Session),
        Some("permanent") => Some(GrantScope::Permanent),
        Some(_) => {
            return Err(Error::type_error(
                "Use /permissions revoke [session|permanent|project|machine] ID.",
            ));
        }
        None => None,
    };
    let mut count = session.permission_store.revoke(id, grant_scope)?;
    if count == 0 {
        if grant_scope == Some(GrantScope::Session) {
            count += session
                .permission_rules
                .remove_scoped(RuleScope::Session, id)?;
        } else if grant_scope.is_none() {
            count += session.permission_rules.remove(id)?;
        }
    }
    Ok(format!("Revoked {count} permission grant(s).\n"))
}

fn clear(session: &mut ShellSession, raw: &str) -> Result<String, Error> {
    let scope = raw.trim().to_ascii_lowercase();
    let (grant, rule) = match scope.as_str() {
        "session" => (Some(GrantScope::Session), Some(RuleScope::Session)),
        "permanent" | "machine" => (Some(GrantScope::Permanent), Some(RuleScope::Machine)),
        "project" => (None, Some(RuleScope::Project)),
        "all" => (None, None),
        _ => {
            return Err(Error::type_error(
                "Use /permissions clear session|project|machine|permanent|all.",
            ));
        }
    };
    let mut count = if scope == "project" {
        0
    } else {
        session.permission_store.clear(grant)?
    };
    if let Some(scope) = rule {
        count += session.permission_rules.clear(scope)?;
    } else {
        for scope in [RuleScope::Session, RuleScope::Project, RuleScope::Machine] {
            count += session.permission_rules.clear(scope)?;
        }
    }
    Ok(format!(
        "Cleared {count} permission grant(s) and rule(s).\n"
    ))
}

fn reset(session: &mut ShellSession) -> Result<String, Error> {
    let count = session.permission_store.clear(Some(GrantScope::Session))?
        + session.permission_rules.clear(RuleScope::Session)?;
    session.permission_mode = "prompt".to_owned();
    Ok(format!(
        "Reset {count} session grant(s)/rule(s); permission mode is prompt. Project and machine rules were preserved.\n"
    ))
}

fn split_scope(raw: &str, default: RuleScope) -> Result<(String, RuleScope), Error> {
    let mut clean = raw.trim().to_owned();
    let mut selected = None;
    for (flag, scope) in [
        ("--persistent", RuleScope::Machine),
        ("--always", RuleScope::Machine),
        ("--session", RuleScope::Session),
        ("--project", RuleScope::Project),
        ("--machine", RuleScope::Machine),
    ] {
        while let Some(next) = strip_flag(&clean, flag) {
            if selected.is_some_and(|current| current != scope) {
                return Err(Error::type_error(
                    "Conflicting permission scopes; choose one scope.",
                ));
            }
            selected = Some(scope);
            clean = next;
        }
    }
    while flag_position(&clean, "--scope").is_some() {
        let (next, value) = strip_value_flag(&clean, "--scope")
            .ok_or_else(|| Error::type_error("Use --scope session|project|machine."))?;
        let scope = RuleScope::parse(&value)
            .ok_or_else(|| Error::type_error("Use --scope session|project|machine."))?;
        if selected.is_some_and(|current| current != scope) {
            return Err(Error::type_error(
                "Conflicting permission scopes; choose one scope.",
            ));
        }
        selected = Some(scope);
        clean = next;
    }
    Ok((clean, selected.unwrap_or(default)))
}

fn flag_position(raw: &str, flag: &str) -> Option<usize> {
    let mut quote = None;
    let mut depth = 0usize;
    let mut escaped = false;
    for (index, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            }
            continue;
        }
        if matches!(ch, '"' | '\'') {
            quote = Some(ch);
            continue;
        }
        if ch == '(' {
            depth += 1;
            continue;
        }
        if ch == ')' {
            depth = depth.saturating_sub(1);
            continue;
        }
        if depth == 0
            && (index == 0 || raw[..index].ends_with(char::is_whitespace))
            && raw.get(index..).is_some_and(|tail| {
                tail.get(..flag.len())
                    .is_some_and(|value| value.eq_ignore_ascii_case(flag))
                    && tail.get(flag.len()..).is_some_and(|after| {
                        after.is_empty()
                            || after.starts_with(char::is_whitespace)
                            || after.starts_with('=')
                    })
            })
        {
            return Some(index);
        }
    }
    None
}

fn strip_flag(raw: &str, flag: &str) -> Option<String> {
    let index = flag_position(raw, flag)?;
    let end = index + flag.len();
    if raw.get(end..).is_some_and(|tail| tail.starts_with('=')) {
        return None;
    }
    Some(
        format!("{} {}", raw[..index].trim(), raw[end..].trim())
            .trim()
            .to_owned(),
    )
}

fn strip_value_flag(raw: &str, flag: &str) -> Option<(String, String)> {
    let index = flag_position(raw, flag)?;
    let tail = raw.get(index + flag.len()..)?;
    let tail = tail.strip_prefix('=').unwrap_or(tail).trim_start();
    let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
    let value = tail[..end].trim().to_owned();
    if value.is_empty() {
        return None;
    }
    let rest = tail[end..].trim();
    Some((
        format!("{} {rest}", raw[..index].trim()).trim().to_owned(),
        value,
    ))
}

fn same_path(left: &Path, right: &Path) -> bool {
    let normalize = |path: &Path| {
        let raw = paths::absolute(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/");
        if cfg!(windows) {
            raw.to_ascii_lowercase()
        } else {
            raw
        }
    };
    normalize(left) == normalize(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_respect_quotes_parentheses_and_scope_conflicts() -> Result<(), Error> {
        assert_eq!(
            split_scope("--scope=project Read(src/**)", RuleScope::Session)?,
            ("Read(src/**)".to_owned(), RuleScope::Project)
        );
        assert_eq!(
            split_scope("Read(src/**) --scope project", RuleScope::Session)?,
            ("Read(src/**)".to_owned(), RuleScope::Project)
        );
        assert_eq!(
            split_scope("--session Read(src/**) --scope=session", RuleScope::Machine)?,
            ("Read(src/**)".to_owned(), RuleScope::Session)
        );
        assert!(split_scope("Read(src/**) --scope project --session", RuleScope::Session).is_err());
        assert!(split_scope("Read(src/**) --scope", RuleScope::Session).is_err());
        let quoted = r#""D:\a --scope machine\file" --scope project"#;
        assert!(
            flag_position(quoted, "--scope")
                .is_some_and(|index| quoted[index..].starts_with("--scope project"))
        );
        assert_eq!(flag_position("Shell(echo --json)", "--json"), None);
        assert_eq!(
            strip_flag("Shell(git status) --json", "--json"),
            Some("Shell(git status)".to_owned())
        );
        Ok(())
    }
}
