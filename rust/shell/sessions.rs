use crate::json::Value;
use crate::shell::session::{ConversationTurn, WorkspaceContext, safe_session_text};
use crate::state::{files, locks, secure};
use crate::text::Text;
use crate::{Error, clock, domain, paths};
use std::path::{Path, PathBuf};

const MAX_SESSIONS: usize = 256;
const MAX_SESSION_BYTES: u64 = 512 * 1024;
const MAX_TURNS: usize = 8;
const MAX_CHILDREN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionChild {
    pub(super) issue: u64,
    pub(super) wave: Option<u64>,
    pub(super) seat: String,
    pub(super) state: String,
    pub(super) model: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionRecord {
    pub(super) id: String,
    pub(super) created_at: u64,
    pub(super) updated_at: u64,
    pub(super) cwd: PathBuf,
    pub(super) title: String,
    pub(super) state: String,
    pub(super) workspace: Option<WorkspaceContext>,
    pub(super) last_ask: Option<String>,
    pub(super) last_result: Option<String>,
    pub(super) turns: Vec<ConversationTurn>,
    pub(super) children: Vec<SessionChild>,
    pub(super) last_worktree: Option<PathBuf>,
    pub(super) last_issue: Option<u64>,
    pub(super) last_task: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct SessionList {
    pub(super) records: Vec<SessionRecord>,
    pub(super) warnings: Vec<String>,
}

pub(super) struct SessionStore {
    root: PathBuf,
}

fn invalid(message: &str) -> Error {
    Error::type_error(format!("Invalid saved session: {message}"))
}

fn valid_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn text(value: &Value, name: &str, maximum: usize, multiline: bool) -> Result<String, Error> {
    let value = value
        .get(name)
        .and_then(Value::as_string)
        .ok_or_else(|| invalid(name))?
        .to_utf8()?;
    if value.len() > maximum
        || value
            .chars()
            .any(|ch| ch.is_control() && (!multiline || !matches!(ch, '\n' | '\r' | '\t')))
    {
        return Err(invalid(name));
    }
    Ok(value)
}

fn optional_text(
    value: &Value,
    name: &str,
    maximum: usize,
    multiline: bool,
) -> Result<Option<String>, Error> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(value, name, maximum, multiline).map(Some),
    }
}

fn number(value: &Value, name: &str) -> Result<u64, Error> {
    domain::safe_integer(value.get(name)).ok_or_else(|| invalid(name))
}

fn optional_number(value: &Value, name: &str) -> Result<Option<u64>, Error> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => number(value, name).map(Some),
    }
}

fn path(value: &Value, name: &str) -> Result<PathBuf, Error> {
    let value = text(value, name, 4096, false)?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        return Err(invalid(name));
    }
    Ok(path)
}

fn optional_path(value: &Value, name: &str) -> Result<Option<PathBuf>, Error> {
    match value.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => path(value, name).map(Some),
    }
}

fn path_value(path: &Path) -> Value {
    Value::string(&path.display().to_string())
}

fn optional_path_value(path: Option<&Path>) -> Value {
    path.map_or(Value::Null, path_value)
}

fn optional_text_value(value: Option<&str>) -> Value {
    value.map_or(Value::Null, Value::string)
}

fn optional_number_value(value: Option<u64>) -> Value {
    value.map_or(Value::Null, |number| Value::Number(number as f64))
}

impl SessionChild {
    fn value(&self) -> Value {
        Value::object(vec![
            ("issue", Value::Number(self.issue as f64)),
            ("wave", optional_number_value(self.wave)),
            ("seat", Value::string(&self.seat)),
            ("state", Value::string(&self.state)),
            ("model", Value::string(&self.model)),
        ])
    }

    fn parse(value: &Value) -> Result<Self, Error> {
        Ok(Self {
            issue: number(value, "issue")?,
            wave: optional_number(value, "wave")?,
            seat: text(value, "seat", 512, false)?,
            state: text(value, "state", 512, false)?,
            model: text(value, "model", 512, false)?,
        })
    }
}

impl SessionRecord {
    fn value(&self) -> Value {
        let workspace = self.workspace.as_ref().map_or(Value::Null, |workspace| {
            Value::object(vec![
                ("repository", path_value(&workspace.repository)),
                (
                    "requestedWorktree",
                    optional_path_value(workspace.requested_worktree.as_deref()),
                ),
                (
                    "worktree",
                    optional_path_value(workspace.worktree.as_deref()),
                ),
                ("branch", optional_text_value(workspace.branch.as_deref())),
            ])
        });
        let turns = self
            .turns
            .iter()
            .map(|turn| {
                Value::object(vec![
                    ("user", Value::string(&turn.user)),
                    ("toolSummary", Value::string(&turn.tool_summary)),
                    ("assistant", Value::string(&turn.assistant)),
                    (
                        "targetRepo",
                        optional_text_value(turn.target_repo.as_deref()),
                    ),
                ])
            })
            .collect();
        Value::object(vec![
            ("version", Value::Number(1.0)),
            ("id", Value::string(&self.id)),
            ("createdAt", Value::Number(self.created_at as f64)),
            ("updatedAt", Value::Number(self.updated_at as f64)),
            ("cwd", path_value(&self.cwd)),
            ("title", Value::string(&self.title)),
            ("state", Value::string(&self.state)),
            ("workspace", workspace),
            ("lastAsk", optional_text_value(self.last_ask.as_deref())),
            (
                "lastResult",
                optional_text_value(self.last_result.as_deref()),
            ),
            ("turns", Value::Array(turns)),
            (
                "children",
                Value::Array(self.children.iter().map(SessionChild::value).collect()),
            ),
            (
                "lastWorktree",
                optional_path_value(self.last_worktree.as_deref()),
            ),
            ("lastIssue", optional_number_value(self.last_issue)),
            ("lastTask", optional_text_value(self.last_task.as_deref())),
        ])
    }

    fn parse(value: &Value, expected_id: &str) -> Result<Self, Error> {
        if number(value, "version")? != 1 || text(value, "id", 16, false)? != expected_id {
            return Err(invalid("version or identity"));
        }
        let workspace = match value.get("workspace") {
            None | Some(Value::Null) => None,
            Some(workspace @ Value::Object(_)) => Some(WorkspaceContext {
                repository: path(workspace, "repository")?,
                requested_worktree: optional_path(workspace, "requestedWorktree")?,
                worktree: optional_path(workspace, "worktree")?,
                branch: optional_text(workspace, "branch", 1024, false)?,
            }),
            Some(_) => return Err(invalid("workspace")),
        };
        let turns = value
            .get("turns")
            .and_then(domain::items)
            .ok_or_else(|| invalid("turns"))?;
        if turns.len() > MAX_TURNS {
            return Err(invalid("turn count"));
        }
        let turns = turns
            .iter()
            .map(|turn| {
                Ok(ConversationTurn {
                    user: text(turn, "user", 16_384, true)?,
                    tool_summary: text(turn, "toolSummary", 4096, true)?,
                    assistant: text(turn, "assistant", 16_384, true)?,
                    target_repo: optional_text(turn, "targetRepo", 1024, false)?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let children = value
            .get("children")
            .and_then(domain::items)
            .ok_or_else(|| invalid("children"))?;
        if children.len() > MAX_CHILDREN {
            return Err(invalid("child count"));
        }
        let children = children
            .iter()
            .map(SessionChild::parse)
            .collect::<Result<Vec<_>, Error>>()?;
        let created_at = number(value, "createdAt")?;
        let updated_at = number(value, "updatedAt")?;
        if updated_at < created_at {
            return Err(invalid("timestamps"));
        }
        let title = text(value, "title", 512, false)?;
        if title.trim().is_empty() {
            return Err(invalid("title"));
        }
        Ok(Self {
            id: expected_id.to_owned(),
            created_at,
            updated_at,
            cwd: path(value, "cwd")?,
            title,
            state: text(value, "state", 128, false)?,
            workspace,
            last_ask: optional_text(value, "lastAsk", 16_384, true)?,
            last_result: optional_text(value, "lastResult", 16_384, true)?,
            turns,
            children,
            last_worktree: optional_path(value, "lastWorktree")?,
            last_issue: optional_number(value, "lastIssue")?,
            last_task: optional_text(value, "lastTask", 512, false)?,
        })
    }
}

impl SessionStore {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            root: root.join("sessions"),
        }
    }

    fn path(&self, id: &str) -> Result<PathBuf, Error> {
        if !valid_id(id) {
            return Err(Error::type_error(
                "Session IDs must be 16 hexadecimal characters.",
            ));
        }
        Ok(self.root.join(format!("{}.json", id.to_ascii_lowercase())))
    }

    pub(super) fn read(&self, id: &str) -> Result<SessionRecord, Error> {
        let id = id.to_ascii_lowercase();
        let id = id.as_str();
        let path = self.path(id)?;
        let Some(snapshot) = secure::read(&path, MAX_SESSION_BYTES)? else {
            return Err(Error::new(
                "SessionNotFound",
                format!("No saved session {id}."),
            ));
        };
        if paths::file_information(&path)?.links != 1 {
            return Err(secure::path_error(&path, "has multiple links"));
        }
        let source = String::from_utf8(snapshot.bytes).map_err(|_| invalid("UTF-8"))?;
        let value = crate::json::parse(&Text::from(source.as_str()))?;
        SessionRecord::parse(&value, id)
    }

    pub(super) fn save(&self, record: &SessionRecord) -> Result<(), Error> {
        if !valid_id(&record.id)
            || record.turns.len() > MAX_TURNS
            || record.children.len() > MAX_CHILDREN
        {
            return Err(invalid("identity or bounded history"));
        }
        let path = self.path(&record.id)?;
        secure::private_directory(&self.root, true)?;
        let mut gate = None;
        for _ in 0..20 {
            if let Some(found) = locks::Gate::try_acquire(&path)? {
                gate = Some(found);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let gate = gate.ok_or_else(|| {
            Error::type_error("Session history is busy; retry after the other write finishes.")
        })?;
        let result = (|| {
            if let Some(snapshot) = secure::read(&path, MAX_SESSION_BYTES)? {
                if paths::file_information(&path)?.links != 1
                    || snapshot.bytes.len() as u64 > MAX_SESSION_BYTES
                {
                    return Err(secure::path_error(&path, "is linked or too large"));
                }
                let source = String::from_utf8(snapshot.bytes).map_err(|_| invalid("UTF-8"))?;
                let value = crate::json::parse(&Text::from(source.as_str()))?;
                SessionRecord::parse(&value, &record.id)?;
            }
            let entries = secure::entries_bounded(&self.root, MAX_SESSIONS + 2)?;
            let count = entries
                .iter()
                .filter(|name| name.strip_suffix(".json").is_some_and(valid_id))
                .count();
            if count >= MAX_SESSIONS && !path.exists() {
                return Err(Error::type_error(
                    "Saved session history is full (256); archive old session snapshots before saving another.",
                ));
            }
            let value = record.value();
            SessionRecord::parse(&value, &record.id)?;
            let bytes = format!("{}\n", value.pretty());
            files::atomic_write_bytes(&path, bytes.as_bytes(), MAX_SESSION_BYTES)
                .and_then(|_| secure::sync_directory(&self.root))
        })();
        locks::finish(result, gate.finish())
    }

    pub(super) fn list(&self, limit: usize) -> Result<SessionList, Error> {
        if !secure::private_directory_if_present(&self.root)? {
            return Ok(SessionList::default());
        }
        let mut list = SessionList::default();
        for name in secure::entries_bounded(&self.root, MAX_SESSIONS + 2)? {
            let Some(id) = name.strip_suffix(".json").filter(|id| valid_id(id)) else {
                continue;
            };
            match self.read(id) {
                Ok(record) => list.records.push(record),
                Err(error) => list
                    .warnings
                    .push(format!("Session {id}: {}", error.message)),
            }
        }
        list.records.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        list.records.truncate(limit.min(MAX_SESSIONS));
        Ok(list)
    }

    pub(super) fn resolve(&self, selector: &str) -> Result<SessionRecord, Error> {
        if selector.eq_ignore_ascii_case("latest") {
            return self
                .list(1)?
                .records
                .into_iter()
                .next()
                .ok_or_else(|| Error::new("SessionNotFound", "No saved sessions."));
        }
        let selector = selector.to_ascii_lowercase();
        let selector = selector.as_str();
        if valid_id(selector) {
            return self.read(selector);
        }
        if selector.len() < 8
            || selector.len() > 16
            || !selector.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::type_error(
                "Use a number from /sessions, an ID with at least 8 hexadecimal characters, or latest.",
            ));
        }
        let mut matches = self
            .list(MAX_SESSIONS)?
            .records
            .into_iter()
            .filter(|record| record.id.starts_with(selector))
            .collect::<Vec<_>>();
        match matches.len() {
            0 => Err(Error::new(
                "SessionNotFound",
                "No saved session matches that ID.",
            )),
            1 => matches
                .pop()
                .ok_or_else(|| Error::new("SessionNotFound", "No saved session.")),
            _ => Err(Error::type_error(
                "Session ID prefix is ambiguous; use more characters.",
            )),
        }
    }
}

impl crate::shell::ShellSession {
    pub(super) fn format_sessions(&self, records: &[SessionRecord]) -> Result<String, Error> {
        if records.is_empty() {
            return Ok("No saved sessions. Start with an Ask or /help.\n".to_owned());
        }
        let mut output = String::from("Saved sessions (newest first):\n");
        for (index, record) in records.iter().enumerate() {
            let updated = i64::try_from(record.updated_at)
                .ok()
                .and_then(|value| clock::iso_timestamp(value).ok())
                .unwrap_or_else(|| "-".to_owned());
            let updated = updated.get(..16).unwrap_or(&updated).replace('T', " ");
            let workspace = record
                .workspace
                .as_ref()
                .map(WorkspaceContext::target)
                .unwrap_or(&record.cwd);
            let workspace = self.redact_text(&workspace.display().to_string())?;
            let workspace = Path::new(&workspace);
            let name = workspace
                .file_name()
                .unwrap_or(workspace.as_os_str())
                .to_string_lossy();
            let current = if record.id == self.session_id {
                "[current] "
            } else {
                ""
            };
            output.push_str(&format!(
                "  {}. {current}{}\n     {} | {updated} UTC | {} | turns: {} | children: {} | {}\n",
                index + 1,
                crate::shell::diagnosis::single_line(&self.redact_text(&record.title)?, 72),
                record.id.get(..8).unwrap_or(&record.id),
                record.state,
                record.turns.len(),
                record.children.len(),
                name
            ));
        }
        output.push_str("Resume: /session resume 1   Inspect: /session show 1   List: /sessions\nUse a listed number, ID (8+ hex), or latest. /agents tree shows observed children.\n");
        Ok(output)
    }
}

pub(super) fn children(display: &Value) -> Vec<SessionChild> {
    display
        .get("waves")
        .and_then(domain::items)
        .unwrap_or(&[])
        .iter()
        .take(MAX_CHILDREN)
        .filter_map(|row| {
            let issue = domain::safe_integer(row.get("issue"))?;
            let field = |name: &str| {
                row.get(name)
                    .and_then(Value::as_string)
                    .and_then(|value| value.to_utf8().ok())
                    .map(|value| safe_session_text(&value).chars().take(128).collect())
                    .unwrap_or_else(|| "-".to_owned())
            };
            Some(SessionChild {
                issue,
                wave: domain::safe_integer(row.get("wave")),
                seat: field("seat"),
                state: field("state"),
                model: field("model"),
            })
        })
        .collect()
}

pub(super) fn child_values(children: &[SessionChild]) -> Value {
    Value::Array(children.iter().map(SessionChild::value).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn saved_sessions_are_bounded_single_link_and_report_corruption()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-session-store-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        let store = SessionStore::new(&root);
        assert!(store.list(8)?.records.is_empty());
        let record = SessionRecord {
            id: files::nonce()?,
            created_at: 1,
            updated_at: 2,
            cwd: root.clone(),
            title: "Fixture session".to_owned(),
            state: "idle".to_owned(),
            workspace: None,
            last_ask: None,
            last_result: None,
            turns: Vec::new(),
            children: Vec::new(),
            last_worktree: None,
            last_issue: None,
            last_task: None,
        };
        store.save(&record)?;
        assert_eq!(store.read(&record.id)?, record);
        let path = store.path(&record.id)?;
        let link = root.join("linked-session");
        fs::hard_link(&path, &link)?;
        assert!(store.save(&record).is_err());
        fs::remove_file(link)?;
        fs::write(&path, "invalid")?;
        let list = store.list(8)?;
        assert!(list.records.is_empty());
        assert_eq!(list.warnings.len(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
