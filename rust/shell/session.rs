use crate::json::Value;
use crate::shell::ask::{AskMode, WorkspacePlan};
use crate::shell::banner::current_branch;
use crate::shell::commands::NotifyMode;
use crate::shell::configuration::endpoint_host;
use crate::shell::diagnosis::FailureRecord;
use crate::shell::permissions::PendingPermission;
use crate::shell::permissions::rules::RuleStore;
use crate::shell::permissions::store::PermissionStore;
use crate::shell::sessions::{SessionList, SessionRecord, SessionStore, child_values, children};
use crate::shell::terminal::LiveRunInputGuard;
use crate::shell::{ShellHistory, clean_display};
use crate::state::redaction;
use crate::text::Text;
use crate::{Error, config, domain, paths};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellAction {
    Continue(String),
    ClearScreen,
    Redraw,
    PromptSecret(String),
    RecallQueue { position: usize, text: String },
    EditPlan(String),
    Exit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationTurn {
    pub user: String,
    pub tool_summary: String,
    pub assistant: String,
    pub target_repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkspaceContext {
    pub(super) repository: PathBuf,
    pub(super) requested_worktree: Option<PathBuf>,
    pub(super) worktree: Option<PathBuf>,
    pub(super) branch: Option<String>,
}

impl WorkspaceContext {
    pub(super) fn ready(&self) -> bool {
        self.worktree
            .as_deref()
            .unwrap_or(&self.repository)
            .join(".git")
            .exists()
    }

    pub(super) fn target(&self) -> &Path {
        self.worktree
            .as_deref()
            .filter(|path| path.join(".git").exists())
            .unwrap_or(&self.repository)
    }

    pub(super) fn requested_alias(&self, path: &Path) -> Option<PathBuf> {
        let requested = self.requested_worktree.as_deref()?;
        let selected = self.worktree.as_deref()?;
        if same_workspace_path(selected, requested) {
            return None;
        }
        let relative = relative_workspace_path(path, requested)?;
        Some(if relative.as_os_str().is_empty() {
            selected.to_path_buf()
        } else {
            selected.join(relative)
        })
    }
}

fn relative_workspace_path(path: &Path, base: &Path) -> Option<PathBuf> {
    let path = paths::absolute(path).ok()?;
    let base = paths::absolute(base).ok()?;
    let mut actual = path.components();
    for expected in base.components() {
        let found = actual.next()?;
        if cfg!(windows) {
            if !found
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&expected.as_os_str().to_string_lossy())
            {
                return None;
            }
        } else if found != expected {
            return None;
        }
    }
    let mut relative = PathBuf::new();
    for component in actual {
        relative.push(component.as_os_str());
    }
    Some(relative)
}

pub(super) fn same_workspace_path(left: &Path, right: &Path) -> bool {
    let Ok(left) = paths::absolute(left) else {
        return false;
    };
    let Ok(right) = paths::absolute(right) else {
        return false;
    };
    let left = left.to_string_lossy().replace('\\', "/");
    let right = right.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        left.eq_ignore_ascii_case(&right)
    } else {
        left == right
    }
}

pub(super) fn safe_session_text(value: &str) -> String {
    crate::shell::strip_vt_only(value)
        .chars()
        .filter(|ch| !ch.is_control() || matches!(*ch, '\n' | '\r' | '\t'))
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Verbosity {
    Quiet,
    Normal,
    Verbose,
}

impl Verbosity {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Normal => "normal",
            Self::Verbose => "verbose",
        }
    }

    pub(super) fn shows(self, kind: &str) -> bool {
        match kind {
            "verdict" => true,
            "phase" | "wait" | "usage" => self != Self::Quiet,
            _ => self == Self::Verbose,
        }
    }
}

pub(super) struct AgentSnapshot<'a> {
    pub(super) display: &'a Value,
    pub(super) last_seat: Option<&'a Value>,
    pub(super) last_worktree: Option<&'a Path>,
    pub(super) queue_count: usize,
    pub(super) queue_paused: bool,
    pub(super) queue_readiness: &'a str,
    pub(super) steering: usize,
    pub(super) config: &'a redaction::Config,
}

pub struct ShellSession {
    pub cwd: PathBuf,
    pub installation: PathBuf,
    pub environment: Value,
    pub config: Value,
    pub display: Value,
    pub statusbar: bool,
    pub(super) notify: NotifyMode,
    pub(super) last_line_work: bool,
    pub debug: crate::diagnostics::DebugLog,
    pub history: ShellHistory,
    pub ask_queue: Vec<String>,
    pub queued_input: Vec<String>,
    pub fleet_profile_id: Option<String>,
    pub route_next: bool,
    pub pending_secret: Option<String>,
    pub pending_retry_command: Option<String>,
    pub(super) pending_permission: Option<PendingPermission>,
    pub(super) permission_store: PermissionStore,
    pub(super) permission_rules: RuleStore,
    pub(super) suppress_empty_until: Option<std::time::Instant>,
    pub(super) verbosity: Verbosity,
    pub permission_mode: String,
    pub(super) passkey_verified: bool,
    pub pending_clarification: Option<String>,
    pub(super) clarification_mode: AskMode,
    pub last_measured_seat: Option<Value>,
    pub last_worktree: Option<PathBuf>,
    pub last_issue: Option<u64>,
    pub last_task: Option<String>,
    pub last_finish_reason: Option<String>,
    pub issue_cache: std::collections::BTreeMap<u64, Value>,
    pub live_output: bool,
    pub color: bool,
    pub tray_visible: bool,
    pub bar_lines: usize,
    pub last_ask_file: Option<PathBuf>,
    pub last_ask_text: Option<String>,
    pub pending_confirm: bool,
    pub(super) workspace_plan: Option<WorkspacePlan>,
    pub(super) workspace_context: Option<WorkspaceContext>,
    pub(super) pending_permission_ask: Option<String>,
    pub conversation_turns: Vec<ConversationTurn>,
    pub(super) conversation_revision: u64,
    pub(super) session_id: String,
    pub(super) session_created_at: u64,
    pub(super) session_persistence: bool,
    pub(super) session_store: SessionStore,
    listed_session_ids: Vec<String>,
    pub loaded_context_hint_dirs: std::collections::BTreeSet<PathBuf>,
    pub auto_route_mode: String,
    pub last_route_summary: Option<String>,
    pub attachments: Vec<crate::attachments::SessionAttachment>,
    pub paste_counter: usize,
    pub steering_inbox: crate::seats::coder::SteeringInbox,
    pub(super) cancellation: crate::cancel::CancellationSource,
    pub(super) live_reader: Option<LiveRunInputGuard>,
    pub(super) blocked_tool: Option<Error>,
    pub queue_paused: bool,
    pub(super) last_failure: Option<FailureRecord>,
    pub(super) submitted_line: String,
    pub(super) failure_hint_pending: bool,
}

impl ShellSession {
    pub fn new(
        cwd: &Path,
        installation: &Path,
        environment: &Value,
        debug_enabled: bool,
    ) -> Result<Self, Error> {
        let loaded = config::load(installation, cwd, environment)?;
        let cfg = loaded.config.as_value();
        let branch = current_branch(cwd)?;
        let llm = cfg.get("llm");
        let model = llm
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let host = llm
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .and_then(|url| endpoint_host(&url))
            .unwrap_or_default();
        let effort = llm
            .and_then(|l| l.get("effort"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "h".to_owned());
        let context_max = llm
            .and_then(|l| l.get("context_max"))
            .and_then(|v| domain::safe_integer(Some(v)))
            .map_or(Value::Null, |n| Value::Number(n as f64));
        let seat_id = cfg
            .get("seat")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "coder".to_owned());
        let display = Value::object(vec![
            ("issue", Value::Null),
            ("branch", Value::string(&branch)),
            ("seat", Value::string(&seat_id)),
            ("state", Value::string("idle")),
            ("busy", Value::Boolean(false)),
            ("model", Value::string(&model)),
            ("host", Value::string(&host)),
            ("effort", Value::string(&effort)),
            ("contextUsed", Value::Null),
            ("contextMax", context_max),
            ("startedAt", Value::Null),
            ("lastFinishReason", Value::Null),
            ("lastTestName", Value::Null),
            ("review", Value::Null),
        ]);
        let history_root = match loaded.source {
            config::Source::Private(_) => loaded.root,
            config::Source::Defaults => {
                config::machine_config_root(Some(environment))?.unwrap_or(loaded.root)
            }
        };
        let mut history = ShellHistory::new(&history_root, Some(environment));
        if let Err(error) = history.read_existing() {
            eprintln!("Could not load shell history: {}", error.message);
        }
        let permission_root = config::machine_config_root(Some(environment))?
            .unwrap_or_else(|| history_root.clone())
            .join(".roster");
        let session_id = crate::state::files::nonce()?;
        let session_created_at = u64::try_from(crate::clock::now_milliseconds()?)
            .map_err(|_| Error::type_error("System clock precedes the Unix epoch."))?;
        let permission_store = PermissionStore::open(&permission_root, &session_id)?;
        let session_store = SessionStore::new(&permission_root);
        let project_root = config::shared_config_root(cwd)?;
        let workspace_root = paths::resolve_project_root(cwd)?;
        let permission_rules = RuleStore::open(
            &permission_root,
            &project_root,
            &workspace_root,
            permission_store.session_id(),
        )?;
        let debug = crate::diagnostics::DebugLog::new(
            Some(environment),
            if debug_enabled { Some(true) } else { None },
            None,
        )?;
        Ok(Self {
            cwd: cwd.to_path_buf(),
            installation: installation.to_path_buf(),
            environment: environment.clone(),
            config: cfg.clone(),
            display,
            statusbar: true,
            notify: NotifyMode::from_environment(environment),
            last_line_work: false,
            debug,
            history,
            ask_queue: Vec::new(),
            queued_input: Vec::new(),
            fleet_profile_id: None,
            route_next: false,
            pending_secret: None,
            pending_retry_command: None,
            pending_permission: None,
            permission_store,
            permission_rules,
            suppress_empty_until: None,
            permission_mode: "prompt".to_owned(),
            passkey_verified: false,
            verbosity: Verbosity::Normal,
            pending_clarification: None,
            clarification_mode: AskMode::Explicit,
            last_measured_seat: None,
            last_worktree: None,
            last_issue: None,
            last_task: None,
            last_finish_reason: None,
            issue_cache: std::collections::BTreeMap::new(),
            live_output: false,
            color: std::env::var_os("NO_COLOR").is_none(),
            tray_visible: false,
            bar_lines: 0,
            last_ask_file: None,
            last_ask_text: None,
            pending_confirm: false,
            workspace_plan: None,
            workspace_context: None,
            pending_permission_ask: None,
            conversation_turns: Vec::new(),
            conversation_revision: 0,
            session_id,
            session_created_at,
            session_persistence: false,
            session_store,
            listed_session_ids: Vec::new(),
            loaded_context_hint_dirs: std::collections::BTreeSet::new(),
            auto_route_mode: "auto".to_owned(),
            last_route_summary: None,
            attachments: Vec::new(),
            paste_counter: 0,
            steering_inbox: crate::seats::coder::new_steering_inbox(),
            cancellation: crate::cancel::CancellationSource::default(),
            live_reader: None,
            blocked_tool: None,
            queue_paused: false,
            last_failure: None,
            submitted_line: String::new(),
            failure_hint_pending: false,
        })
    }

    pub(super) fn current_root(&self) -> PathBuf {
        paths::resolve_project_root(&self.cwd).unwrap_or_else(|_| self.cwd.clone())
    }

    pub(super) fn session_repository_root(&self) -> PathBuf {
        if let Some(context) = &self.workspace_context {
            return context.repository.clone();
        }
        if let Some(worktree) = &self.last_worktree
            && let Ok(paths) = paths::repository_paths(worktree)
        {
            return paths.repository;
        }
        self.current_root()
    }

    pub(super) fn active_workspace_name(&self) -> Option<String> {
        self.workspace_context
            .as_ref()?
            .repository
            .file_name()?
            .to_str()
            .map(str::to_owned)
    }

    pub(super) fn remember_explicit_workspace(&mut self, root: &Path) -> Result<(), Error> {
        if !root.join(".git").exists() {
            return Ok(());
        }
        if let Some(existing) = &self.workspace_context
            && (same_workspace_path(root, existing.target())
                || same_workspace_path(root, &existing.repository))
        {
            return Ok(());
        }
        let repository = paths::repository_paths(root)?.repository;
        let worktree = if same_workspace_path(root, &repository) {
            None
        } else {
            Some(root.to_path_buf())
        };
        let branch = match crate::shell::banner::current_branch(root) {
            Ok(branch) if !branch.is_empty() && branch != "-" && branch != "HEAD" => Some(branch),
            Ok(_) => {
                crate::shell::banner::run_banner_git(root, &["symbolic-ref", "--short", "HEAD"])
                    .ok()
                    .filter(|branch| !branch.is_empty())
            }
            Err(error) => {
                eprintln!(
                    "Session workspace branch unavailable: {}",
                    self.redact_text(&error.message)?
                );
                None
            }
        };
        self.workspace_context = Some(WorkspaceContext {
            repository,
            requested_worktree: None,
            worktree,
            branch,
        });
        self.persist_session_warning();
        Ok(())
    }

    fn session_meaningful(&self) -> bool {
        self.last_ask_text.is_some()
            || self.workspace_context.is_some()
            || self
                .conversation_turns
                .iter()
                .any(|turn| !turn.user.starts_with('!'))
    }

    fn session_record(&self) -> Result<Option<SessionRecord>, Error> {
        if !self.session_meaningful() {
            return Ok(None);
        }
        let title = self
            .last_ask_text
            .as_deref()
            .or_else(|| {
                self.conversation_turns
                    .iter()
                    .rev()
                    .find(|turn| !turn.user.starts_with('!'))
                    .map(|turn| turn.user.as_str())
            })
            .map(|text| self.redact_text(&safe_session_text(text)))
            .transpose()?
            .map(|text| crate::shell::diagnosis::single_line(&text, 120))
            .filter(|title| !title.is_empty())
            .or_else(|| self.active_workspace_name())
            .unwrap_or_else(|| "Workspace session".to_owned());
        let state = if self.pending_permission.is_some() {
            "waiting-permission".to_owned()
        } else if self.pending_secret.is_some() {
            "waiting-secret".to_owned()
        } else if self.pending_clarification.is_some() {
            "waiting-clarification".to_owned()
        } else if self.pending_confirm {
            "waiting-plan".to_owned()
        } else {
            clean_display(self.display.get("state"), "idle")
        };
        let updated_at = u64::try_from(crate::clock::now_milliseconds()?)
            .map_err(|_| Error::type_error("System clock precedes the Unix epoch."))?
            .max(self.session_created_at);
        let mut observed = children(&self.display);
        for child in &mut observed {
            child.seat = self.redact_text(&child.seat)?;
            child.state = self.redact_text(&child.state)?;
            child.model = self.redact_text(&child.model)?;
        }
        Ok(Some(SessionRecord {
            id: self.session_id.clone(),
            created_at: self.session_created_at,
            updated_at,
            cwd: self.cwd.clone(),
            title: self.redact_text(&title)?,
            state: self.redact_text(&state)?,
            workspace: self.workspace_context.clone(),
            last_ask: self
                .last_ask_text
                .as_deref()
                .map(|text| self.redact_text(&safe_session_text(text)))
                .transpose()?,
            last_result: self
                .conversation_turns
                .last()
                .map(|turn| self.redact_text(&turn.assistant))
                .transpose()?,
            turns: self.conversation_turns.clone(),
            children: observed,
            last_worktree: self.last_worktree.clone(),
            last_issue: self.last_issue,
            last_task: self
                .last_task
                .as_deref()
                .map(|text| self.redact_text(text))
                .transpose()?,
        }))
    }

    pub(super) fn persist_session(&self) -> Result<bool, Error> {
        if !self.session_persistence {
            return Ok(false);
        }
        let Some(record) = self.session_record()? else {
            return Ok(false);
        };
        self.session_store.save(&record)?;
        Ok(true)
    }

    pub(super) fn persist_session_warning(&self) {
        if let Err(error) = self.persist_session() {
            let message = self
                .redact_text(&error.message)
                .unwrap_or_else(|_| "session history could not be safely displayed".to_owned());
            eprintln!("Session history could not be saved: {message}");
        }
    }

    pub(super) fn note_session_ask(&mut self, text: &str) {
        self.last_ask_text = Some(text.to_owned());
        if let Some(reader) = &self.live_reader {
            let mut pending = reader
                .live_queue
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            pending.active_ask = (text.len() <= 16_384).then(|| text.to_owned());
        }
        self.persist_session_warning();
    }

    pub(super) fn saved_sessions(&self, limit: usize) -> Result<SessionList, Error> {
        self.session_store.list(limit)
    }

    pub(super) fn startup_sessions(&mut self) -> Result<String, Error> {
        self.display_sessions(self.saved_sessions(8)?)
    }

    pub(super) fn display_sessions(&mut self, list: SessionList) -> Result<String, Error> {
        let mut output = self.format_sessions(&list.records)?;
        for warning in list.warnings {
            output.push_str(&format!("Session history warning: {warning}\n"));
        }
        let output = self.redact_text(&output)?;
        self.listed_session_ids = list.records.into_iter().map(|record| record.id).collect();
        Ok(output)
    }

    pub(super) fn saved_session(&self, selector: &str) -> Result<SessionRecord, Error> {
        if selector.len() <= 2 && selector.bytes().all(|byte| byte.is_ascii_digit()) {
            let id = selector
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| self.listed_session_ids.get(index))
                .ok_or_else(|| {
                    Error::type_error(
                        "No such session number. Use /sessions to list available sessions.",
                    )
                })?;
            return self.session_store.resolve(id);
        }
        self.session_store.resolve(selector)
    }

    pub(super) fn resume_saved_session(
        &mut self,
        selector: &str,
    ) -> Result<(SessionRecord, bool), Error> {
        if self.pending_permission.is_some()
            || self.pending_secret.is_some()
            || self.pending_clarification.is_some()
            || self.pending_confirm
            || self.live_reader.is_some()
            || !self.ask_queue.is_empty()
            || !self.attachments.is_empty()
        {
            return Err(Error::type_error(
                "Resolve pending input, queued Asks and attachments before switching sessions.",
            ));
        }
        let steering = self
            .steering_inbox
            .lock()
            .map_err(|_| Error::type_error("Cannot inspect pending steering notes."))?
            .len();
        if steering > 0 {
            return Err(Error::type_error(
                "Clear or consume pending steering notes before switching sessions.",
            ));
        }
        self.persist_session()?;
        let mut record = self.saved_session(selector)?;
        if record.id == self.session_id {
            let cwd_ready = record.cwd.is_dir();
            return Ok((record, cwd_ready));
        }
        record.title = self.redact_text(&record.title)?;
        record.state = self.redact_text(&record.state)?;
        record.last_ask = record
            .last_ask
            .map(|text| self.redact_text(&text))
            .transpose()?;
        record.last_result = record
            .last_result
            .map(|text| self.redact_text(&text))
            .transpose()?;
        for turn in &mut record.turns {
            turn.user = self.redact_text(&turn.user)?;
            turn.tool_summary = self.redact_text(&turn.tool_summary)?;
            turn.assistant = self.redact_text(&turn.assistant)?;
            turn.target_repo = turn
                .target_repo
                .take()
                .map(|text| self.redact_text(&text))
                .transpose()?;
        }
        for child in &mut record.children {
            child.seat = self.redact_text(&child.seat)?;
            child.state = self.redact_text(&child.state)?;
            child.model = self.redact_text(&child.model)?;
        }
        crate::state::secure::check_components(&record.cwd)?;
        if let Some(workspace) = &record.workspace {
            crate::state::secure::check_components(&workspace.repository)?;
            if let Some(path) = &workspace.requested_worktree {
                crate::state::secure::check_components(path)?;
            }
            if let Some(path) = &workspace.worktree {
                crate::state::secure::check_components(path)?;
            }
        }
        if let Some(path) = &record.last_worktree {
            crate::state::secure::check_components(path)?;
        }
        let cwd_ready = record.cwd.is_dir();
        if cwd_ready {
            self.cwd = record.cwd.clone();
        }
        self.session_id = record.id.clone();
        self.passkey_verified = false;
        self.session_created_at = record.created_at;
        self.workspace_context = record.workspace.clone();
        self.last_ask_text = record.last_ask.clone();
        self.conversation_turns = record.turns.clone();
        self.conversation_revision = self.conversation_turns.len() as u64;
        self.last_worktree = record.last_worktree.clone();
        self.last_issue = record.last_issue;
        self.last_task = record.last_task.clone();
        self.last_ask_file = None;
        self.last_measured_seat = None;
        self.last_finish_reason = None;
        self.last_failure = None;
        self.failure_hint_pending = false;
        self.submitted_line.clear();
        crate::shell::commands::clear_todos(&mut self.display)?;
        self.issue_cache.clear();
        self.loaded_context_hint_dirs.clear();
        self.pending_permission_ask = None;
        domain::put(
            &mut self.display,
            "issue",
            record
                .last_issue
                .map_or(Value::Null, |number| Value::Number(number as f64)),
        )?;
        self.refresh_model_selection()?;
        for field in [
            "seat",
            "lastMeasuredSeat",
            "agentStep",
            "agentPhase",
            "lastTestName",
            "worktree",
            "review",
        ] {
            domain::put(&mut self.display, field, Value::Null)?;
        }
        domain::remove(&mut self.display, "lastQueueOutcome")?;
        domain::put(&mut self.display, "state", Value::string("idle"))?;
        domain::put(&mut self.display, "busy", Value::Boolean(false))?;
        domain::put(&mut self.display, "waves", child_values(&record.children))?;
        let branch = record
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.branch.as_deref())
            .unwrap_or("-");
        domain::put(&mut self.display, "branch", Value::string(branch))?;
        self.persist_session()?;
        Ok((record, cwd_ready))
    }

    pub(super) fn remember_turn(
        &mut self,
        user: &str,
        tool_summary: &str,
        assistant: &str,
        target_repo: Option<String>,
    ) -> Result<(), Error> {
        if user.trim().is_empty() {
            return Ok(());
        }
        let bounded = |value: &str, limit: usize| {
            let mut chars = value.chars();
            let text: String = chars.by_ref().take(limit).collect();
            if chars.next().is_some() {
                format!("{text} [truncated]")
            } else {
                text
            }
        };
        self.conversation_turns.push(ConversationTurn {
            user: self.redact_text(&bounded(&safe_session_text(user), 4000))?,
            tool_summary: self.redact_text(&bounded(&safe_session_text(tool_summary), 1000))?,
            assistant: self.redact_text(&bounded(&safe_session_text(assistant), 4000))?,
            target_repo: target_repo
                .map(|name| self.redact_text(&bounded(&safe_session_text(&name), 240)))
                .transpose()?,
        });
        if self.conversation_turns.len() > 8 {
            let drain = self.conversation_turns.len() - 8;
            self.conversation_turns.drain(0..drain);
        }
        self.conversation_revision = self.conversation_revision.saturating_add(1);
        self.persist_session_warning();
        Ok(())
    }

    pub(super) fn remember_permission_outcome(
        &mut self,
        outcome: &str,
        target: Option<String>,
    ) -> Result<(), Error> {
        if let Some(ask) = self.pending_permission_ask.take() {
            self.remember_turn(&ask, "workspace_permission", outcome, target)?;
        }
        Ok(())
    }

    pub(super) fn begin_phase(&mut self, phase: &str) -> Result<(), Error> {
        let now_ms = crate::clock::now_milliseconds()?;
        domain::put(&mut self.display, "agentPhase", Value::Null)?;
        domain::put(&mut self.display, "agentStep", Value::Null)?;
        domain::put(&mut self.display, "review", Value::Null)?;
        domain::put(&mut self.display, "state", Value::string(phase))?;
        domain::put(&mut self.display, "startedAt", Value::Number(now_ms as f64))?;
        if let Some(reader) = &self.live_reader {
            let mut display = reader
                .display
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *display = self.display.clone();
        }
        Ok(())
    }

    pub(super) fn save_session_secret(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let vault = crate::vault::FileVault::from_environment(&self.environment)?;
        vault.set(name, value)?;
        if matches!(
            name,
            "APERTURE_API_KEY" | "ROSTER_API_KEY" | "OPENAI_API_KEY"
        ) {
            domain::put(&mut self.environment, name, Value::string(value))?;
        }
        self.history.protect_credential(value)
    }

    pub(super) fn api_key_env(&self) -> Option<String> {
        self.config
            .get("llm")
            .and_then(|l| l.get("api_key_env"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
    }

    pub(super) fn host_str(&self) -> String {
        self.config
            .get("llm")
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .and_then(|url| endpoint_host(&url))
            .unwrap_or_else(|| "-".to_owned())
    }

    pub(super) fn sync_model_display(&mut self) {
        let llm = self.config.get("llm");
        let model = llm
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let effort = llm
            .and_then(|l| l.get("effort"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "h".to_owned());
        let ctx_max = llm
            .and_then(|l| l.get("context_max"))
            .and_then(|v| domain::safe_integer(Some(v)))
            .map_or(Value::Null, |n| Value::Number(n as f64));
        let host = self.host_str();
        let _ = domain::put(&mut self.display, "model", Value::string(&model));
        let _ = domain::put(&mut self.display, "host", Value::string(&host));
        let _ = domain::put(&mut self.display, "effort", Value::string(&effort));
        let _ = domain::put(&mut self.display, "contextMax", ctx_max);
        let _ = domain::put(&mut self.display, "contextUsed", Value::Null);
    }

    pub(super) fn redaction_config(&self) -> Result<redaction::Config, Error> {
        let mut cfg = redaction::Config {
            environment: self.environment.clone(),
            credential_values: self.history.protected_credentials().to_vec(),
            ..redaction::Config::default()
        };
        if let Some(key) = self.api_key_env() {
            cfg.api_key_env = Text::from(key.as_str());
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub(super) fn redact_text(&self, text: &str) -> Result<String, Error> {
        redaction::evidence(&Text::from(text), &self.redaction_config()?).to_utf8()
    }

    pub(super) fn can_drain_queue(&self) -> bool {
        !self.queue_paused
            && !self.pending_confirm
            && self.pending_permission.is_none()
            && self.pending_secret.is_none()
            && self.pending_clarification.is_none()
            && !matches!(
                clean_display(self.display.get("state"), "").as_str(),
                "failed" | "blocked" | "cancelled"
            )
    }

    pub(super) fn session_storage_root(&self) -> PathBuf {
        config::machine_config_root(Some(&self.environment))
            .ok()
            .flatten()
            .unwrap_or_else(|| self.current_root())
            .join(".roster")
    }

    pub(super) fn llm_credentials(
        &self,
        llm: Option<&Value>,
        chat: Option<&crate::llm::builtin::BuiltinChat<'_>>,
    ) -> Result<crate::llm::openai::Credentials, Error> {
        let binding = llm
            .and_then(|value| value.get("api_key_env"))
            .and_then(Value::as_string);
        let names = match chat {
            None if !llm.is_some_and(|value| value.get("base_url").is_some_and(domain::truthy)) => {
                Vec::new()
            }
            Some(chat)
                if !llm.is_some_and(|value| {
                    value.get("fleet_profile").is_some_and(domain::truthy)
                }) =>
            {
                chat.key_names()
            }
            _ => vec![
                binding
                    .cloned()
                    .unwrap_or_else(|| Text::from("ROSTER_API_KEY")),
            ],
        };
        let mut selected = Value::object(Vec::new());
        let mut stored = Value::object(Vec::new());
        for key in names {
            let name = key.to_utf8()?;
            let mut from_vault = false;
            let value = crate::secrets::resolve_secret(&key, &self.environment, &mut |name| {
                if binding != Some(&key)
                    && !matches!(
                        name,
                        "APERTURE_API_KEY" | "ROSTER_API_KEY" | "OPENAI_API_KEY"
                    )
                {
                    return Ok(None);
                }
                from_vault = true;
                crate::secrets::model_vault_entry(&self.environment, name)
            })?;
            if let Some(value) = value {
                let target = if from_vault {
                    &mut stored
                } else {
                    &mut selected
                };
                domain::put(target, &name, Value::String(value))?;
                break;
            }
        }
        Ok(crate::llm::openai::Credentials {
            environment: Some(selected),
            vault_entries: Some(stored),
        })
    }

    pub(super) fn has_configured_endpoint(&self) -> bool {
        let Some(llm) = self.config.get("llm") else {
            return false;
        };
        llm.get("base_url").is_some_and(domain::truthy)
            && llm.get("model").is_some_and(domain::truthy)
    }
}
