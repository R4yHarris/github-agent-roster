use crate::json::Value;
use crate::state::redaction;
use crate::text::Text;
use crate::{Error, MAX_SAFE_INTEGER, config, domain, settings};
use std::path::{Path, PathBuf};

pub(super) fn endpoint_host(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

pub fn private_config_path(installation: &Path, cwd: &Path) -> Result<PathBuf, Error> {
    let env_val = crate::ask::environment_value_from_process();
    Ok(
        config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?
            .join(".roster")
            .join("config.yml"),
    )
}

pub fn public_config(
    installation: &Path,
    cwd: &Path,
    env: Option<&Value>,
) -> Result<String, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let file = config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?
        .join(".roster")
        .join("config.yml");
    let (cfg, is_defaults) = match settings::read_config_file(&file) {
        Ok(source) => (config::parse(&source)?, false),
        Err(error) if error.code == Some("ENOENT") => (config::defaults()?, true),
        Err(error) => return Err(error),
    };
    let formatted = config::format(cfg.as_value())?;
    let api_key_env = cfg
        .as_value()
        .get("llm")
        .and_then(|l| l.get("api_key_env"))
        .and_then(Value::as_string)
        .cloned()
        .unwrap_or_else(|| Text::from("ROSTER_API_KEY"));
    let redaction_cfg = redaction::Config {
        environment: env_val,
        api_key_env,
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let redacted = redaction::evidence(&formatted, &redaction_cfg).to_utf8()?;
    let pem_re = regex_lite::Regex::new(r#"(?i)"(?:\\.|[^"\\])*\.pem(?:\\.|[^"\\])*""#)
        .map_err(|error| Error::new("Error", error.to_string()))?;
    let safe_text = pem_re.replace_all(&redacted, "\"[redacted PEM path]\"");
    let prefix = if is_defaults {
        "Private config has not been written; showing installed defaults.\n"
    } else {
        ""
    };
    Ok(format!("{prefix}{safe_text}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSettingValue {
    Text(String),
    Boolean(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSetting {
    pub field: &'static str,
    pub value: ConfigSettingValue,
}

#[derive(Clone, Copy)]
pub(super) enum ProposalSource {
    Operator,
    Model,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingKey {
    Model,
    Profile,
    Host,
    Hardware,
    Effort,
    ContextBudget,
    Limit(&'static str),
    FleetLimit(&'static str),
    EvidenceWorkspace,
    StartBase,
    StartSync,
    Statusbar,
    Notify,
    Debug,
    Verbosity,
    PermissionMode,
    OpenShell,
    OpenShellRuntimePath,
    OpenShellProverPath,
    OpenShellGatewayUrl,
    OpenShellSandboxImage,
    Queue,
    QueueCount,
    QueuePaused,
    Steering,
}

impl SettingKey {
    pub(super) fn parse(key: &str) -> Option<Self> {
        match key {
            "model" | "llm.model" => Some(Self::Model),
            "profile" | "llm.profile" => Some(Self::Profile),
            "host" | "llm.base_url" => Some(Self::Host),
            "hardware" | "llm.hardware" | "fleet.hardware" => Some(Self::Hardware),
            "fleet.concurrency" => Some(Self::FleetLimit("fleet.concurrency")),
            "fleet.context_max" => Some(Self::FleetLimit("fleet.context_max")),
            "fleet.request_timeout_ms" => Some(Self::FleetLimit("fleet.request_timeout_ms")),
            "effort" | "llm.effort" => Some(Self::Effort),
            "llm.context_max" => Some(Self::Limit("llm.context_max")),
            "llm.request_timeout_ms" => Some(Self::Limit("llm.request_timeout_ms")),
            "llm.max_requests" => Some(Self::Limit("llm.max_requests")),
            "planner.turn_budget" => Some(Self::Limit("planner.turn_budget")),
            "seat.turn_budget" | "loop.turns" => Some(Self::Limit("seat.turn_budget")),
            "seat.max_attempts" => Some(Self::Limit("seat.max_attempts")),
            "seat.scope_expansion" => Some(Self::Limit("seat.scope_expansion")),
            "seat.evidence_workspace" => Some(Self::EvidenceWorkspace),
            "start.base" => Some(Self::StartBase),
            "start.sync" => Some(Self::StartSync),
            "seat.task_timeout_ms" => Some(Self::Limit("seat.task_timeout_ms")),
            "context" | "context-budget" | "context_budget" | "context.budget"
            | "context_chars" | "contextBudget" | "seat.context_chars" => Some(Self::ContextBudget),
            "statusbar" => Some(Self::Statusbar),
            "notify" => Some(Self::Notify),
            "debug" => Some(Self::Debug),
            "verbosity" => Some(Self::Verbosity),
            "permissionMode" | "permission_mode" | "permissions.mode" => Some(Self::PermissionMode),
            "openshell" | "openshell.enabled" | "openshell_enabled" => Some(Self::OpenShell),
            "openshell.runtime_path" => Some(Self::OpenShellRuntimePath),
            "openshell.prover_path" => Some(Self::OpenShellProverPath),
            "openshell.gateway_url" => Some(Self::OpenShellGatewayUrl),
            "openshell.sandbox_image" => Some(Self::OpenShellSandboxImage),
            "queue" => Some(Self::Queue),
            "queue.count" | "queueCount" => Some(Self::QueueCount),
            "queue.paused" | "queuePaused" => Some(Self::QueuePaused),
            "steering" => Some(Self::Steering),
            _ => None,
        }
    }

    pub(super) fn canonical(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Profile => "profile",
            Self::Host => "host",
            Self::Hardware => "hardware",
            Self::Effort => "effort",
            Self::ContextBudget => "contextBudget",
            Self::Limit(field) | Self::FleetLimit(field) => field,
            Self::EvidenceWorkspace => "seat.evidence_workspace",
            Self::StartBase => "start.base",
            Self::StartSync => "start.sync",
            Self::Statusbar => "statusbar",
            Self::Notify => "notify",
            Self::Debug => "debug",
            Self::Verbosity => "verbosity",
            Self::PermissionMode => "permissionMode",
            Self::OpenShell => "openshell",
            Self::OpenShellRuntimePath => "openshell.runtime_path",
            Self::OpenShellProverPath => "openshell.prover_path",
            Self::OpenShellGatewayUrl => "openshell.gateway_url",
            Self::OpenShellSandboxImage => "openshell.sandbox_image",
            Self::Queue => "queue",
            Self::QueueCount => "queue.count",
            Self::QueuePaused => "queue.paused",
            Self::Steering => "steering",
        }
    }

    pub(super) fn value_type(self) -> &'static str {
        match self {
            Self::Model
            | Self::Profile
            | Self::Host
            | Self::Hardware
            | Self::Effort
            | Self::StartBase
            | Self::StartSync
            | Self::Notify
            | Self::Verbosity
            | Self::PermissionMode
            | Self::OpenShellRuntimePath
            | Self::OpenShellProverPath
            | Self::OpenShellGatewayUrl
            | Self::OpenShellSandboxImage => "string",
            Self::ContextBudget
            | Self::Limit(_)
            | Self::FleetLimit(_)
            | Self::QueueCount
            | Self::Steering => "integer",
            Self::Statusbar
            | Self::Debug
            | Self::OpenShell
            | Self::QueuePaused
            | Self::EvidenceWorkspace => "boolean",
            Self::Queue => "object",
        }
    }

    pub(super) fn scope(self) -> &'static str {
        match self {
            Self::Model => "session; private config with --save",
            Self::Profile | Self::Host | Self::Hardware => {
                "session; private fleet or config selection"
            }
            Self::Effort => "session via /effort; private config via /settings set",
            Self::FleetLimit(_) => "active source; edit a named private fleet profile by ID",
            Self::ContextBudget
            | Self::Limit(_)
            | Self::EvidenceWorkspace
            | Self::StartBase
            | Self::StartSync => "private config (effective in this session)",
            Self::Statusbar
            | Self::Notify
            | Self::Debug
            | Self::Verbosity
            | Self::PermissionMode
            | Self::Queue
            | Self::QueueCount
            | Self::QueuePaused
            | Self::Steering => "session (process only)",
            Self::OpenShell
            | Self::OpenShellRuntimePath
            | Self::OpenShellProverPath
            | Self::OpenShellGatewayUrl
            | Self::OpenShellSandboxImage => "private config (effective in this session)",
        }
    }

    pub(super) fn setter(self) -> Option<&'static str> {
        match self {
            Self::Model => Some("/model ID|clear [--save]"),
            Self::Profile | Self::Host => Some("/fleet use ID"),
            Self::Hardware => Some("/fleet hardware ID SKU; /settings propose hardware ID:SKU"),
            Self::FleetLimit(_) => Some("/settings propose KEY ID:N"),
            Self::Limit(_) | Self::EvidenceWorkspace | Self::StartBase | Self::StartSync => {
                Some("/settings propose KEY VALUE")
            }
            Self::Effort => Some("/effort l|m|h|x|none; /settings set effort VALUE"),
            Self::ContextBudget => Some("/settings set context.budget VALUE"),
            Self::Statusbar => Some("/statusbar on|off; /settings set statusbar VALUE"),
            Self::Notify => Some("/notify off|attention|all; /settings set notify VALUE"),
            Self::Debug => Some("/debug on|off; /settings set debug VALUE"),
            Self::Verbosity => Some("/verbosity quiet|normal|verbose"),
            Self::PermissionMode => Some("/permissions mode prompt|read-only|accept-edits"),
            Self::OpenShell => Some("/settings set openshell.enabled true|false"),
            Self::OpenShellRuntimePath => Some("/settings set openshell.runtime_path PATH"),
            Self::OpenShellProverPath => Some("/settings set openshell.prover_path PATH"),
            Self::OpenShellGatewayUrl => Some("/settings set openshell.gateway_url URL"),
            Self::OpenShellSandboxImage => Some("/settings set openshell.sandbox_image IMAGE"),
            Self::Queue => Some("/queue TEXT|pause|resume|drop N|clear"),
            Self::QueueCount => None,
            Self::QueuePaused => Some("/queue pause|resume"),
            Self::Steering => Some("/steer TEXT|drop N|clear"),
        }
    }

    pub(super) fn permission_required(self) -> bool {
        matches!(
            self,
            Self::Limit(_)
                | Self::FleetLimit(_)
                | Self::EvidenceWorkspace
                | Self::StartBase
                | Self::StartSync
                | Self::Profile
                | Self::Host
                | Self::Hardware
                | Self::OpenShell
                | Self::OpenShellRuntimePath
                | Self::OpenShellProverPath
                | Self::OpenShellGatewayUrl
                | Self::OpenShellSandboxImage
        )
    }

    pub(super) fn permission(self) -> &'static str {
        if matches!(
            self,
            Self::Limit(_)
                | Self::FleetLimit(_)
                | Self::EvidenceWorkspace
                | Self::StartBase
                | Self::StartSync
                | Self::Profile
                | Self::Host
                | Self::Hardware
        ) {
            "fresh one-time approval; no saved grant can approve a proposal"
        } else if self.permission_required() {
            "scoped Tool approval; an explicit rule may decide; no blanket bypass"
        } else if self == Self::QueueCount {
            "none; derived from queue entries"
        } else {
            "none for this setting"
        }
    }

    pub(super) fn note(self) -> Option<&'static str> {
        match self {
            Self::Limit("llm.context_max") => Some(
                "Declared model capacity in tokens; 0 means unknown. A fleet profile supplies its own capacity.",
            ),
            Self::Limit("seat.scope_expansion") => Some(
                "Additional unprotected files per task: 0 (strict) to 16. Protected files stay denied.",
            ),
            Self::EvidenceWorkspace => Some(
                "Carry validated acceptance state across coder handoffs. Review is still required when configured.",
            ),
            Self::StartBase => Some(
                "Use trunk for the default branch or current for the caller's HEAD. Does not switch the current checkout.",
            ),
            Self::StartSync => Some(
                "fetch contacts origin before new work; offline skips fetching and cannot establish freshness.",
            ),
            Self::FleetLimit(_) => Some(
                "Declared value of the active fleet source, not measured use. Edit with ID:N, then reselect the profile to refresh this session.",
            ),
            Self::Model => {
                Some("No model is silently selected; ROSTER_LLM_MODEL can override at startup.")
            }
            Self::Profile => Some("A custom endpoint is shown as (custom)."),
            Self::Hardware => Some(
                "Declared fleet hardware, not measured utilization. Use /fleet list to inspect named sources.",
            ),
            Self::Host => Some(
                "Only the endpoint host and optional port are shown; ROSTER_LLM_BASE_URL can override at startup.",
            ),
            Self::ContextBudget => {
                Some("Character pack budget, not measured model context tokens.")
            }
            Self::PermissionMode => Some("No blanket auto/YOLO; protected surfaces remain denied."),
            Self::Notify => Some(
                "One terminal bell when a work line fails, blocks or waits; ROSTER_NOTIFY sets the start value. The status rail text stays primary.",
            ),
            Self::OpenShell
            | Self::OpenShellRuntimePath
            | Self::OpenShellProverPath
            | Self::OpenShellGatewayUrl
            | Self::OpenShellSandboxImage => Some(
                "Readiness is separate; /doctor openshell --opt-in inspects it and does not prove containment.",
            ),
            _ => None,
        }
    }
}

pub(super) fn settings_explain_args(raw_args: &str) -> Option<(&str, bool)> {
    let mut words = raw_args.split_ascii_whitespace();
    if words.next()? != "explain" {
        return None;
    }
    let key = words.next()?;
    if key.len() > 64 || key == "--json" {
        return None;
    }
    let json = match (words.next(), words.next()) {
        (None, None) => false,
        (Some("--json"), None) => true,
        _ => return None,
    };
    Some((key, json))
}

pub(super) fn model_settings_explain(command: &str) -> bool {
    if command.chars().any(char::is_control) {
        return false;
    }
    command
        .strip_prefix("/settings ")
        .and_then(settings_explain_args)
        .is_some_and(|(key, _)| SettingKey::parse(key).is_some())
}

pub fn config_setting(
    key: &str,
    value: &str,
    env: Option<&Value>,
    api_key_env: Option<&str>,
) -> Result<ConfigSetting, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let redaction_cfg = redaction::Config {
        environment: env_val,
        api_key_env: api_key_env.map_or_else(|| Text::from("ROSTER_API_KEY"), Text::from),
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let redacted = redaction::evidence(&Text::from(value), &redaction_cfg).to_utf8()?;
    let secret_or_policy_re = regex_lite::Regex::new(r"(?i)\.pem\b|\bagent-policy\b")
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if secret_or_policy_re.is_match(value) || redacted != value {
        return Err(Error::type_error(
            "Config set refuses secrets, PEM paths, endpoints, and policy.",
        ));
    }
    if matches!(key, "openshell.enabled" | "openshell_enabled") {
        if !["on", "off", "true", "false"].contains(&value) {
            return Err(Error::type_error(
                "Config openshell.enabled must be true or false.",
            ));
        }
        return Ok(ConfigSetting {
            field: "openshell.enabled",
            value: ConfigSettingValue::Boolean(matches!(value, "on" | "true")),
        });
    }
    if matches!(key, "openshell.runtime_path" | "openshell.prover_path") {
        crate::openshell::validate_local_path_arg(value, key)?;
        return Ok(ConfigSetting {
            field: if key == "openshell.runtime_path" {
                "openshell.runtime_path"
            } else {
                "openshell.prover_path"
            },
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if key == "openshell.gateway_url" {
        let parsed = config::base_url(&Text::from(value), "openshell.gateway_url")?;
        if let Some(host) = parsed.host_str() {
            if crate::openshell::is_forbidden_metadata_host(host) {
                return Err(Error::type_error(
                    "openshell.gateway_url denies cloud metadata endpoints.",
                ));
            }
        }
        return Ok(ConfigSetting {
            field: "openshell.gateway_url",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if key == "openshell.sandbox_image" {
        if value.trim().is_empty()
            || value.starts_with('-')
            || value.bytes().any(|b| matches!(b, 0..=32 | 127))
        {
            return Err(Error::type_error(
                "openshell.sandbox_image must be a valid image reference without whitespace.",
            ));
        }
        return Ok(ConfigSetting {
            field: "openshell.sandbox_image",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    let forbidden_re = regex_lite::Regex::new(r"(?i)\.pem\b|https?://|\bagent-policy\b")
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if forbidden_re.is_match(value) {
        return Err(Error::type_error(
            "Config set refuses secrets, PEM paths, endpoints, and policy.",
        ));
    }
    if matches!(key, "effort" | "llm.effort") {
        if !["l", "m", "h", "x", "none"].contains(&value) {
            return Err(Error::type_error(
                "Config effort must be l, m, h, x, or none.",
            ));
        }
        return Ok(ConfigSetting {
            field: "effort",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if matches!(
        key,
        "context"
            | "context-budget"
            | "context_budget"
            | "context.budget"
            | "context_chars"
            | "contextBudget"
            | "seat.context_chars"
    ) {
        let valid = !value.is_empty()
            && !value.starts_with('0')
            && value.bytes().all(|b| b.is_ascii_digit())
            && value
                .parse::<u64>()
                .ok()
                .is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n));
        if !valid {
            return Err(Error::type_error(
                "Config context budget must be a positive safe integer.",
            ));
        }
        return Ok(ConfigSetting {
            field: "context_budget",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if matches!(key, "statusbar" | "debug") {
        if !["on", "off", "true", "false"].contains(&value) {
            return Err(Error::type_error(
                "Config session toggle must be on or off.",
            ));
        }
        let field = if key == "statusbar" {
            "statusbar"
        } else {
            "debug"
        };
        return Ok(ConfigSetting {
            field,
            value: ConfigSettingValue::Boolean(matches!(value, "on" | "true")),
        });
    }
    if key == "notify" {
        let mode = crate::shell::commands::NotifyMode::parse(value)
            .ok_or_else(|| Error::type_error("Config notify must be off, attention or all."))?;
        return Ok(ConfigSetting {
            field: "notify",
            value: ConfigSettingValue::Text(mode.label().to_owned()),
        });
    }
    Err(Error::type_error(
        "Config set allows only effort, context budget, statusbar, notify, and debug.",
    ))
}

pub async fn set_config_value(
    installation: &Path,
    cwd: &Path,
    field: &str,
    value: &str,
    token: Option<&crate::cancel::CancellationToken>,
) -> Result<Value, Error> {
    let env_val = crate::ask::environment_value_from_process();
    let root = config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?;
    save_config_value(&root, field, value, token).await
}

pub(super) fn change_config_value(cfg: &mut Value, field: &str, value: &str) -> Result<(), Error> {
    if let Some(SettingKey::Limit(key)) = SettingKey::parse(field) {
        let (group, name) = key
            .split_once('.')
            .ok_or_else(|| Error::type_error("Invalid limit."))?;
        let number = value
            .parse::<u32>()
            .ok()
            .filter(|n| {
                (*n > 0 || matches!(key, "seat.scope_expansion" | "llm.context_max"))
                    && n.to_string() == value
            })
            .ok_or_else(|| {
                Error::type_error("Use a whole number in the supported range for this limit.")
            })?;
        let number = Value::Number(f64::from(number));
        let mut section = cfg
            .get(group)
            .cloned()
            .ok_or_else(|| Error::type_error("Missing settings group."))?;
        domain::put(&mut section, name, number.clone())?;
        domain::put(cfg, group, section)?;
        if key == "seat.turn_budget"
            && let Some(mut legacy) = cfg.get("loop").cloned()
        {
            domain::put(&mut legacy, "turns", number)?;
            domain::put(cfg, "loop", legacy)?;
        }
        return Ok(());
    }
    match field {
        "seat.evidence_workspace" | "start.base" | "start.sync" => {
            let next = match (field, value) {
                ("seat.evidence_workspace", "true" | "false") => Value::Boolean(value == "true"),
                ("start.base", "trunk" | "current") | ("start.sync", "fetch" | "offline") => {
                    Value::string(value)
                }
                _ => {
                    return Err(Error::type_error(
                        "Invalid choice. Use /settings list for supported values.",
                    ));
                }
            };
            let (group, name) = field
                .split_once('.')
                .ok_or_else(|| Error::type_error("Invalid setting."))?;
            let mut section = cfg
                .get(group)
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut section, name, next)?;
            domain::put(cfg, group, section)?;
        }
        "model" => {
            let mut llm = cfg
                .get("llm")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut llm, "model", Value::string(value))?;
            domain::put(cfg, "llm", llm)?;
        }
        "effort" => {
            let mut llm = cfg
                .get("llm")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut llm, "effort", Value::string(value))?;
            domain::put(&mut llm, "effort_override", Value::string(value))?;
            domain::put(cfg, "llm", llm)?;
        }
        "context_budget" => {
            let budget = value
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=MAX_SAFE_INTEGER).contains(n))
                .ok_or_else(|| {
                    Error::type_error("Config context budget must be a positive safe integer.")
                })?;
            let mut seat = cfg
                .get("seat")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut seat, "context_chars", Value::Number(budget as f64))?;
            domain::put(cfg, "seat", seat)?;
            if let Some(mut ctx) = cfg.get("context").cloned() {
                domain::put(&mut ctx, "budget", Value::Number(budget as f64))?;
                domain::put(cfg, "context", ctx)?;
            }
        }
        "openshell.enabled" => {
            let mut openshell = cfg
                .get("openshell")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(
                &mut openshell,
                "enabled",
                Value::Boolean(matches!(value, "true" | "on")),
            )?;
            domain::put(cfg, "openshell", openshell)?;
        }
        "openshell.runtime_path"
        | "openshell.prover_path"
        | "openshell.gateway_url"
        | "openshell.sandbox_image" => {
            let subkey = field.strip_prefix("openshell.").unwrap_or(field);
            let mut openshell = cfg
                .get("openshell")
                .cloned()
                .unwrap_or_else(|| Value::object(vec![("enabled", Value::Boolean(false))]));
            if openshell.get("enabled").is_none() {
                domain::put(&mut openshell, "enabled", Value::Boolean(false))?;
            }
            domain::put(&mut openshell, subkey, Value::string(value))?;
            domain::put(cfg, "openshell", openshell)?;
        }
        _ => {
            return Err(Error::type_error(
                "Unsupported private configuration setting",
            ));
        }
    }
    Ok(())
}

pub(super) async fn save_config_value(
    root: &Path,
    field: &str,
    value: &str,
    token: Option<&crate::cancel::CancellationToken>,
) -> Result<Value, Error> {
    if let Some(token) = token {
        token.check()?;
    }
    let previous = settings::read_private_file(root, settings::Name::Config)?;
    save_reviewed_config_value(root, field, value, previous, token).await
}

pub(super) async fn save_reviewed_config_value(
    root: &Path,
    field: &str,
    value: &str,
    previous: Option<Text>,
    token: Option<&crate::cancel::CancellationToken>,
) -> Result<Value, Error> {
    let mut cfg = match &previous {
        Some(src) => config::parse(src)?,
        None => config::defaults()?,
    }
    .as_value()
    .clone();
    change_config_value(&mut cfg, field, value)?;
    let formatted = config::format(&cfg)?;
    let validated = config::parse(&formatted)?.as_value().clone();
    if root.join(".git").exists() || root.join(".gitignore").exists() {
        settings::ensure_private_files_ignored(root, &[settings::Name::Config], token).await?;
    }
    if let Some(token) = token {
        token.check()?;
    }
    settings::write_private_documents(
        root,
        &[settings::Document {
            name: settings::Name::Config,
            source: formatted,
            expected_source: Some(previous),
        }],
    )?;
    Ok(validated)
}
