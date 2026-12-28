use crate::json::Value;
use crate::shell::ask::{AskMode, WorkspacePlan};
use crate::shell::banner::current_branch;
use crate::shell::configuration::endpoint_host;
use crate::shell::permissions::PendingPermission;
use crate::shell::permissions::rules::RuleStore;
use crate::shell::permissions::store::PermissionStore;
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

pub struct ShellSession {
    pub cwd: PathBuf,
    pub installation: PathBuf,
    pub environment: Value,
    pub config: Value,
    pub display: Value,
    pub statusbar: bool,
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
        let permission_store =
            PermissionStore::open(&permission_root, &crate::state::files::nonce()?)?;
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
        })
    }

    pub(super) fn current_root(&self) -> PathBuf {
        paths::resolve_project_root(&self.cwd).unwrap_or_else(|_| self.cwd.clone())
    }

    pub(super) fn active_workspace_name(&self) -> Option<String> {
        self.workspace_context
            .as_ref()?
            .repository
            .file_name()?
            .to_str()
            .map(str::to_owned)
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
        domain::put(&mut self.display, "review", Value::Null)?;
        domain::put(&mut self.display, "state", Value::string(phase))?;
        domain::put(&mut self.display, "startedAt", Value::Number(now_ms as f64))
    }

    pub(super) fn save_session_secret(&mut self, name: &str, value: &str) -> Result<(), Error> {
        let vault = crate::vault::FileVault::from_environment(&self.environment)?;
        vault.set(name, value)?;
        domain::put(&mut self.environment, name, Value::string(value))?;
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

    pub(super) fn llm_credentials(&self) -> crate::llm::openai::Credentials {
        let mut vault_obj = Vec::new();
        if let Ok(vault) = crate::vault::FileVault::from_environment(&self.environment) {
            for key_name in ["APERTURE_API_KEY", "ROSTER_API_KEY", "OPENAI_API_KEY"] {
                if let Ok(Some(val)) = vault.get(key_name) {
                    if !val.is_empty() {
                        vault_obj.push((Text::from(key_name), Value::string(val.as_str())));
                    }
                }
            }
            if let Some(custom_key) = self.api_key_env() {
                if !vault_obj
                    .iter()
                    .any(|(k, _)| k.0 == Text::from(custom_key.as_str()).0)
                {
                    if let Ok(Some(val)) = vault.get(&custom_key) {
                        if !val.is_empty() {
                            vault_obj.push((
                                Text::from(custom_key.as_str()),
                                Value::string(val.as_str()),
                            ));
                        }
                    }
                }
            }
        }
        crate::llm::openai::Credentials {
            environment: Some(self.environment.clone()),
            vault_entries: Some(Value::Object(vault_obj)),
        }
    }

    pub(super) fn has_configured_endpoint(&self) -> bool {
        let Some(llm) = self.config.get("llm") else {
            return false;
        };
        llm.get("base_url").is_some_and(domain::truthy)
            && llm.get("model").is_some_and(domain::truthy)
    }
}
