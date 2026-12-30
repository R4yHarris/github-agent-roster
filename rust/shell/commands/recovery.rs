use crate::json::Value;
use crate::shell::{ShellAction, ShellSession, clean_display};
use crate::state::secure;
use crate::text::Text;
use crate::{Error, arguments, domain, paths};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Checkpoint {
    List,
    Undo,
    Rewind,
}

impl ShellSession {
    pub(super) fn command_checkpoints(
        &self,
        action: Checkpoint,
        raw_args: &str,
    ) -> Result<ShellAction, Error> {
        let Some(wt) = &self.last_worktree else {
            return Err(Error::new(
                "Error",
                "Run or resume a task worktree before using checkpoints.",
            ));
        };
        let Some(task) = &self.last_task else {
            return Err(Error::new(
                "Error",
                "Run or resume a task worktree before using checkpoints.",
            ));
        };
        let cp_identity = task.strip_prefix("issue-").unwrap_or(task.as_str());
        let primary_dir = wt.join(".roster").join("checkpoints").join(cp_identity);
        let read_numbered_records = || -> Result<Vec<Value>, Error> {
            if !primary_dir.is_dir() {
                return Ok(Vec::new());
            }
            let mut numbered = Vec::new();
            for name in secure::entries(&primary_dir)? {
                if !name.is_empty()
                    && !name.starts_with('0')
                    && name.bytes().all(|b| b.is_ascii_digit())
                {
                    let n = crate::start::parse_issue_number(&name).map_err(|_| {
                        Error::new(
                            "Error",
                            "Checkpoint metadata does not match the requested task",
                        )
                    })?;
                    numbered.push((n, name));
                }
            }
            numbered.sort_by_key(|(n, _)| *n);
            let mut records = Vec::with_capacity(numbered.len());
            let time_re = regex_lite::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$")
                .map_err(|e| Error::new("Error", e.to_string()))?;
            for (expected_num, name) in numbered {
                let file = primary_dir.join(name);
                let snap = secure::read(&file, 262_144)?
                    .ok_or_else(|| Error::new("Error", "Checkpoint metadata disappeared"))?;
                if paths::file_information(&file)?.links != 1 {
                    return Err(Error::new(
                        "Error",
                        "Checkpoint metadata must be a bounded regular single-link file",
                    ));
                }
                let text = String::from_utf8(snap.bytes)
                    .map_err(|_| Error::new("Error", "Checkpoint metadata is invalid"))?;
                let rec = crate::json::parse(&Text::from(text.as_str()))
                    .map_err(|_| Error::new("Error", "Checkpoint metadata is invalid"))?;
                let status = clean_display(rec.get("status"), "");
                let tree = clean_display(rec.get("tree"), "");
                let time = clean_display(rec.get("time"), "");
                let valid_oid = [40, 64].contains(&tree.len())
                    && tree
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                let scope_ok = rec
                    .get("scope")
                    .and_then(domain::items)
                    .is_some_and(|s| s.len() <= 64 && s.iter().all(|f| f.as_string().is_some()));
                if domain::safe_integer(rec.get("number")) != Some(expected_num)
                    || !domain::is_text(rec.get("task"), task)
                    || !domain::is_text(rec.get("seat"), "coder")
                    || !matches!(status.as_str(), "before-write" | "verified")
                    || !valid_oid
                    || !domain::is_text(
                        rec.get("ref"),
                        &format!("refs/roster/checkpoints/{task}/{expected_num}"),
                    )
                    || !scope_ok
                    || !time_re.is_match(&time)
                {
                    return Err(Error::new(
                        "Error",
                        "Checkpoint metadata does not match the requested task",
                    ));
                }
                records.push(rec);
            }
            Ok(records)
        };
        if action == Checkpoint::List {
            if !raw_args.is_empty() {
                return Err(Error::type_error("Use /checkpoints."));
            }
            let mut records = read_numbered_records()?;
            if records.is_empty() {
                let cp_dir = wt
                    .join(".roster")
                    .join("checkpoints")
                    .join(&crate::identity::sha256_hex(task.as_bytes())[..16]);
                let records_file = cp_dir.join("records.jsonl");
                if let Some(snap) = secure::read(&records_file, 65_536)? {
                    let text = String::from_utf8(snap.bytes)
                        .map_err(|e| Error::new("Error", e.to_string()))?;
                    for line in text.lines().filter(|l| !l.trim().is_empty()) {
                        records.push(crate::json::parse(&Text::from(line))?);
                    }
                }
            }
            if records.is_empty() {
                return Ok(ShellAction::Continue("No checkpoints.\n".to_owned()));
            }
            let mut out = String::new();
            for rec in &records {
                let num = domain::safe_integer(rec.get("number")).unwrap_or(0);
                let seat = clean_display(rec.get("seat"), "-");
                let status = clean_display(rec.get("status"), "-");
                let time = clean_display(rec.get("time"), "-");
                out.push_str(&format!("{num} | {seat} | {status} | {time}\n"));
            }
            return Ok(ShellAction::Continue(out));
        }
        if action == Checkpoint::Undo {
            if !raw_args.is_empty() {
                return Err(Error::type_error(
                    "Use /undo for the latest checkpoint only.",
                ));
            }
        } else {
            let _ = crate::start::parse_issue_number(raw_args)
                .map_err(|_| Error::type_error("Use /rewind N."))?;
        }
        if secure::read(&wt.join("TASK.md"), 65_536)?.is_none() {
            return Err(Error::new(
                "Error",
                "Rewind requires the current TASK.md product scope.",
            ));
        }
        crate::execution::checkpoints::require_restore_integration()?;
        unreachable!()
    }

    pub(super) fn command_resume(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            let wt_root = self.current_root().join(".worktrees");
            if !wt_root.is_dir() {
                return Ok(ShellAction::Continue("No local issue runs.\n".to_owned()));
            }
            let mut found = Vec::new();
            for name in secure::entries(&wt_root)? {
                if let Some(num_str) = name.strip_prefix("issue-") {
                    if let Ok(number) = crate::start::parse_issue_number(num_str) {
                        let wt = wt_root.join(&name);
                        if let Ok(info) = crate::start::inspect_local_issue_worktree(number, &wt) {
                            found.push((number, info));
                        }
                    }
                }
            }
            found.sort_by_key(|(number, _)| *number);
            if found.is_empty() {
                return Ok(ShellAction::Continue("No local issue runs.\n".to_owned()));
            }
            let mut out = String::new();
            for (number, info) in found {
                let title = clean_display(info.get("issue").and_then(|iss| iss.get("title")), "-");
                let seat = clean_display(info.get("seat"), "coder");
                let state = clean_display(info.get("state"), "idle");
                out.push_str(&format!(
                    "#{number} | {title} | {seat} | {state} | issue-{number}\n"
                ));
            }
            return Ok(ShellAction::Continue(out));
        }
        if let Some(id) = raw_args.strip_prefix("session ").map(str::trim) {
            return self.command_session_resume(id);
        }
        if raw_args.eq_ignore_ascii_case("latest")
            || (raw_args.len() >= 8
                && raw_args.len() <= 16
                && raw_args.bytes().all(|byte| byte.is_ascii_hexdigit())
                && raw_args
                    .bytes()
                    .any(|byte| matches!(byte, b'a'..=b'f' | b'A'..=b'F')))
        {
            return self.command_session_resume(raw_args);
        }
        let parts = arguments::split(&Text::from(raw_args), "Use /resume [N] [--green].")?
            .into_iter()
            .map(|w| w.to_utf8())
            .collect::<Result<Vec<_>, _>>()?;
        let green = parts.len() == 2 && parts[1] == "--green";
        if !green && parts.len() != 1 {
            return Err(Error::type_error("Use /resume [N] [--green]."));
        }
        let number = parts
            .first()
            .and_then(|s| crate::start::parse_issue_number(s).ok())
            .ok_or_else(|| Error::type_error("Use /resume [N] [--green]."))?;
        let root = self.current_root();
        let wt = root.join(".worktrees").join(format!("issue-{number}"));
        let info = crate::start::inspect_local_issue_worktree(number, &wt)?;
        if green {
            if info.get("planMode") == Some(&Value::Boolean(true)) {
                return Err(Error::new(
                    "Error",
                    "Green resume requires an executable TASK.md, not a plan",
                ));
            }
            if secure::read(&wt.join("TASK.md"), 65_536)?.is_none() {
                return Err(Error::new(
                    "Error",
                    "Green resume requires the current TASK.md",
                ));
            }
            crate::execution::checkpoints::require_restore_integration()?;
        }
        self.last_worktree = Some(wt);
        self.last_issue = Some(number);
        self.last_task = Some(format!("issue-{number}"));
        super::clear_todos(&mut self.display)?;
        let state = clean_display(info.get("state"), "idle");
        let _ = domain::put(&mut self.display, "issue", Value::Number(number as f64));
        let _ = domain::put(&mut self.display, "state", Value::string(&state));
        Ok(ShellAction::Continue(format!(
            "Resumed local issue #{number} ({state}).\n"
        )))
    }
}
