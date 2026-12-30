use crate::json::Value;
use crate::paths::{self, FileInformation};
use crate::shell::banner::run_banner_git;
use crate::shell::session::AgentSnapshot;
use crate::shell::{ShellAction, ShellSession, clean_display, format_elapsed};
use crate::state::{redaction, secure};
use crate::text::Text;
use crate::{Error, domain, start};
use std::fs;
use std::io::{self, Read};
use std::path::Path;

const AGENTS_USAGE: &str = "Use /agents [status|tree|list|show N] [--json] or /processes.";
const CHILD_USAGE: &str = "Use /agents show N [--json] (/processes is an alias).";
const CHILD_LIST_LIMIT: usize = 32;
const CHILD_LIST_HINT: &str =
    "Use /agents show N to inspect a child when idle or /agents tree for live observations.";
const ARTIFACTS: [&str; 9] = [
    "ASSIGNMENT.md",
    "RECIPE.yml",
    "TASK.md",
    "ESTIMATE.md",
    "PLAN.md",
    "CONTEXT.md",
    "RESEARCH.md",
    "RESULT.md",
    "REVIEW.md",
];
const ARTIFACT_BYTES: u64 = 65_536;
const LOG_BYTES: u64 = 2 * 1024 * 1024;
const TOTAL_LOG_BYTES: usize = 8 * 1024 * 1024;
const LOG_COUNT: usize = 16;

fn child_error(number: u64, message: &str) -> Error {
    Error::new(
        "WorktreeOwnershipError",
        format!("Issue worktree #{number}: {message}"),
    )
}

fn registrations(
    root: &Path,
) -> Result<(paths::RepositoryPaths, Vec<start::Worktree>), &'static str> {
    let current = paths::repository_paths(root)
        .map_err(|_| "current directory is not a Git repository; inspection refused")?;
    let raw = run_banner_git(
        &current.worktree,
        &[
            "--no-optional-locks",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
    )
    .map_err(|_| "cannot read Git worktree registrations")?;
    let inventory = start::parse_inventory(raw.as_bytes())
        .map_err(|_| "Git worktree registrations are invalid or ambiguous")?;
    Ok((current, inventory))
}

fn ordinary_issue(branch: &str) -> Option<u64> {
    let issue = start::parse_issue_branch(branch)?;
    issue.attempt.is_none().then_some(issue.number)
}

fn registered_child(root: &Path, number: u64) -> Result<start::Worktree, Error> {
    let (current, inventory) =
        registrations(root).map_err(|message| child_error(number, message))?;
    let matching = inventory
        .iter()
        .filter(|worktree| worktree.branch.as_deref().and_then(ordinary_issue) == Some(number))
        .collect::<Vec<_>>();
    if matching.is_empty() {
        return Err(child_error(number, "no registered issue worktree"));
    }
    if matching.len() != 1 {
        return Err(child_error(number, "ambiguous Git worktree registrations"));
    }
    let worktree = matching
        .first()
        .ok_or_else(|| child_error(number, "no registered issue worktree"))?;
    if worktree.prunable {
        return Err(child_error(
            number,
            "registered worktree is missing or prunable; inspection refused",
        ));
    }
    let metadata = match fs::symlink_metadata(&worktree.path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(child_error(
                number,
                "registered worktree is missing; inspection refused",
            ));
        }
        Err(_) => return Err(child_error(number, "cannot inspect registered worktree")),
    };
    if !metadata.is_dir() || secure::linked(&metadata) {
        return Err(child_error(
            number,
            "registered path is foreign or unsafe; inspection refused",
        ));
    }
    let marker = worktree.path.join(".git");
    match fs::symlink_metadata(&marker) {
        Ok(metadata) if !secure::linked(&metadata) => {}
        Ok(_) => {
            return Err(child_error(
                number,
                "registered Git marker is foreign or unsafe; inspection refused",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(child_error(
                number,
                "registered worktree is missing its Git marker; inspection refused",
            ));
        }
        Err(_) => return Err(child_error(number, "cannot inspect registered Git marker")),
    }
    let selected = paths::repository_paths(&worktree.path).map_err(|_| {
        child_error(
            number,
            "registered Git marker is missing or foreign; inspection refused",
        )
    })?;
    if paths::file_information(&selected.common_dir)?.identity
        != paths::file_information(&current.common_dir)?.identity
    {
        return Err(child_error(
            number,
            "registered worktree belongs to a foreign repository; inspection refused",
        ));
    }
    if selected.git_dir == selected.common_dir {
        return Err(child_error(
            number,
            "registration is the repository root, not a linked child worktree; inspection refused",
        ));
    }
    Ok((*worktree).clone())
}

fn registration_path(path: &Path, number: u64) -> Result<&str, Error> {
    let path = path
        .to_str()
        .ok_or_else(|| child_error(number, "worktree path must be Unicode"))?;
    if path.len() > 1024
        || path.chars().any(|ch| {
            ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Ok("[omitted]");
    }
    Ok(path)
}

fn list_children(session: &ShellSession, json: bool) -> Result<ShellAction, Error> {
    let (_, inventory) = registrations(&session.session_repository_root()).map_err(|message| {
        Error::new(
            "WorktreeOwnershipError",
            format!("Child worktrees: {message}"),
        )
    })?;
    render_child_list(&inventory, json, &session.redaction_config()?).map(ShellAction::Continue)
}

fn render_child_list(
    inventory: &[start::Worktree],
    json: bool,
    config: &redaction::Config,
) -> Result<String, Error> {
    let mut children = inventory
        .iter()
        .skip(1)
        .filter_map(|worktree| {
            let branch = worktree.branch.as_deref()?;
            Some((ordinary_issue(branch)?, branch, worktree))
        })
        .collect::<Vec<_>>();
    children.sort_unstable_by_key(|(number, ..)| *number);
    let total = children.len();
    children.truncate(CHILD_LIST_LIMIT);
    let mut rows = Vec::new();
    let mut out = if total == 0 {
        "No registered child issue worktrees.\n".to_owned()
    } else {
        format!(
            "Registered child issue worktrees ({} of {total}):\n",
            children.len()
        )
    };
    for (number, branch, worktree) in children {
        let path = registration_path(&worktree.path, number)?;
        if json {
            rows.push(Value::object(vec![
                ("issue", Value::Number(number as f64)),
                ("branch", Value::string(branch)),
                ("worktree", Value::string(path)),
                ("gitLocked", Value::Boolean(worktree.locked)),
                ("prunable", Value::Boolean(worktree.prunable)),
            ]));
        } else {
            out.push_str(&format!(
                "  #{number} | {branch} | Git lock: {} | Prunable: {} | {path}\n",
                if worktree.locked { "yes" } else { "no" },
                if worktree.prunable { "yes" } else { "no" },
            ));
        }
    }
    if json {
        let report = Value::object(vec![
            ("authority", Value::string("git-registration-only")),
            ("total", Value::Number(total as f64)),
            ("truncated", Value::Boolean(total > CHILD_LIST_LIMIT)),
            ("children", Value::Array(rows)),
            ("hint", Value::string(CHILD_LIST_HINT)),
        ]);
        return Ok(format!("{}\n", redaction::record(&report, config)?.json()));
    }
    out.push_str(&format!(
        "Git registrations only, not worker liveness. {CHILD_LIST_HINT}\n"
    ));
    redaction::evidence(&Text::from(out.as_str()), config).to_utf8()
}

fn git_dirty(worktree: &Path, number: u64) -> Result<bool, Error> {
    let output = run_banner_git(
        worktree,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotePath=true",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v1",
            "--branch",
            "--untracked-files=normal",
        ],
    )
    .map_err(|_| child_error(number, "cannot inspect registered Git worktree state"))?;
    let mut lines = output.lines();
    if !lines.next().is_some_and(|line| line.starts_with("## ")) {
        return Err(child_error(number, "Git worktree state is invalid"));
    }
    Ok(lines.any(|line| !line.is_empty()))
}

fn regular_file(root: &Path, file: &Path) -> Result<Option<FileInformation>, Error> {
    paths::ensure_local_path(file, root)?;
    let metadata = match fs::symlink_metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(secure::io_error("Inspect child worktree file", file, error)),
    };
    if !metadata.is_file() || secure::linked(&metadata) {
        return Err(Error::new(
            "WorktreeOwnershipError",
            "Child worktree evidence must be a regular, unlinked file",
        ));
    }
    let information = paths::file_information(file)?;
    if information.links != 1 {
        return Err(Error::new(
            "WorktreeOwnershipError",
            "Child worktree evidence must be a single-link file",
        ));
    }
    Ok(Some(information))
}

fn read_evidence(root: &Path, file: &Path, maximum: u64) -> Result<Option<(Vec<u8>, bool)>, Error> {
    let Some(before) = regular_file(root, file)? else {
        return Ok(None);
    };
    let mut handle = fs::File::open(file)
        .map_err(|error| secure::io_error("Open child worktree evidence", file, error))?;
    let opened = paths::handle_information(&handle)?;
    if opened.identity != before.identity || opened.links != 1 {
        return Err(Error::new(
            "WorktreeOwnershipError",
            "Child worktree evidence changed while opening",
        ));
    }
    let mut bytes = Vec::new();
    (&mut handle)
        .take(maximum + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| secure::io_error("Read child worktree evidence", file, error))?;
    let truncated = bytes.len() as u64 > maximum;
    if truncated {
        bytes.truncate(maximum as usize);
    }
    let after = regular_file(root, file)?.ok_or_else(|| {
        Error::new(
            "WorktreeOwnershipError",
            "Child worktree evidence disappeared while reading",
        )
    })?;
    if after.identity != before.identity || after.links != 1 {
        return Err(Error::new(
            "WorktreeOwnershipError",
            "Child worktree evidence changed while reading",
        ));
    }
    Ok(Some((bytes, truncated)))
}

fn safe_text(value: &str, limit: usize) -> String {
    if value.len() > limit {
        return "[omitted]".to_owned();
    }
    let safe = crate::ask::strip_vt_and_controls(value);
    safe.chars()
        .map(|ch| {
            if matches!(ch, '\t' | '\n' | '\r') {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn display_field(value: Option<&Value>, limit: usize) -> Option<String> {
    let value = value.and_then(Value::as_string)?.to_utf8().ok()?;
    let safe = safe_text(&value, limit);
    (!safe.is_empty() && safe != "-").then_some(safe)
}

fn optional(value: Option<String>) -> Value {
    value.map_or(Value::Null, |value| Value::string(&value))
}

fn assignment_field<'a>(source: &'a str, prefix: &str) -> Option<&'a str> {
    let mut found = None;
    for line in source.lines() {
        if line == "## Ask" {
            break;
        }
        if let Some(value) = line.strip_prefix(prefix) {
            if found.replace(value).is_some() {
                return None;
            }
        }
    }
    found
}

fn issue_url_number(url: &str) -> Option<u64> {
    let valid = |part: &str| {
        (1..=100).contains(&part.len())
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    };
    let parts = url
        .strip_prefix("https://github.com/")?
        .split('/')
        .collect::<Vec<_>>();
    let [owner, repo, kind, issue] = parts.as_slice() else {
        return None;
    };
    if !valid(owner) || !valid(repo) || *kind != "issues" {
        return None;
    }
    start::parse_issue_number(issue).ok()
}

fn assignment(source: &str, number: u64) -> Result<(Option<String>, Option<u64>), Error> {
    let foreign = || {
        child_error(
            number,
            "ASSIGNMENT.md belongs to a foreign or invalid issue; inspection refused",
        )
    };
    let first = source.lines().next().ok_or_else(foreign)?;
    let title = match first {
        "# Assignment" => {
            let declared = assignment_field(source, "- Issue number: ")
                .and_then(|value| start::parse_issue_number(value).ok());
            let url = assignment_field(source, "- Issue URL: ").and_then(issue_url_number);
            if declared != Some(number) || url != Some(number) {
                return Err(foreign());
            }
            assignment_field(source, "- Title: ")
                .map(|value| safe_text(value, 240))
                .filter(|value| !value.is_empty())
        }
        "# Local assignment" => {
            let task = format!("issue-{number}");
            let reference = format!("issue:{number}");
            if assignment_field(source, "Task: ") != Some(task.as_str())
                || assignment_field(source, "Reference: ") != Some(reference.as_str())
            {
                return Err(foreign());
            }
            if let Some(session) = assignment_field(source, "Session: ") {
                let prefix = format!("roster-{number}-");
                if !session.starts_with(&prefix)
                    || session.len() <= prefix.len()
                    || session.len() > 64
                    || !session.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                    })
                {
                    return Err(foreign());
                }
            }
            None
        }
        _ => return Err(foreign()),
    };
    let wave = assignment_field(source, "- Wave: ")
        .map(|value| {
            value
                .parse::<u64>()
                .ok()
                .filter(|number| value.len() == 1 && (1..=8).contains(number))
                .ok_or_else(|| child_error(number, "ASSIGNMENT.md has invalid wave metadata"))
        })
        .transpose()?;
    Ok((title, wave))
}

fn artifact_verdict(
    bytes: &[u8],
    truncated: bool,
    prefix: &str,
    accepted: &[&str],
) -> Option<String> {
    let mut source = String::from_utf8_lossy(bytes).into_owned();
    if truncated && !source.ends_with('\n') {
        let end = source.rfind('\n')?;
        source.truncate(end + 1);
    }
    let mut verdict = None;
    for line in source.lines() {
        let Some(value) = line.strip_prefix(prefix) else {
            continue;
        };
        if accepted.contains(&value) {
            if verdict.is_some_and(|prior| prior != value) {
                return None;
            }
            verdict = Some(value);
        }
    }
    verdict.map(str::to_owned)
}

fn log_name(name: &str, number: u64) -> bool {
    let prefix = format!("roster-{number}-");
    name.strip_prefix(&prefix)
        .and_then(|name| name.strip_suffix(".log"))
        .is_some_and(|suffix| {
            (1..=64).contains(&suffix.len())
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn log_word(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_string)
        .and_then(|value| value.to_utf8().ok())
        .filter(|value| {
            (1..=64).contains(&value.len())
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

#[derive(Default)]
struct ChildLog {
    name: String,
    format: &'static str,
    seat: Option<String>,
    event: Option<String>,
    state: Option<String>,
    sequence: Option<u64>,
    partial: bool,
}

impl ChildLog {
    fn value(&self, session: &ShellSession) -> Result<Value, Error> {
        Ok(Value::object(vec![
            ("name", Value::string(&session.redact_text(&self.name)?)),
            ("format", Value::string(self.format)),
            ("seat", optional(self.seat.clone())),
            ("event", optional(self.event.clone())),
            ("state", optional(self.state.clone())),
            (
                "lastCompleteSequence",
                self.sequence
                    .map_or(Value::Null, |sequence| Value::Number(sequence as f64)),
            ),
            ("partialLineIgnored", Value::Boolean(self.partial)),
        ]))
    }
}

fn native_log(log: &mut ChildLog, line: &str, sequence: u64) -> Result<(), Error> {
    let invalid = || {
        Error::new(
            "RunLogError",
            "Child worktree log has invalid complete metadata",
        )
    };
    let record = crate::json::parse(&Text::from(line)).map_err(|_| invalid())?;
    if record.get("schema_version") != Some(&Value::Number(1.0))
        || domain::safe_integer(record.get("sequence")) != Some(sequence)
    {
        return Err(invalid());
    }
    let seat = log_word(record.get("seat")).ok_or_else(invalid)?;
    if !matches!(seat.as_str(), "host" | "planner" | "coder" | "reviewer") {
        return Err(invalid());
    }
    if seat != "host" {
        log.seat = Some(seat);
    }
    let event = log_word(record.get("event")).ok_or_else(invalid)?;
    let status = log_word(record.get("status")).ok_or_else(invalid)?;
    if event != "observation" {
        log.state = Some(status);
    }
    log.event = Some(event);
    log.sequence = Some(sequence);
    Ok(())
}

fn text_log(log: &mut ChildLog, line: &str, re: &regex_lite::Regex) -> Result<(), Error> {
    let invalid = || {
        Error::new(
            "RunLogError",
            "Child worktree log has invalid complete metadata",
        )
    };
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.len() > 2048 || line.chars().any(|ch| ch.is_control()) {
        return Err(invalid());
    }
    let captures = re.captures(line).ok_or_else(invalid)?;
    let prefix = captures.get(1).ok_or_else(invalid)?.as_str();
    let seat = captures.get(2).ok_or_else(invalid)?.as_str();
    let metadata = captures.get(3).ok_or_else(invalid)?.as_str();
    let (event, state) = if prefix == "start seat" {
        ("seat-start", Some("running"))
    } else if metadata.starts_with("error ") {
        ("error", Some("failed"))
    } else if metadata.starts_with("waiting ") || metadata.starts_with("stall ") {
        ("waiting", Some("waiting"))
    } else if metadata.starts_with("elapsed_ms=") || metadata.starts_with("completion ") {
        ("completion", Some("completed"))
    } else if metadata.starts_with("tool ") {
        ("tool", Some("running"))
    } else if metadata.starts_with("wrote ") {
        ("wrote", Some("running"))
    } else {
        ("observation", None)
    };
    log.seat = Some(seat.to_owned());
    log.event = Some(event.to_owned());
    if let Some(state) = state {
        log.state = Some(state.to_owned());
    }
    Ok(())
}

fn project_log(name: &str, bytes: &[u8]) -> Result<ChildLog, Error> {
    let text_re = regex_lite::Regex::new(
        r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z (start seat|seat) (planner|coder|reviewer) (.+)$",
    )
    .map_err(|_| {
        Error::new(
            "RunLogError",
            "Child worktree log metadata pattern is invalid",
        )
    })?;
    let complete = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |last| last + 1);
    let mut log = ChildLog {
        name: name.to_owned(),
        format: "empty",
        partial: complete < bytes.len(),
        ..ChildLog::default()
    };
    if complete == 0 {
        return Ok(log);
    }
    let source = std::str::from_utf8(&bytes[..complete]).map_err(|_| {
        Error::new(
            "RunLogError",
            "Complete child worktree log records must be UTF-8",
        )
    })?;
    for (sequence, line) in source.split_terminator('\n').enumerate() {
        if line.trim().is_empty() {
            return Err(Error::new(
                "RunLogError",
                "Child worktree log framing is invalid",
            ));
        }
        if sequence == 0 {
            log.format = if line.starts_with('{') {
                "native"
            } else {
                "text"
            };
        }
        match log.format {
            "native" => native_log(&mut log, line, sequence as u64)?,
            _ => text_log(&mut log, line, &text_re)?,
        }
    }
    Ok(log)
}

fn child_logs(root: &Path, number: u64) -> Result<Vec<ChildLog>, Error> {
    let directory = root.join(".roster").join("runs");
    paths::ensure_local_path(&directory, root)?;
    let names = secure::entries_bounded(&directory, 256)?;
    let matching = names
        .iter()
        .filter(|name| log_name(name, number))
        .collect::<Vec<_>>();
    if matching.len() > LOG_COUNT {
        return Err(child_error(number, "more than 16 matching child log files"));
    }
    let mut total = 0;
    let mut logs = Vec::new();
    for name in matching {
        let Some((bytes, truncated)) = read_evidence(root, &directory.join(name), LOG_BYTES)?
        else {
            continue;
        };
        if truncated {
            return Err(child_error(number, "child log exceeds 2 MiB"));
        }
        total += bytes.len();
        if total > TOTAL_LOG_BYTES {
            return Err(child_error(number, "matching child logs exceed 8 MiB"));
        }
        logs.push(project_log(name, &bytes)?);
    }
    Ok(logs)
}

fn observed_child(display: &Value, number: u64) -> Option<Value> {
    if let Some(row) = display
        .get("waves")
        .and_then(domain::items)
        .unwrap_or(&[])
        .iter()
        .rev()
        .find(|row| domain::safe_integer(row.get("issue")) == Some(number))
    {
        let wave = domain::safe_integer(row.get("wave"))
            .filter(|wave| (1..=8).contains(wave))
            .map_or(Value::Null, |wave| Value::Number(wave as f64));
        return Some(Value::object(vec![
            ("issue", Value::Number(number as f64)),
            ("wave", wave),
            ("seat", optional(display_field(row.get("seat"), 128))),
            ("state", optional(display_field(row.get("state"), 128))),
            ("model", optional(display_field(row.get("model"), 128))),
        ]));
    }
    (domain::safe_integer(display.get("issue")) == Some(number)).then(|| {
        Value::object(vec![
            ("issue", Value::Number(number as f64)),
            ("wave", Value::Null),
            ("seat", optional(display_field(display.get("seat"), 128))),
            ("state", optional(display_field(display.get("state"), 128))),
            ("model", optional(display_field(display.get("model"), 128))),
        ])
    })
}

fn redact_observed(value: &Value, session: &ShellSession) -> Result<Value, Error> {
    let mut result = value.clone();
    for field in ["seat", "state", "model"] {
        if let Some(text) = value.get(field).and_then(Value::as_string) {
            domain::put(
                &mut result,
                field,
                Value::string(&session.redact_text(&text.to_utf8()?)?),
            )?;
        }
    }
    Ok(result)
}

fn show_child(session: &ShellSession, number: u64, json: bool) -> Result<ShellAction, Error> {
    let root = session.session_repository_root();
    let registered = registered_child(&root, number)?;
    let selected = &registered.path;
    let branch = registered
        .branch
        .as_deref()
        .ok_or_else(|| child_error(number, "registered worktree has no issue branch"))?;
    let dirty = git_dirty(selected, number)?;
    let mut artifacts = Vec::new();
    let mut title = None;
    let mut wave = None;
    let mut review = None;
    let mut checks = None;
    for name in ARTIFACTS {
        let file = selected.join(name);
        if regular_file(selected, &file)?.is_none() {
            continue;
        }
        artifacts.push(name);
        match name {
            "ASSIGNMENT.md" => {
                let Some((bytes, truncated)) = read_evidence(selected, &file, ARTIFACT_BYTES)?
                else {
                    return Err(child_error(
                        number,
                        "ASSIGNMENT.md disappeared while reading",
                    ));
                };
                if truncated {
                    return Err(child_error(number, "ASSIGNMENT.md exceeds 64 KiB"));
                }
                let source = std::str::from_utf8(&bytes)
                    .map_err(|_| child_error(number, "ASSIGNMENT.md must be UTF-8"))?;
                (title, wave) = assignment(source, number)?;
            }
            "RESULT.md" | "REVIEW.md" => {
                let Some((bytes, truncated)) = read_evidence(selected, &file, ARTIFACT_BYTES)?
                else {
                    return Err(child_error(
                        number,
                        "child artifact disappeared while reading",
                    ));
                };
                if name == "RESULT.md" {
                    checks = artifact_verdict(&bytes, truncated, "Checks: ", &["PASS", "FAIL"])
                        .map(|value| value.to_ascii_lowercase());
                } else {
                    review = artifact_verdict(&bytes, truncated, "Verdict: ", &["pass", "fail"]);
                }
            }
            _ => {}
        }
    }
    let logs = child_logs(selected, number)?;
    let canonical = format!("roster-{number}-coder.log");
    let selected_log = logs
        .iter()
        .find(|log| log.name == canonical)
        .or_else(|| (logs.len() == 1).then(|| logs.first()).flatten());
    let observed = observed_child(&session.display, number)
        .map(|value| redact_observed(&value, session))
        .transpose()?;
    let observed_wave = observed
        .as_ref()
        .and_then(|value| value.get("wave"))
        .and_then(|value| domain::safe_integer(Some(value)));
    let observed_seat = observed
        .as_ref()
        .and_then(|value| value.get("seat"))
        .and_then(|value| display_field(Some(value), 128));
    let observed_state = observed
        .as_ref()
        .and_then(|value| value.get("state"))
        .and_then(|value| display_field(Some(value), 128));
    let seat = selected_log
        .and_then(|log| log.seat.clone())
        .or(observed_seat);
    let event = selected_log.and_then(|log| log.event.clone());
    let state = selected_log
        .and_then(|log| log.state.clone())
        .or(observed_state)
        .or_else(|| match review.as_deref() {
            Some("pass") => Some("passed".to_owned()),
            Some("fail") => Some("failed".to_owned()),
            _ if checks.as_deref() == Some("fail") => Some("failed".to_owned()),
            _ if checks.as_deref() == Some("pass") => Some("checked".to_owned()),
            _ if artifacts.contains(&"PLAN.md")
                && !artifacts.contains(&"TASK.md")
                && !artifacts.contains(&"RECIPE.yml") =>
            {
                Some("planning".to_owned())
            }
            _ if artifacts.contains(&"ASSIGNMENT.md") => Some("idle".to_owned()),
            _ => None,
        });
    let path = selected
        .to_str()
        .ok_or_else(|| child_error(number, "worktree path must be Unicode"))?;
    let path = session.redact_text(&safe_text(path, 1024))?;
    let title = title.map(|title| session.redact_text(&title)).transpose()?;
    let wave = wave.or(observed_wave);
    let value = Value::object(vec![
        ("issue", Value::Number(number as f64)),
        ("branch", Value::string(branch)),
        ("worktree", Value::string(&path)),
        ("registration", Value::string("registered")),
        ("gitLocked", Value::Boolean(registered.locked)),
        ("dirty", Value::Boolean(dirty)),
        ("title", optional(title)),
        (
            "wave",
            wave.map_or(Value::Null, |wave| Value::Number(wave as f64)),
        ),
        ("seat", optional(seat)),
        ("state", optional(state)),
        ("event", optional(event)),
        ("review", optional(review)),
        ("checks", optional(checks)),
        (
            "artifacts",
            Value::Array(artifacts.iter().map(|name| Value::string(name)).collect()),
        ),
        (
            "logs",
            Value::Array(
                logs.iter()
                    .map(|log| log.value(session))
                    .collect::<Result<_, _>>()?,
            ),
        ),
        ("observed", observed.unwrap_or(Value::Null)),
        ("authority", Value::string("local-observation-only")),
    ]);
    if json {
        return Ok(ShellAction::Continue(format!(
            "{}\n",
            session.redact_text(&value.json())?
        )));
    }
    let field = |name| clean_display(value.get(name), "-");
    let mut out = format!(
        "Child agent #{number}\nBranch: {} | Worktree: {path}\nRegistration: registered | Git lock: {} | Dirty: {}\nTitle: {} | Wave: {}\nSeat: {} | State: {} | Event: {}\nReview: {} | Checks: {}\n",
        field("branch"),
        if registered.locked { "yes" } else { "no" },
        if dirty { "yes" } else { "no" },
        field("title"),
        field("wave"),
        field("seat"),
        field("state"),
        field("event"),
        field("review"),
        field("checks"),
    );
    if artifacts.is_empty() {
        out.push_str("Artifacts: -\n");
    } else {
        out.push_str(&format!("Artifacts: {}\n", artifacts.join(", ")));
    }
    if logs.is_empty() {
        out.push_str("Logs: -\n");
    } else {
        for log in &logs {
            out.push_str(&format!(
                "Log: {} | {} | seat:{} | event:{} | state:{} | partial:{}\n",
                session.redact_text(&log.name)?,
                log.format,
                log.seat.as_deref().unwrap_or("-"),
                log.event.as_deref().unwrap_or("-"),
                log.state.as_deref().unwrap_or("-"),
                if log.partial { "yes" } else { "no" },
            ));
        }
    }
    if let Some(observed) = value.get("observed").filter(|value| **value != Value::Null) {
        out.push_str(&format!(
            "Observed: wave:{} | {} | {} | {}\n",
            clean_display(observed.get("wave"), "-"),
            clean_display(observed.get("seat"), "-"),
            clean_display(observed.get("state"), "-"),
            clean_display(observed.get("model"), "-"),
        ));
    }
    out.push_str(
        "Local observation only; not worker liveness, verification, publication or OS PIDs.\n",
    );
    Ok(ShellAction::Continue(session.redact_text(&out)?))
}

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

enum AgentMode {
    Status,
    Tree,
    List,
    Show(u64),
}

struct AgentView {
    mode: AgentMode,
    json: bool,
}

impl AgentView {
    fn parse(raw_args: &str, live: bool) -> Result<Self, Error> {
        let mut json = false;
        let mut mode = None;
        let mut issue = None;
        for word in raw_args.split_whitespace() {
            match word {
                "status" | "tree" | "list" | "show" if mode.is_none() => mode = Some(word),
                "--json" if !json => json = true,
                number if mode == Some("show") && issue.is_none() => {
                    issue = Some(
                        start::parse_issue_number(number)
                            .map_err(|_| Error::type_error(CHILD_USAGE))?,
                    );
                }
                _ => {
                    return Err(Error::type_error(if mode == Some("show") {
                        CHILD_USAGE
                    } else {
                        AGENTS_USAGE
                    }));
                }
            }
        }
        let mode = match mode {
            Some("show") => AgentMode::Show(issue.ok_or_else(|| Error::type_error(CHILD_USAGE))?),
            Some("list") => AgentMode::List,
            Some("tree") => AgentMode::Tree,
            None if live => AgentMode::Tree,
            _ => AgentMode::Status,
        };
        Ok(Self { mode, json })
    }
}

impl ShellSession {
    pub(super) fn command_agents(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let view = AgentView::parse(raw_args, false)?;
        match view.mode {
            AgentMode::List => return list_children(self, view.json),
            AgentMode::Show(number) => return show_child(self, number, view.json),
            AgentMode::Status | AgentMode::Tree => {}
        }
        let steering = self
            .steering_inbox
            .lock()
            .map_err(|_| Error::new("Error", "Cannot inspect steering notes"))?
            .len();
        AgentSnapshot {
            display: &self.display,
            last_seat: self.last_measured_seat.as_ref().and_then(|v| v.get("seat")),
            last_worktree: self.last_worktree.as_deref(),
            queue_count: self.ask_queue.len(),
            queue_paused: self.queue_paused,
            queue_readiness: &self.queue_readiness(),
            steering,
            config: &self.redaction_config()?,
        }
        .render(view, false)
        .map(ShellAction::Continue)
    }
}

impl AgentSnapshot<'_> {
    pub(in crate::shell) fn live_agents(&self, raw_args: &str) -> Result<String, Error> {
        let view = AgentView::parse(raw_args, true)?;
        if matches!(view.mode, AgentMode::List | AgentMode::Show(_)) {
            return Ok("Child worktree inspection is available when idle; use /agents tree while running.\n".to_owned());
        }
        self.render(view, true)
    }

    fn render(&self, view: AgentView, live: bool) -> Result<String, Error> {
        let state = clean_display(
            self.display.get("state"),
            if live { "running" } else { "idle" },
        );
        let active = live
            || self.display.get("busy") == Some(&Value::Boolean(true))
            || matches!(
                state.as_str(),
                "running" | "planning" | "drafting" | "testing" | "reviewing" | "waiting"
            );
        let seat = if active {
            clean_display(self.display.get("seat"), "-")
        } else {
            "-".to_owned()
        };
        let last_seat = clean_display(self.last_seat, "-");
        let model = clean_display(self.display.get("model"), "-");
        let observed = display_field(self.display.get("worktree"), 1024);
        let (worktree, source) = if let Some(path) = observed.filter(|_| live) {
            (path, "observed")
        } else if let Some(path) = self.last_worktree.and_then(Path::to_str) {
            (safe_text(path, 1024), "last")
        } else {
            ("-".to_owned(), "-")
        };
        let phase = clean_display(self.display.get("agentPhase"), &state);
        let step = domain::safe_integer(self.display.get("agentStep"));
        let elapsed = if live || self.display.get("busy") == Some(&Value::Boolean(true)) {
            format_elapsed(
                self.display.get("startedAt").and_then(Value::as_number),
                crate::clock::now_milliseconds()? as f64,
            )
        } else {
            "-".to_owned()
        };
        let queue_outcome = self.display.get("lastQueueOutcome");
        let children = child_rows(self.display);
        if view.json {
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
                ("phase", Value::string(&phase)),
                (
                    "step",
                    step.map_or(Value::Null, |n| Value::Number(n as f64)),
                ),
                ("elapsed", Value::string(&elapsed)),
                ("model", Value::string(&model)),
                ("worktree", Value::string(&worktree)),
                ("worktreeSource", Value::string(source)),
                ("stopScope", Value::string("current-run-only")),
                (
                    "queue",
                    Value::object(vec![
                        ("count", Value::Number(self.queue_count as f64)),
                        ("paused", Value::Boolean(self.queue_paused)),
                        ("readiness", Value::string(self.queue_readiness)),
                        ("lastOutcome", queue_outcome.cloned().unwrap_or(Value::Null)),
                    ]),
                ),
                ("steering", Value::Number(self.steering as f64)),
                ("children", Value::Array(children)),
            ]);
            return Ok(format!(
                "{}\n",
                redaction::record(&value, self.config)?.json()
            ));
        }
        let step = step.map_or_else(String::new, |n| format!("Step {n}: "));
        let worktree_label = if live && source == "last" {
            "Last known worktree"
        } else {
            "Worktree"
        };
        let active_label = if !active {
            "none"
        } else if live && seat == "-" {
            "shell orchestrator"
        } else {
            &seat
        };
        let mut out = format!(
            "Agents (native sequential seats)\nTopology: planner -> coder -> reviewer\nActive: {active_label} | {state}\nPhase: {step}{phase} | Elapsed: {elapsed}\nLast measured seat: {last_seat}\nModel: {model}\n{worktree_label}: {worktree}\nQueue: {}/16 ({}) | Steering: {} pending\nChildren: {} observed\n",
            self.queue_count,
            self.queue_readiness,
            self.steering,
            children.len(),
        );
        let safe_outcome = queue_outcome
            .map(|outcome| redaction::record(outcome, self.config))
            .transpose()?;
        out.push_str(&format!(
            "{}\n",
            ShellSession::format_queue_outcome(safe_outcome.as_ref())
        ));
        if matches!(view.mode, AgentMode::Tree) {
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
        out.push_str("Use /status, or /agents list, /agents show N and /worktrees when idle. /stop requests cancellation of the current run only; it does not clear queued Asks or stop individual children. No separate agent runtime or OS PID list is started.\n");
        redaction::evidence(&Text::from(out.as_str()), self.config).to_utf8()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;
    use std::io::Write;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    struct Fixture {
        base: PathBuf,
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self, Error> {
            let base = paths::absolute(
                &Path::new("target").join(format!("child-agents-tests-{}", files::nonce()?)),
            )?;
            let root = base.join("repository");
            files::create_private_directories(&root)?;
            git(&root, &["init", "--quiet", "-b", "main"], None)?;
            let tree = git(
                &root,
                &["hash-object", "-w", "-t", "tree", "--stdin"],
                Some(b""),
            )?;
            let commit = format!(
                "tree {tree}\nauthor Fixture <fixture@example.invalid> 1700000000 +0000\ncommitter Fixture <fixture@example.invalid> 1700000000 +0000\n\nfixture\n"
            );
            let commit = git(
                &root,
                &["hash-object", "-w", "-t", "commit", "--stdin"],
                Some(commit.as_bytes()),
            )?;
            git(&root, &["update-ref", "HEAD", &commit], None)?;
            Ok(Self { base, root })
        }

        fn worktree(&self, branch: &str, directory: &str) -> Result<PathBuf, Error> {
            let parent = self.root.join(".worktrees");
            files::create_private_directories(&parent)?;
            let target = parent.join(directory);
            git(
                &self.root,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    branch,
                    target.to_str().ok_or_else(|| {
                        Error::new("TestError", "fixture worktree must be Unicode")
                    })?,
                    "HEAD",
                ],
                None,
            )?;
            Ok(target)
        }

        fn session(&self) -> Result<ShellSession, Error> {
            let home = self.base.join("home");
            files::create_private_directories(&home)?;
            let env =
                Value::object(vec![
                    ("API_KEY", Value::string("private-example")),
                    (
                        "ROSTER_MACHINE_HOME",
                        Value::string(home.to_str().ok_or_else(|| {
                            Error::new("TestError", "fixture home must be Unicode")
                        })?),
                    ),
                ]);
            ShellSession::new(&self.root, &self.root, &env, false)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn git(root: &Path, args: &[&str], input: Option<&[u8]>) -> Result<String, Error> {
        let executable = std::env::var_os("ROSTER_GIT")
            .or_else(|| std::env::var_os("ROSTER_TEST_GIT"))
            .unwrap_or_else(|| "git".into());
        let mut command = Command::new(executable);
        command
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| Error::new("TestError", error.to_string()))?;
        if let Some(input) = input {
            child
                .stdin
                .take()
                .ok_or_else(|| Error::new("TestError", "fixture Git stdin missing"))?
                .write_all(input)
                .map_err(|error| Error::new("TestError", error.to_string()))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|error| Error::new("TestError", error.to_string()))?;
        if !output.status.success() {
            return Err(Error::new(
                "TestError",
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        String::from_utf8(output.stdout)
            .map(|text| text.trim().to_owned())
            .map_err(|error| Error::new("TestError", error.to_string()))
    }

    fn write(root: &Path, name: &str, body: &str) -> Result<(), Error> {
        fs::write(root.join(name), body).map_err(|error| Error::new("TestError", error.to_string()))
    }

    fn output(action: ShellAction) -> Result<String, Error> {
        match action {
            ShellAction::Continue(text) => Ok(text),
            _ => Err(Error::new("TestError", "expected shell text")),
        }
    }

    fn parsed(text: &str) -> Result<Value, Error> {
        crate::json::parse(&Text::from(text.trim()))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_list_reports_only_ordinary_linked_registrations()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = Fixture::new()?;
        git(&fixture.root, &["branch", "-m", "agents/6"], None)?;
        fixture.worktree("agents/1-a1", "attempt")?;
        fixture.worktree("feature/3", "unrelated")?;
        files::create_private_directories(&fixture.root.join(".worktrees").join("issue-4"))?;
        let mut session = fixture.session()?;
        let empty = output(session.dispatch_line("/agents list").await?)?;
        assert!(empty.contains("No registered child issue worktrees"));
        let empty = output(session.dispatch_line("/processes list --json").await?)?;
        let empty = parsed(&empty)?;
        assert_eq!(empty.get("children"), Some(&Value::Array(Vec::new())));
        assert_eq!(empty.get("total"), Some(&Value::Number(0.0)));

        let locked = fixture.worktree("issue-2", "z-private-example")?;
        let missing = fixture.worktree("agents/10", "a-missing")?;
        fs::remove_dir_all(&missing)?;
        git(
            &fixture.root,
            &[
                "worktree",
                "lock",
                "--reason",
                "private lock reason",
                locked.to_str().ok_or("fixture path")?,
            ],
            None,
        )?;
        write(&locked, "ASSIGNMENT.md", "invalid assignment\n")?;
        let logs = locked.join(".roster").join("runs");
        files::create_private_directories(&logs)?;
        write(&logs, "roster-2-coder.log", "invalid private log\n")?;
        let report = output(session.dispatch_line("/agents list --json").await?)?;
        let text = output(session.dispatch_line("/processes list").await?)?;
        for rendered in [&text, &report] {
            assert!(rendered.contains("/agents show N") && rendered.contains("/agents tree"));
            assert!(rendered.contains("z-[redacted]") && rendered.contains("a-missing"));
            for hidden in [
                "private-example",
                "private lock reason",
                "invalid private log",
            ] {
                assert!(!rendered.contains(hidden));
            }
        }
        assert!(text.contains("#2 | issue-2 | Git lock: yes | Prunable: no"));
        assert!(text.contains("#10 | agents/10 | Git lock: no | Prunable: yes"));
        assert!(text.contains("not worker liveness"));
        let report = parsed(&report)?;
        assert_eq!(
            report.get("authority"),
            Some(&Value::string("git-registration-only"))
        );
        assert_eq!(report.get("total"), Some(&Value::Number(2.0)));
        assert_eq!(report.get("truncated"), Some(&Value::Boolean(false)));
        let rows = report
            .get("children")
            .and_then(domain::items)
            .ok_or("missing children")?;
        let [first, second] = rows else {
            return Err("expected two child registrations".into());
        };
        assert_eq!(first.get("issue"), Some(&Value::Number(2.0)));
        assert_eq!(first.get("branch"), Some(&Value::string("issue-2")));
        assert_eq!(first.get("gitLocked"), Some(&Value::Boolean(true)));
        assert_eq!(second.get("issue"), Some(&Value::Number(10.0)));
        assert_eq!(second.get("prunable"), Some(&Value::Boolean(true)));
        for key in ["pid", "dirty", "state", "logs"] {
            assert!(first.get(key).is_none());
        }
        assert!(!missing.exists());
        fixture.worktree("agents/2", "duplicate")?;
        let error = session
            .dispatch_line("/agents list")
            .await
            .err()
            .ok_or("duplicate accepted")?;
        assert!(error.message.contains("ambiguous"));
        Ok(())
    }

    #[test]
    fn child_list_bounds_sorted_results_and_omits_unsafe_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let inventory = (1..=CHILD_LIST_LIMIT + 2)
            .rev()
            .map(|number| start::Worktree {
                path: match number {
                    1 => PathBuf::from("prefix\x1b[2Jinjected"),
                    2 => PathBuf::from("prefix\ninjected"),
                    3 => PathBuf::from("prefix\u{009b}injected"),
                    4 => PathBuf::from("prefix\u{202e}injected"),
                    5 => PathBuf::from("injected".repeat(129)),
                    _ => PathBuf::from("ordinary"),
                },
                head: String::new(),
                branch: Some(format!("agents/{number}")),
                locked: false,
                prunable: false,
            })
            .collect::<Vec<_>>();
        let config = redaction::Config::default();
        let text = render_child_list(&inventory, false, &config)?;
        let json = render_child_list(&inventory, true, &config)?;
        for rendered in [&text, &json] {
            assert!(!rendered.contains("injected"));
            assert_eq!(rendered.matches("[omitted]").count(), 5);
        }
        let report = parsed(&json)?;
        assert_eq!(report.get("truncated"), Some(&Value::Boolean(true)));
        let rows = report
            .get("children")
            .and_then(domain::items)
            .ok_or("missing children")?;
        assert_eq!(rows.len(), CHILD_LIST_LIMIT);
        assert_eq!(
            rows.first().and_then(|row| row.get("issue")),
            Some(&Value::Number(1.0))
        );
        Ok(())
    }

    #[test]
    fn child_list_refuses_busy_and_malformed_requests_without_steering()
    -> Result<(), Box<dyn std::error::Error>> {
        let inbox = crate::seats::coder::new_steering_inbox();
        let queue = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for line in ["/agents list", "/processes list --json"] {
            let response = crate::shell::route_live_run_line(line, &inbox, &queue)
                .ok_or("missing busy response")?;
            assert!(response.contains("when idle") && response.contains("/agents tree"));
        }
        assert!(inbox.lock().map_err(|_| "inbox")?.is_empty());
        assert!(queue.lock().map_err(|_| "queue")?.is_empty());
        for args in ["list 2", "list tree", "list show 2", "list --json --json"] {
            assert!(AgentView::parse(args, false).is_err());
        }
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_show_reports_registered_evidence_without_mutation()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = Fixture::new()?;
        let worktree = fixture.worktree("agents/42", "issue-42")?;
        let mut session = fixture.session()?;
        session.last_worktree = Some(fixture.root.clone());
        session.last_issue = Some(99);
        let empty = output(session.dispatch_line("/agents show 42 --json").await?)?;
        let empty = parsed(&empty)?;
        assert_eq!(empty.get("issue"), Some(&Value::Number(42.0)));
        assert_eq!(empty.get("branch"), Some(&Value::string("agents/42")));
        assert_eq!(
            empty.get("registration"),
            Some(&Value::string("registered"))
        );
        assert_eq!(empty.get("dirty"), Some(&Value::Boolean(false)));
        assert_eq!(empty.get("state"), Some(&Value::Null));
        assert_eq!(empty.get("artifacts"), Some(&Value::Array(Vec::new())));
        assert_eq!(empty.get("logs"), Some(&Value::Array(Vec::new())));
        write(
            &worktree,
            "ASSIGNMENT.md",
            "# Local assignment\n\nTask: issue-42\nSession: roster-42-coder\nReference: issue:42\nPublication: unknown\n\n## Ask\n\nprivate-example\n",
        )?;
        write(&worktree, "TASK.md", "# Task\n\nprivate-example\n")?;
        write(
            &worktree,
            "RESULT.md",
            "# Result\n\nChecks: PASS\nprivate-example\n",
        )?;
        write(
            &worktree,
            "REVIEW.md",
            "# Review\n\nVerdict: pass\nprivate-example\n",
        )?;
        let artifact_state = output(session.dispatch_line("/agents show 42 --json").await?)?;
        let artifact_state = parsed(&artifact_state)?;
        assert_eq!(artifact_state.get("state"), Some(&Value::string("passed")));
        let logs = worktree.join(".roster").join("runs");
        files::create_private_directories(&logs)?;
        let log = concat!(
            "{\"schema_version\":1,\"sequence\":0,\"event\":\"invocation\",\"seat\":\"host\",\"status\":\"session-only\"}\n",
            "{\"schema_version\":1,\"sequence\":1,\"event\":\"seat-start\",\"seat\":\"coder\",\"status\":\"running\"}\n",
            "{\"schema_version\":1,\"sequence\":2,\"event\":\"observation\",\"seat\":\"coder\",\"status\":\"observed\",\"details\":{\"secret\":\"private-example\"}}\n",
            "{\"schema_version\":1,\"sequence\":3,\"event\":\"seat-end\",\"seat\":\"coder\",\"status\":\"pass\"}\n",
            "{\"schema_version\":1,\"sequence\":4,\"event\":\"invocation-end\",\"seat\":\"host\",\"status\":\"verified\"}\n",
            "{\"details\":\"private-example"
        );
        write(&logs, "roster-42-coder.log", log)?;
        write(&logs, "roster-99-coder.log", "unrelated-private-data\n")?;
        session.display = Value::object(vec![
            ("issue", Value::Number(99.0)),
            (
                "waves",
                Value::Array(vec![Value::object(vec![
                    ("issue", Value::Number(42.0)),
                    ("wave", Value::Number(2.0)),
                    ("seat", Value::string("reviewer")),
                    ("state", Value::string("waiting")),
                    ("model", Value::string("child-model")),
                ])]),
            ),
        ]);
        let snapshot = output(session.dispatch_line("/agents show 42 --json").await?)?;
        assert!(!snapshot.contains("private-example"));
        assert!(!snapshot.contains("unrelated-private-data"));
        assert!(!snapshot.contains("details"));
        let snapshot = parsed(&snapshot)?;
        assert_eq!(snapshot.get("dirty"), Some(&Value::Boolean(true)));
        assert_eq!(snapshot.get("seat"), Some(&Value::string("coder")));
        assert_eq!(snapshot.get("state"), Some(&Value::string("verified")));
        assert_eq!(
            snapshot.get("event"),
            Some(&Value::string("invocation-end"))
        );
        assert_eq!(snapshot.get("review"), Some(&Value::string("pass")));
        assert_eq!(snapshot.get("checks"), Some(&Value::string("pass")));
        assert_eq!(snapshot.get("wave"), Some(&Value::Number(2.0)));
        assert_eq!(
            snapshot.get("authority"),
            Some(&Value::string("local-observation-only"))
        );
        assert_eq!(
            snapshot.get("artifacts"),
            Some(&Value::Array(
                ["ASSIGNMENT.md", "TASK.md", "RESULT.md", "REVIEW.md"]
                    .iter()
                    .map(|name| Value::string(name))
                    .collect(),
            ))
        );
        let rows = snapshot
            .get("logs")
            .and_then(domain::items)
            .ok_or_else(|| Error::new("TestError", "missing log rows"))?;
        assert_eq!(rows.len(), 1);
        let row = rows
            .first()
            .ok_or_else(|| Error::new("TestError", "missing log row"))?;
        assert_eq!(row.get("name"), Some(&Value::string("roster-42-coder.log")));
        assert_eq!(row.get("format"), Some(&Value::string("native")));
        assert_eq!(row.get("lastCompleteSequence"), Some(&Value::Number(4.0)));
        assert_eq!(row.get("partialLineIgnored"), Some(&Value::Boolean(true)));
        assert_eq!(
            snapshot
                .get("observed")
                .and_then(|value| value.get("model")),
            Some(&Value::string("child-model"))
        );
        let text = output(session.dispatch_line("/processes show 42").await?)?;
        assert!(text.contains("Child agent #42"));
        assert!(text.contains("Branch: agents/42"));
        assert!(text.contains("Artifacts: ASSIGNMENT.md, TASK.md, RESULT.md, REVIEW.md"));
        assert!(text.contains("Log: roster-42-coder.log | native | seat:coder"));
        assert!(text.contains("not worker liveness"));
        assert!(!text.contains("private-example"));
        assert_eq!(session.last_issue, Some(99));
        assert_eq!(
            session.last_worktree.as_deref(),
            Some(fixture.root.as_path())
        );
        assert_eq!(fs::read_to_string(logs.join("roster-42-coder.log"))?, log);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_show_refuses_unregistered_foreign_and_linked_evidence()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = Fixture::new()?;
        let worktree = fixture.worktree("issue-42", "issue-42")?;
        let mut session = fixture.session()?;
        git(
            &fixture.root,
            &[
                "worktree",
                "lock",
                worktree
                    .to_str()
                    .ok_or_else(|| Error::new("TestError", "fixture worktree must be Unicode"))?,
            ],
            None,
        )?;
        let unregistered = fixture.root.join(".worktrees").join("issue-99");
        files::create_private_directories(&unregistered)?;
        write(
            &unregistered,
            "ASSIGNMENT.md",
            "# Local assignment\n\nTask: issue-99\nReference: issue:99\n",
        )?;
        let missing = session
            .dispatch_line("/agents show 99")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "missing registration accepted"))?;
        assert!(missing.message.contains("no registered issue worktree"));
        let clean = output(session.dispatch_line("/agents show 42").await?)?;
        assert!(clean.contains("Branch: issue-42"));
        assert!(clean.contains("Artifacts: -"));
        assert!(clean.contains("Git lock: yes"));
        write(
            &worktree,
            "ASSIGNMENT.md",
            "# Assignment\n\n- Issue URL: https://github.com/example/project/issues/77\n- Issue number: 42\n- Title: Foreign\n\n## Ask\n\nForeign\n",
        )?;
        let foreign = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "foreign assignment accepted"))?;
        assert!(foreign.message.contains("foreign"));
        write(
            &worktree,
            "ASSIGNMENT.md",
            "# Assignment\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n- Title: private-example\n\n- Wave: 3\n\n## Ask\n\nSafe\n",
        )?;
        let safe = output(session.dispatch_line("/agents show 42 --json").await?)?;
        assert!(!safe.contains("private-example"));
        let safe = parsed(&safe)?;
        assert_eq!(safe.get("title"), Some(&Value::string("[redacted]")));
        assert_eq!(safe.get("wave"), Some(&Value::Number(3.0)));
        let external = fixture.base.join("external");
        write(&fixture.base, "external", "outside-private-data\n")?;
        fs::hard_link(&external, worktree.join("TASK.md"))?;
        let linked = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "hard-linked artifact accepted"))?;
        assert!(linked.message.contains("single-link"));
        fs::remove_file(worktree.join("TASK.md"))?;
        let foreign_repo = Fixture::new()?;
        let foreign_tree = foreign_repo.worktree("agents/42", "foreign-42")?;
        let foreign_marker = fs::read_to_string(foreign_tree.join(".git"))?;
        fs::write(worktree.join(".git"), foreign_marker)?;
        let foreign = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "foreign Git worktree accepted"))?;
        assert!(foreign.message.contains("foreign"));
        let foreign_git = foreign_repo
            .root
            .join(".git")
            .to_str()
            .ok_or_else(|| Error::new("TestError", "foreign Git path must be Unicode"))?
            .to_owned();
        fs::write(worktree.join(".git"), format!("gitdir: {foreign_git}\n"))?;
        let foreign = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "foreign repository accepted"))?;
        assert!(foreign.message.contains("foreign repository"));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_show_refuses_missing_registered_tree_and_unsafe_logs()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = Fixture::new()?;
        let worktree = fixture.worktree("agents/42", "issue-42")?;
        let mut session = fixture.session()?;
        let logs = worktree.join(".roster").join("runs");
        files::create_private_directories(&logs)?;
        write(
            &logs,
            "roster-42-coder.log",
            "{\"schema_version\":1,\"sequence\":0,\"event\":\"invocation\",\"seat\":\"host\",\"status\":\"session-only\"}\n{\"schema_version\":1,\"sequence\":2,\"event\":\"seat-start\",\"seat\":\"coder\",\"status\":\"running\"}\n",
        )?;
        let invalid = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "invalid log accepted"))?;
        assert!(invalid.message.contains("invalid complete metadata"));
        fs::remove_file(logs.join("roster-42-coder.log"))?;
        let external = fixture.base.join("external-log");
        write(&fixture.base, "external-log", "outside-private-data\n")?;
        fs::hard_link(&external, logs.join("roster-42-coder.log"))?;
        let linked = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "hard-linked log accepted"))?;
        assert!(linked.message.contains("single-link"));
        fs::remove_file(logs.join("roster-42-coder.log"))?;
        fs::remove_dir_all(&worktree)?;
        let missing = session
            .dispatch_line("/agents show 42")
            .await
            .err()
            .ok_or_else(|| Error::new("TestError", "missing registered worktree accepted"))?;
        assert!(missing.message.contains("missing") || missing.message.contains("prunable"));
        Ok(())
    }

    #[test]
    fn child_show_parses_legacy_metadata_and_refuses_invalid_arguments() -> Result<(), Error> {
        let log = project_log(
            "roster-42-coder.log",
            b"2026-10-19T12:00:00.000Z start seat coder session=private-example\n2026-10-19T12:00:01.000Z seat coder error class=TypeError\nprivate-example",
        )?;
        assert_eq!(log.format, "text");
        assert_eq!(log.seat.as_deref(), Some("coder"));
        assert_eq!(log.event.as_deref(), Some("error"));
        assert_eq!(log.state.as_deref(), Some("failed"));
        assert!(log.partial);
        assert!(project_log("roster-42-coder.log", b"private-example").is_ok());
        assert!(project_log("roster-42-coder.log", b"private-example\n").is_err());
        let (title, wave) = assignment(
            "# Assignment\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n- Title: Safe\n\n- Wave: 2\n\n## Ask\n\nSafe\n",
            42,
        )?;
        assert_eq!(title.as_deref(), Some("Safe"));
        assert_eq!(wave, Some(2));
        assert!(
            assignment(
                "# Local assignment\n\nTask: local-42\nReference: local:42\n",
                42
            )
            .is_err()
        );
        assert!(assignment("# Assignment\n\n- Issue URL: https://github.com/example/project/issues/99\n- Issue number: 42\n", 42).is_err());
        assert!(assignment("# Assignment\n\n## Ask\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n", 42).is_err());
        assert!(assignment("# Assignment\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n- Issue number: 99\n", 42).is_err());
        assert!(assignment("# Assignment\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n- Wave: 9\n", 42).is_err());
        for raw in [
            "show",
            "show 0",
            "show 042",
            "show #42",
            "show 9007199254740992",
            "show 42 tree",
            "tree show 42",
            "show 42 --json --json",
        ] {
            let mut session = ShellSession::new(
                Path::new("."),
                Path::new("."),
                &Value::object(Vec::new()),
                false,
            )?;
            assert!(session.command_agents(raw).is_err());
        }
        Ok(())
    }
}
