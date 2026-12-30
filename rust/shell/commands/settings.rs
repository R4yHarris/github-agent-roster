use super::NotifyMode;
use super::model::{hardware_label, public_label};
use crate::json::Value;
use crate::shell::configuration::{
    ProposalSource, SettingKey, change_config_value, endpoint_host, save_reviewed_config_value,
    settings_explain_args,
};
use crate::shell::environment::ensure_delivery_tool_env;
use crate::shell::permissions::policy::{Action, Effect, Kind};
use crate::shell::session::Verbosity;
use crate::shell::{
    ConfigSetting, ConfigSettingValue, ShellAction, ShellSession, clean_display, config_setting,
    public_config,
};
use crate::text::Text;
use crate::update::run_self_update;
use crate::{Error, arguments, domain};
use std::path::PathBuf;

mod catalog;

struct ConfigChange {
    setting: ConfigSetting,
    target: Option<(PathBuf, Option<Text>)>,
}

enum SettingChange {
    Config(ConfigChange),
    Profile(crate::fleet::Profile),
    Fleet {
        root: PathBuf,
        previous: Text,
        updated: Text,
        message: String,
    },
    Model(String),
    Verbosity(Verbosity),
}

const PROPOSAL_USAGE: &str = "Use /settings propose KEY VALUE. See /settings list for supported values. One change per approval; no secrets, URLs or commands.";

const SETTINGS_GUIDE: &str = "\
Settings setup (offline; nothing changed)
  Inspect       /settings list [GROUP|KEY]  |  /settings explain KEY  |  /settings path
  Model source  /fleet list  |  /fleet use ID  |  /model ID --save
  Hardware      /fleet hardware ID SKU  |  /help fleet  |  roster onboard --discover
  Capacity      /settings propose fleet.context_max ID:N  |  /settings list fleet
  Reasoning     /effort l|m|h|x|none  |  /settings set context.budget N
  Limits        /settings propose KEY N: llm.max_requests, llm.request_timeout_ms,
                planner.turn_budget, seat.turn_budget, seat.max_attempts, seat.task_timeout_ms
  Execution     /settings list seat  |  /settings list start
  Display       /statusbar on|off  |  /verbosity quiet|normal|verbose  |  /debug status
  Alerts        /notify status|attention|all|off|test  (one bell; text stays on the rail)
  Work          /queue list  |  /steer list  |  /agents tree  |  /sessions
  Access        /permissions status  |  /directory list  |  /doctor openshell
  Credentials   /passkey status  |  /vault status  |  /identity status
  Installation  /doctor  |  /update --check
Use /settings assist REQUEST for one model proposal or /settings propose KEY VALUE directly.
Only the nonsecret request goes to the configured model. Never enter passwords, tokens or key paths here.
";

impl ShellSession {
    pub(super) async fn command_settings(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args == "assist" {
            return Ok(ShellAction::Continue(SETTINGS_GUIDE.to_owned()));
        }
        if let Some(request) = raw_args.strip_prefix("assist ") {
            return self.assist_setting(request.trim()).await;
        }
        if raw_args.split_ascii_whitespace().next() == Some("list") {
            return catalog::list(raw_args);
        }
        if raw_args == "path" || raw_args.starts_with("set ") {
            return self.command_config(raw_args).await;
        }
        if raw_args.split_ascii_whitespace().next() == Some("propose") {
            return self
                .propose_setting(raw_args, ProposalSource::Operator)
                .await
                .map(ShellAction::Continue);
        }
        if raw_args.split_ascii_whitespace().next() == Some("explain") {
            let (key, json) = settings_explain_args(raw_args)
                .ok_or_else(|| Error::type_error("Use /settings explain KEY [--json]."))?;
            let setting = SettingKey::parse(key).ok_or_else(|| {
                Error::type_error(
                    "Unknown or protected setting. Use /settings for safe keys; /model, /fleet, /identity, /vault and /permissions are dedicated controls.",
                )
            })?;
            return self.command_settings_explain(key, setting, json);
        }
        if !matches!(raw_args, "" | "status" | "--json" | "status --json") {
            return Err(Error::type_error(
                "Use /settings [status|list [GROUP|KEY]|path|explain KEY|set KEY VALUE|propose KEY VALUE|assist REQUEST] [--json].",
            ));
        }
        let effective = self.effective_settings()?;
        if raw_args.contains("--json") {
            return Ok(ShellAction::Continue(format!(
                "{}\n",
                self.redact_text(&effective.json())?
            )));
        }
        let model = clean_display(effective.get("model"), "-");
        let profile = clean_display(effective.get("profile"), "(custom)");
        let host = clean_display(effective.get("host"), "-");
        let hardware = clean_display(effective.get("hardware"), "-");
        let effort = clean_display(effective.get("effort"), "-");
        let context = effective
            .get("contextBudget")
            .and_then(|value| domain::safe_integer(Some(value)))
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let statusbar = effective.get("statusbar") == Some(&Value::Boolean(true));
        let debug = effective.get("debug") == Some(&Value::Boolean(true));
        let verbosity = clean_display(effective.get("verbosity"), "-");
        let notify = clean_display(effective.get("notify"), "-");
        let permission_mode = clean_display(effective.get("permissionMode"), "-");
        let openshell = effective.get("openshell") == Some(&Value::Boolean(true));
        let queue = effective.get("queue");
        let count = queue
            .and_then(|value| value.get("count"))
            .and_then(|value| domain::safe_integer(Some(value)))
            .unwrap_or(0);
        let paused = queue.and_then(|value| value.get("paused")) == Some(&Value::Boolean(true));
        let steering = effective
            .get("steering")
            .and_then(|value| domain::safe_integer(Some(value)))
            .unwrap_or(0);
        let out = format!(
            "Settings (effective session values)\nModel: {model} | Profile: {profile} | Host: {host} | Hardware: {hardware} (declared)\nEffort: {effort} | Context budget: {context} characters\nStatus bar: {} | Debug: {} | Verbosity: {verbosity} | Notify: {notify}\nPermission mode: {permission_mode} | OpenShell: {} (readiness is separate)\nQueue: {count}/16 ({}) | Steering: {steering} pending\nUse /settings explain KEY [--json] or /settings set KEY VALUE for safe fields; /model --save, /fleet, /permissions, /identity and /vault are dedicated controls.\nUse /settings propose KEY VALUE for one-time approval, e.g. /settings propose profile ID from /fleet list.\n",
            if statusbar { "on" } else { "off" },
            if debug { "on" } else { "off" },
            if openshell { "enabled" } else { "disabled" },
            if paused { "paused" } else { "ready" },
        );
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    async fn assist_setting(&mut self, request: &str) -> Result<ShellAction, Error> {
        use crate::shell::chat::{TextTask, text_request};
        if request.is_empty()
            || request.len() > 1024
            || request.chars().any(char::is_control)
            || self.redact_text(request)? != request
            || !crate::shell::safe_history_line(request, Some(&self.environment), false)
            || request.contains("://")
            || request.contains('\\')
            || request.split_whitespace().any(|word| {
                let lower = word.to_ascii_lowercase();
                lower.starts_with('/')
                    || [".pfx", ".key", ".env", "api_key=", "secret="]
                        .iter()
                        .any(|marker| lower.contains(marker))
            })
        {
            return Err(Error::type_error(
                "Use a nonsecret, single-line settings request of at most 1024 bytes. Use /settings assist for dedicated setup commands.",
            ));
        }
        if !self.has_configured_endpoint() {
            return Err(Error::type_error(
                "No model configured. Use /settings assist for offline guidance or roster onboard to set up a source.",
            ));
        }
        let input = text_request(&catalog::instructions(), request);
        self.agent_phase(
            1,
            "Preparing one settings proposal; no project files or history sent",
        )?;
        let response = self.complete_text(TextTask::Settings, &input).await?
            .ok_or_else(|| Error::type_error("No complete settings response. Nothing changed; use /settings assist for offline guidance."))?;
        if let Some(key) = response.strip_prefix("guide ") {
            return catalog::guide(key);
        }
        if let Some(topic) = response.strip_prefix("help ") {
            if matches!(
                topic,
                "settings"
                    | "fleet"
                    | "model"
                    | "auth"
                    | "identity"
                    | "vault"
                    | "passkey"
                    | "permissions"
                    | "directory"
                    | "doctor"
                    | "update"
                    | "queue"
                    | "agents"
                    | "steer"
                    | "session"
            ) && let Some(help) = crate::shell::format_help(topic)
            {
                return Ok(ShellAction::Continue(format!(
                    "Setup guidance only; nothing changed.\n{help}"
                )));
            }
            return Err(Error::type_error(
                "Unrecognized settings topic. Nothing changed.",
            ));
        }
        self.propose_setting(&response, ProposalSource::Model)
            .await
            .map(ShellAction::Continue)
    }

    fn effective_settings(&self) -> Result<Value, Error> {
        let llm = self.config.get("llm");
        let model = llm
            .and_then(|value| value.get("model"))
            .map(|value| clean_display(Some(value), "-"))
            .unwrap_or_else(|| "-".to_owned());
        let effort = llm
            .and_then(|value| value.get("effort"))
            .map(|value| clean_display(Some(value), "-"))
            .unwrap_or_else(|| "-".to_owned());
        let profile = self.fleet_profile_id.clone().unwrap_or_else(|| {
            llm.and_then(|value| value.get("profile"))
                .map(|value| clean_display(Some(value), "(custom)"))
                .unwrap_or_else(|| "(custom)".to_owned())
        });
        let context = self
            .config
            .get("seat")
            .and_then(|value| value.get("context_chars"))
            .and_then(|value| crate::domain::safe_integer(Some(value)));
        let openshell = self
            .config
            .get("openshell")
            .and_then(|value| value.get("enabled"))
            == Some(&Value::Boolean(true));
        let steering = self
            .steering_inbox
            .lock()
            .map_err(|_| Error::new("Error", "Cannot inspect steering notes"))?
            .len();
        Ok(Value::object(vec![
            ("model", Value::string(&model)),
            ("profile", Value::string(&profile)),
            ("host", Value::string(&self.host_str())),
            (
                "hardware",
                llm.map_or(Value::Null, |llm| Value::string(&hardware_label(llm))),
            ),
            ("effort", Value::string(&effort)),
            (
                "contextBudget",
                context.map_or(Value::Null, |value| Value::Number(value as f64)),
            ),
            ("statusbar", Value::Boolean(self.statusbar)),
            ("notify", Value::string(self.notify.label())),
            ("debug", Value::Boolean(self.debug.enabled())),
            ("verbosity", Value::string(self.verbosity.label())),
            ("permissionMode", Value::string(&self.permission_mode)),
            ("openshell", Value::Boolean(openshell)),
            (
                "queue",
                Value::object(vec![
                    ("count", Value::Number(self.ask_queue.len() as f64)),
                    ("paused", Value::Boolean(self.queue_paused)),
                ]),
            ),
            ("steering", Value::Number(steering as f64)),
        ]))
    }

    fn command_settings_explain(
        &self,
        key: &str,
        setting: SettingKey,
        json: bool,
    ) -> Result<ShellAction, Error> {
        let value = match setting {
            SettingKey::Limit(_)
            | SettingKey::StartBase
            | SettingKey::StartSync
            | SettingKey::EvidenceWorkspace => self.private_setting_value(setting),
            SettingKey::FleetLimit(field) => self
                .fleet_profile_id
                .as_ref()
                .and_then(|_| self.config.get("llm")?.get(field.strip_prefix("fleet.")?))
                .cloned()
                .unwrap_or(Value::Null),
            SettingKey::QueueCount => self
                .effective_settings()?
                .get("queue")
                .and_then(|queue| queue.get("count"))
                .cloned()
                .unwrap_or(Value::Null),
            SettingKey::QueuePaused => self
                .effective_settings()?
                .get("queue")
                .and_then(|queue| queue.get("paused"))
                .cloned()
                .unwrap_or(Value::Null),
            SettingKey::OpenShellRuntimePath
            | SettingKey::OpenShellProverPath
            | SettingKey::OpenShellGatewayUrl
            | SettingKey::OpenShellSandboxImage => {
                let field = setting
                    .canonical()
                    .strip_prefix("openshell.")
                    .ok_or_else(|| Error::new("Error", "Invalid OpenShell setting"))?;
                self.open_shell_setting_value(field)?
            }
            _ => self
                .effective_settings()?
                .get(setting.canonical())
                .cloned()
                .unwrap_or(Value::Null),
        };
        let scope = setting.scope();
        let setter = setting.setter();
        let permission = setting.permission();
        let permission_required = setting.permission_required();
        let note = setting.note();
        if json {
            let schema = Value::object(vec![
                ("key", Value::string(key)),
                ("canonicalKey", Value::string(setting.canonical())),
                ("value", value),
                ("type", Value::string(setting.value_type())),
                ("scope", Value::string(scope)),
                ("setter", setter.map_or(Value::Null, Value::string)),
                ("permission", Value::string(permission)),
                ("permissionRequired", Value::Boolean(permission_required)),
                ("note", note.map_or(Value::Null, Value::string)),
            ]);
            return Ok(ShellAction::Continue(format!(
                "{}\n",
                self.redact_text(&schema.json())?
            )));
        }
        let effective = match value {
            Value::Null => "-".to_owned(),
            Value::String(text) => text.to_utf8()?,
            value => value.json(),
        };
        let mut out = format!(
            "Setting: {key}\nEffective value: {effective}\nCanonical key: {}\nType: {}\nScope: {scope}\nDedicated setter: {}\nPermission: {permission}\nPermission required: {}\n",
            setting.canonical(),
            setting.value_type(),
            setter.unwrap_or("- (read-only; no direct setter)"),
            if permission_required { "yes" } else { "no" },
        );
        if let Some(note) = note {
            out.push_str(&format!("{note}\n"));
        }
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    fn open_shell_setting_value(&self, field: &str) -> Result<Value, Error> {
        let raw = self
            .config
            .get("openshell")
            .and_then(|value| value.get(field))
            .and_then(Value::as_string);
        let raw = raw
            .map(Text::to_utf8)
            .transpose()?
            .filter(|value| !value.trim().is_empty());
        let Some(raw) = raw else {
            return Ok(Value::Null);
        };
        let lower = raw.to_ascii_lowercase();
        if lower.contains("-----begin ") || lower.contains("-----end ") {
            return Ok(Value::string("[REDACTED:PRIVATE_KEY]"));
        }
        if lower.contains(".pem") || lower.contains(".pfx") || lower.contains(".key") {
            return Ok(Value::string("[redacted PEM path]"));
        }
        if field == "gateway_url"
            && url::Url::parse(&raw).is_ok_and(|url| {
                !url.username().is_empty()
                    || url.password().is_some_and(|value| !value.is_empty())
                    || url.query().is_some()
                    || url.fragment().is_some()
            })
        {
            return Ok(Value::string("[redacted URL]"));
        }
        let raw = crate::shell::strip_vt_only(&raw);
        let safe = raw
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>();
        Ok(Value::string(&self.redact_text(&safe)?))
    }

    fn private_setting_value(&self, key: SettingKey) -> Value {
        let value = key
            .canonical()
            .split_once('.')
            .and_then(|(group, name)| self.config.get(group)?.get(name));
        match (key, value) {
            (SettingKey::StartBase, None) => Value::string("trunk"),
            (SettingKey::StartBase, Some(_))
                if !domain::is_text(value, "current") && !domain::is_text(value, "trunk") =>
            {
                Value::string("(custom ref)")
            }
            (SettingKey::StartSync, None) => Value::string("fetch"),
            _ => value.cloned().unwrap_or(Value::Null),
        }
    }

    fn check_setting_source(&self, field: &str) -> Result<(), Error> {
        if self.fleet_profile_id.is_some()
            && matches!(field, "llm.context_max" | "llm.request_timeout_ms")
        {
            return Err(Error::type_error(
                "A fleet source is selected. Use /settings list fleet for per-profile limits.",
            ));
        }
        let variable = match field {
            "start.base" => "ROSTER_START_BASE",
            "start.sync" => "ROSTER_START_SYNC",
            "llm.request_timeout_ms" => "ROSTER_LLM_REQUEST_TIMEOUT_MS",
            "seat.task_timeout_ms" => "ROSTER_TASK_TIMEOUT_MS",
            _ => return Ok(()),
        };
        if crate::config::environment_value(&self.environment, variable)?.is_some() {
            return Err(Error::type_error(format!(
                "{variable} overrides {field}. Remove the override and restart before changing this setting."
            )));
        }
        Ok(())
    }

    pub(super) fn fleet_settings_root(&self) -> Result<PathBuf, Error> {
        crate::config::resolve_fleet_root_with_env(
            Some(&self.installation),
            &self.current_root(),
            Some(&self.environment),
        )
    }

    pub(super) async fn propose_setting(
        &mut self,
        args: &str,
        source: ProposalSource,
    ) -> Result<String, Error> {
        self.review_setting(args, source, Self::approve_once).await
    }

    async fn review_setting(
        &mut self,
        args: &str,
        source: ProposalSource,
        approve: impl FnOnce(&mut Self, Action, &str) -> Result<(), Error>,
    ) -> Result<String, Error> {
        let token = self.cancellation.token();
        token.check()?;
        if args.len() > 384 || !args.is_ascii() || args.bytes().any(|b| b.is_ascii_control()) {
            return Err(Error::type_error(PROPOSAL_USAGE));
        }
        let mut words = args.split_ascii_whitespace();
        let (Some("propose"), Some(key), Some(value), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            return Err(Error::type_error(PROPOSAL_USAGE));
        };
        if !public_label(value) || self.redact_text(value)? != value {
            return Err(Error::type_error(PROPOSAL_USAGE));
        }
        let key = SettingKey::parse(key).ok_or_else(|| Error::type_error(PROPOSAL_USAGE))?;
        let mut current = clean_display(self.effective_settings()?.get(key.canonical()), "-");
        let (change, field, scope) = match key {
            SettingKey::Limit(_)
            | SettingKey::EvidenceWorkspace
            | SettingKey::StartBase
            | SettingKey::StartSync => {
                let field = key.canonical();
                self.check_setting_source(field)?;
                let (root, previous) = self.config_target()?;
                let mut config = match previous.as_ref() {
                    Some(source) => crate::config::parse(source)?,
                    None => crate::config::defaults()?,
                }
                .as_value()
                .clone();
                change_config_value(&mut config, field, value)?;
                crate::config::format(&config)?;
                current = clean_display(Some(&self.private_setting_value(key)), "default");
                let scope = format!(
                    "Session and private config: {}. Applies to future work. {}",
                    root.join(".roster").join("config.yml").display(),
                    key.note().unwrap_or("")
                );
                (
                    SettingChange::Config(ConfigChange {
                        setting: ConfigSetting {
                            field,
                            value: ConfigSettingValue::Text(value.to_owned()),
                        },
                        target: Some((root, previous)),
                    }),
                    field,
                    scope,
                )
            }
            SettingKey::Hardware | SettingKey::FleetLimit(_) => {
                let (id, proposed) = value.split_once(':').ok_or_else(|| {
                    Error::type_error("Use ID:SKU for hardware or ID:N for fleet limits.")
                })?;
                crate::fleet::validate_id(Some(&Value::string(id)))?;
                let root = self.fleet_settings_root()?;
                let previous =
                    crate::settings::read_private_file(&root, crate::settings::Name::Fleet)?
                        .ok_or_else(|| {
                            Error::type_error("No private fleet. Use /fleet add first.")
                        })?;
                let fleet = crate::fleet::parse(&previous)?;
                let profile = crate::fleet::get_profile(&fleet, &Value::string(id))?.as_value();
                let (updated, message) = if let SettingKey::FleetLimit(field) = key {
                    let name = field
                        .strip_prefix("fleet.")
                        .ok_or_else(|| Error::type_error("Invalid fleet limit."))?;
                    current = format!("{id}:{}", clean_display(profile.get(name), "default"));
                    let updated = crate::fleet::apply_fleet_limit(&fleet, id, name, proposed)?;
                    (
                        updated,
                        format!(
                            "Declared {name} for {id}: {proposed}. Endpoint unchanged. Reselect the profile to refresh this session.\n"
                        ),
                    )
                } else {
                    current = hardware_label(profile);
                    let (updated, _, message) =
                        crate::fleet::apply_fleet_hardware(&fleet, id, proposed)?;
                    (updated, message)
                };
                let scope = format!(
                    "Declared fleet metadata in {}. Endpoint unchanged; reselect the profile to refresh this session.",
                    root.join(".roster").join("fleet.yml").display()
                );
                let updated = crate::fleet::format(&updated.as_value())?;
                (
                    SettingChange::Fleet {
                        root,
                        previous,
                        updated,
                        message,
                    },
                    key.canonical(),
                    scope,
                )
            }
            SettingKey::Profile => {
                let profile = self.session_profile(value)?;
                let selected = profile.as_value();
                crate::fleet::check_profile_binding(&self.config, selected, &self.environment)?;
                let model = self.public_model_id(&clean_display(selected.get("model"), ""))?;
                let host = endpoint_host(&clean_display(selected.get("base_url"), ""))
                    .ok_or_else(|| Error::type_error("Invalid fleet host."))?;
                let hardware = hardware_label(selected);
                let scope = format!(
                    "Session only; pin model {model} on {host}, declared hardware {hardware}. Future requests use that source; auto-routing turns off."
                );
                (SettingChange::Profile(profile), "profile", scope)
            }
            SettingKey::Model if value != "clear" => {
                if self.fleet_profile_id.is_some() {
                    return Err(Error::type_error(
                        "The active fleet model is pinned. Propose a named profile instead.",
                    ));
                }
                let model = self.public_model_id(value)?;
                (
                    SettingChange::Model(model),
                    "model",
                    format!(
                        "Session only; keep host {}, turn off auto-routing.",
                        self.host_str()
                    ),
                )
            }
            SettingKey::Verbosity => {
                let level = match value {
                    "quiet" => Verbosity::Quiet,
                    "normal" => Verbosity::Normal,
                    "verbose" => Verbosity::Verbose,
                    _ => return Err(Error::type_error("Use quiet, normal or verbose.")),
                };
                (
                    SettingChange::Verbosity(level),
                    "verbosity",
                    "Session only.".to_owned(),
                )
            }
            SettingKey::Statusbar
            | SettingKey::Notify
            | SettingKey::Debug
            | SettingKey::ContextBudget
            | SettingKey::Effort
            | SettingKey::OpenShell => {
                let setter = if key == SettingKey::OpenShell {
                    "openshell.enabled"
                } else {
                    key.canonical()
                };
                let change = self.prepare_config_change(setter, value)?;
                let field = change.setting.field;
                let scope = change.target.as_ref().map_or_else(
                    || "Session only.".to_owned(),
                    |(root, _)| {
                        format!(
                            "Session and private config: {}.",
                            root.join(".roster").join("config.yml").display()
                        )
                    },
                );
                (SettingChange::Config(change), field, scope)
            }
            _ => return Err(Error::type_error(PROPOSAL_USAGE)),
        };
        let origin = match source {
            ProposalSource::Operator => "Operator",
            ProposalSource::Model => "Model",
        };
        if matches!(
            key,
            SettingKey::Profile
                | SettingKey::Hardware
                | SettingKey::OpenShell
                | SettingKey::FleetLimit(_)
                | SettingKey::Limit("seat.scope_expansion" | "llm.context_max")
                | SettingKey::StartBase
                | SettingKey::StartSync
                | SettingKey::EvidenceWorkspace
        ) {
            self.require_passkey()?;
        }
        let description =
            format!("{origin} proposal: change {field} from {current} to {value}. {scope}");
        let action = Action::new(Kind::Tool, format!("settings:{field}"));
        approve(self, action.clone(), &description)?;
        token.check()?;
        let decision = self.evaluate_actions(&[action])?;
        if decision.effect == Effect::Deny {
            return Err(Error::new(
                "PermissionDenied",
                format!("Denied: {} ({})", decision.reason, decision.source),
            ));
        }
        let result = match change {
            SettingChange::Fleet {
                root,
                previous,
                updated,
                message,
            } => {
                if root != self.fleet_settings_root()? {
                    return Err(Error::type_error("Fleet target changed. Try again."));
                }
                if root.join(".git").exists() || root.join(".gitignore").exists() {
                    crate::settings::ensure_private_files_ignored(
                        &root,
                        &[crate::settings::Name::Fleet],
                        Some(&token),
                    )
                    .await?;
                }
                token.check()?;
                crate::settings::write_private_documents(
                    &root,
                    &[crate::settings::Document {
                        name: crate::settings::Name::Fleet,
                        source: updated,
                        expected_source: Some(Some(previous)),
                    }],
                )?;
                ShellAction::Continue(message)
            }
            SettingChange::Profile(profile) => {
                if self.session_profile(value)? != profile {
                    return Err(Error::type_error(
                        "The fleet profile changed during approval. Inspect /fleet list and propose it again.",
                    ));
                }
                crate::fleet::check_profile_binding(
                    &self.config,
                    profile.as_value(),
                    &self.environment,
                )?;
                self.use_session_profile(&profile)?
            }
            SettingChange::Model(model) => self.command_model(&model).await?,
            SettingChange::Verbosity(level) => self.command_verbosity(level.label())?,
            SettingChange::Config(change) => self.apply_config_change(change).await?,
        };
        token.check()?;
        let ShellAction::Continue(output) = result else {
            return Err(Error::new("Error", "Expected a settings result."));
        };
        Ok(format!("Approved once: {field} = {value}.\n{output}"))
    }

    pub(super) fn private_settings_root(&self) -> Result<PathBuf, Error> {
        crate::config::resolve_config_root_with_env(
            &self.installation,
            &self.cwd,
            Some(&self.environment),
        )
    }

    fn config_target(&self) -> Result<(PathBuf, Option<Text>), Error> {
        let root = self.private_settings_root()?;
        let previous = crate::settings::read_private_file(&root, crate::settings::Name::Config)?;
        Ok((root, previous))
    }

    fn prepare_config_change(&self, key: &str, value: &str) -> Result<ConfigChange, Error> {
        let setting = config_setting(
            key,
            value,
            Some(&self.environment),
            self.api_key_env().as_deref(),
        )?;
        let target = match setting.field {
            "statusbar" | "debug" | "notify" => None,
            _ => Some(self.config_target()?),
        };
        Ok(ConfigChange { setting, target })
    }

    pub(super) fn command_update(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() && raw_args != "--check" {
            return Err(Error::type_error("Use /update [--check]."));
        }
        let check = raw_args == "--check";
        let mut out = run_self_update(&self.installation, &self.environment, check)?;
        if !check {
            out.push_str("Restart Roster to use the new binary; this session still runs the previous version.\n");
        }
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) async fn command_config(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let words = arguments::split(
            &Text::from(raw_args),
            "Use /config, /config path, or /config set KEY VALUE.",
        )?
        .into_iter()
        .map(|w| w.to_utf8())
        .collect::<Result<Vec<_>, _>>()?;
        if words.is_empty() {
            let out = public_config(&self.installation, &self.cwd, Some(&self.environment))?;
            return Ok(ShellAction::Continue(out));
        }
        if words.len() == 1 && words[0] == "path" {
            let path = self
                .private_settings_root()?
                .join(".roster")
                .join("config.yml");
            return Ok(ShellAction::Continue(format!("{}\n", path.display())));
        }
        if words.len() != 3 || words[0] != "set" {
            return Err(Error::type_error(
                "Use /config, /config path, or /config set KEY VALUE.",
            ));
        }
        let change = self.prepare_config_change(&words[1], &words[2])?;
        if change.setting.field.starts_with("openshell.") {
            self.require_passkey()?;
            self.approve_action(
                Action::new(Kind::Tool, format!("settings:{}", change.setting.field)),
                &format!(
                    "Change OpenShell setting {} to {}.",
                    change.setting.field, words[2]
                ),
            )?;
        }
        self.apply_config_change(change).await
    }

    async fn apply_config_change(&mut self, change: ConfigChange) -> Result<ShellAction, Error> {
        let ConfigChange { setting, target } = change;
        let token = self.cancellation.token();
        token.check()?;
        let suffix = if let Some((root, previous)) = target {
            if root != self.private_settings_root()? {
                return Err(Error::type_error(
                    "Private configuration target changed. Try again.",
                ));
            }
            let value = match &setting.value {
                ConfigSettingValue::Text(text) => text.as_str(),
                ConfigSettingValue::Boolean(true) => "true",
                ConfigSettingValue::Boolean(false) => "false",
            };
            let mut next = self.config.clone();
            change_config_value(&mut next, setting.field, value)?;
            save_reviewed_config_value(&root, setting.field, value, previous, Some(&token)).await?;
            self.config = next;
            if matches!(setting.field, "effort" | "llm.context_max") {
                self.refresh_model_selection()?;
            }
            ""
        } else {
            if setting.field == "notify" {
                let ConfigSettingValue::Text(label) = &setting.value else {
                    return Err(Error::type_error("Notify setting must be text."));
                };
                self.notify = NotifyMode::parse(label)
                    .ok_or_else(|| Error::type_error("Unsupported notify mode."))?;
                return Ok(ShellAction::Continue(
                    "Config notify set for this process.\n".to_owned(),
                ));
            }
            let ConfigSettingValue::Boolean(enabled) = setting.value else {
                return Err(Error::type_error("Session setting must be boolean."));
            };
            match setting.field {
                "statusbar" => self.statusbar = enabled,
                "debug" => self.debug.set_enabled(enabled)?,
                _ => return Err(Error::type_error("Unsupported session setting.")),
            }
            " for this process"
        };
        Ok(ShellAction::Continue(format!(
            "Config {} set{suffix}.\n",
            setting.field
        )))
    }

    pub(super) fn command_vault(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.trim() == "status" {
            let vault = crate::vault::FileVault::from_environment(&self.environment)?;
            return Ok(ShellAction::Continue(format!(
                "{}{}\n",
                vault.storage_status()?,
                self.passkey_status()?
            )));
        }
        if raw_args.trim() == "secure" {
            self.require_passkey()?;
            self.approve_action(
                crate::shell::permissions::policy::Action::new(crate::shell::permissions::policy::Kind::Tool, "vault:secure"),
                "Move the vault master key to the native OS credential store and remove the adjacent file key.",
            )?;
            crate::vault::FileVault::from_environment(&self.environment)?.secure()?;
            return Ok(ShellAction::Continue("Vault master key migrated to the native credential store; the adjacent file key was removed.\n".to_owned()));
        }
        if raw_args.is_empty() || raw_args == "list" {
            let vault = crate::vault::FileVault::from_environment(&self.environment)?;
            let names = vault.list()?;
            if names.is_empty() {
                return Ok(ShellAction::Continue("No secrets stored.\n".to_owned()));
            }
            return Ok(ShellAction::Continue(format!("{}\n", names.join("\n"))));
        }
        if let Some(name) = raw_args.strip_prefix("get ").map(str::trim) {
            if !name.is_empty() && !name.chars().any(char::is_whitespace) {
                crate::vault::validate_secret_name(&Text::from(name))?;
                self.require_passkey()?;
                let vault = crate::vault::FileVault::from_environment(&self.environment)?;
                if vault.get(name)?.is_none() {
                    return Err(Error::new("Error", format!("No secret stored for {name}.")));
                }
                return Ok(ShellAction::Continue(format!(
                    "{name} is stored (value hidden; pipe roster vault get NAME to retrieve it).\n"
                )));
            }
        }
        if let Some(name) = raw_args.strip_prefix("set ").map(str::trim) {
            if !name.is_empty() && !name.chars().any(char::is_whitespace) {
                crate::vault::validate_secret_name(&Text::from(name))?;
                self.require_passkey()?;
                self.pending_secret = Some(name.to_owned());
                return Ok(ShellAction::PromptSecret(
                    "Secret (input hidden): ".to_owned(),
                ));
            }
        }
        Err(Error::type_error(
            "Use /vault [status|list|secure], /vault get NAME, or /vault set NAME at a hidden prompt.",
        ))
    }

    pub(super) async fn command_doctor(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let words = arguments::split(
                    &Text::from(raw_args),
                    "Use /doctor, /doctor warm, /doctor copilot [--opt-in] [--runtime PATH] [--model ID], or /doctor openshell [--opt-in] [--approve-live] [--runtime PATH] [--gateway URL] [--policy PATH] [--provider ID].",
                )?
                .into_iter()
                .map(|w| w.to_utf8())
                .collect::<Result<Vec<_>, _>>()?;
        if words.first().map(String::as_str) == Some("copilot") {
            let mut opts = crate::capabilities::parse_copilot_doctor_args(&words[1..])?;
            opts.is_tty = Some(true);
            let report = crate::capabilities::check_copilot_doctor(&opts)?;
            let out = crate::capabilities::format_copilot_doctor(&report)?;
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        if words.first().map(String::as_str) == Some("openshell") {
            let mut opts = crate::openshell::parse_openshell_doctor_args(&words[1..])?;
            opts.is_tty = Some(true);
            let report = crate::openshell::check_openshell_doctor(&opts)?;
            let out = crate::openshell::format_openshell_doctor(&report)?;
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        if words.is_empty() {
            let source = crate::cancel::CancellationSource::default();
            let root = self.current_root();
            let doc_env = ensure_delivery_tool_env(&self.environment);
            let report =
                crate::local_cli::doctor(&self.installation, &root, &doc_env, &source.token())
                    .await?;
            return Ok(ShellAction::Continue(self.redact_text(&report.output)?));
        }
        if words.len() == 1 && words[0] == "warm" {
            let mut transport =
                crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
            let source = crate::cancel::CancellationSource::default();
            let report = crate::diagnostics::warm_doctor(
                &self.config,
                &self.environment,
                &mut transport,
                &source.token(),
            )
            .await?;
            let status_str = if report.skipped {
                "skipped".to_owned()
            } else {
                report
                    .status
                    .map_or_else(|| "unknown".to_owned(), |s| s.to_string())
            };
            let out = format!("Warm probe: host={} status={status_str}\n", self.host_str());
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        Err(Error::type_error(
            "Use /doctor, /doctor warm, /doctor copilot [--opt-in] [--runtime PATH] [--model ID], or /doctor openshell [--opt-in] [--approve-live] [--runtime PATH] [--gateway URL] [--policy PATH] [--provider ID].",
        ))
    }

    pub(super) fn command_auth(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_auth_command(raw_args)?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) fn command_permissions(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_permissions_command(raw_args)?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) fn command_directory(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_directory_command(raw_args)?;
        Ok(ShellAction::Continue(out))
    }
}

impl ShellSession {
    pub fn handle_auth_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        let words = trimmed.split_whitespace().collect::<Vec<_>>();
        let sub = words.first().copied().unwrap_or("status");
        match sub {
            "status" | "scopes" => {
                let app_status = crate::app_identity::readiness(&self.environment, &self.cwd)?;
                let api_key_name = self
                    .api_key_env()
                    .unwrap_or_else(|| "ROSTER_API_KEY".to_owned());
                let vault = crate::vault::FileVault::from_environment(&self.environment)?;
                let has_vault_key = vault.list()?.contains(&api_key_name);
                let has_env_key =
                    crate::config::environment_value(&self.environment, &api_key_name)?
                        .is_some_and(|key| !key.0.is_empty());
                let llm_key_status = if has_env_key {
                    format!("{api_key_name} (present in environment)")
                } else if has_vault_key {
                    format!("{api_key_name} (stored in encrypted vault)")
                } else {
                    format!("{api_key_name} (unset; use `/auth token {api_key_name}`)")
                };
                Ok(format!(
                    "Authentication & Credential Status: offline\n- GitHub App Publisher: {app_status}\n- Human CLI credentials never authorize publication.\n- Active LLM Credential: {llm_key_status}\n- {}\n- {}",
                    self.passkey_status()?,
                    vault.storage_status()?
                ))
            }
            "token" | "set" => {
                let Some(&name) = words.get(1) else {
                    return Err(Error::type_error(
                        "Use /auth token <SECRET_NAME>; enter the value at the hidden prompt.",
                    ));
                };
                if words.get(2).is_some() {
                    return Err(Error::type_error(
                        "Inline secrets are refused. Use /auth token <SECRET_NAME> and enter the value at the hidden prompt.",
                    ));
                }
                crate::vault::validate_secret_name(&Text::from(name))?;
                self.require_passkey()?;
                self.pending_secret = Some(name.to_owned());
                Ok(format!(
                    "[Auth Required] Enter value for {name} at the next prompt (input is stored in encrypted vault):\n"
                ))
            }
            _ => Err(Error::type_error(
                "Use /auth [status|scopes|token <NAME>]. Secret values are entered at the hidden prompt.",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::agent::model_read_only_command;
    use crate::shell::{NaturalLanguageTranslation, parse_natural_language_translation_json};
    use crate::state::files;
    use std::fs;
    use std::path::PathBuf;

    fn fixture() -> Result<(PathBuf, ShellSession), Box<dyn std::error::Error>> {
        let root =
            std::env::temp_dir().join(format!("roster-settings-explain-{}", files::nonce()?));
        let project = root.join("project");
        let installation = root.join("installation");
        let home = root.join("home");
        files::create_private_directories(&project.join(".git"))?;
        files::create_private_directories(&installation)?;
        files::create_private_directories(&home)?;
        let environment = Value::object(vec![
            (
                "ROSTER_MACHINE_HOME",
                Value::string(&home.to_string_lossy()),
            ),
            ("API_KEY", Value::string("private-example")),
        ]);
        Ok((
            root,
            ShellSession::new(&project, &installation, &environment, false)?,
        ))
    }

    fn output(action: ShellAction) -> Result<String, Box<dyn std::error::Error>> {
        match action {
            ShellAction::Continue(text) => Ok(text),
            _ => Err("Settings did not return text".into()),
        }
    }

    fn json(action: ShellAction) -> Result<Value, Box<dyn std::error::Error>> {
        Ok(crate::json::parse(&Text::from(output(action)?.trim()))?)
    }

    const FLEET: &str = concat!(
        "profiles:\n",
        "  - id: local-gpu\n",
        "    base_url: https://source.example.invalid:8443/private-path/v1\n",
        "    model: team/deepseek-v4\n",
        "    provider: vllm\n",
        "    context_max: 32768\n",
        "    concurrency: 2\n",
        "    hardware: DGX Spark\n",
        "    notes: private-example\n",
        "    api_key_env: BOUND_CREDENTIAL\n",
    );

    #[tokio::test(flavor = "current_thread")]
    async fn settings_catalog_guides_protected_fields_without_reading_or_writing_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let before = session.config.clone();
        let all = json(session.dispatch_line("/settings list --json").await?)?;
        let entries = all
            .get("settings")
            .and_then(domain::items)
            .ok_or("missing settings")?;
        for (key, route) in [
            ("profiles.ollama.api_key_env", "dedicated"),
            ("seat.principal", "fixed"),
            ("fleet.context_max", "approval"),
            ("review.required", "operator"),
            ("queue.count", "read-only"),
        ] {
            let row = entries
                .iter()
                .find(|row| domain::is_text(row.get("key"), key))
                .ok_or("missing entry")?;
            assert!(domain::is_text(row.get("access"), route));
            assert!(row.get("value").is_none());
        }
        let guide = output(catalog::guide("llm.api_key_env")?)?;
        assert!(guide.contains("hidden input") && !guide.contains("ROSTER_API_KEY"));
        assert!(!all.json().contains("private-example"));
        let filtered = output(session.dispatch_line("/settings list fleet").await?)?;
        assert!(filtered.contains("fleet.concurrency ID:N") && !filtered.contains("seat."));
        assert!(catalog::guide("vault\npropose debug on").is_err());
        assert!(model_read_only_command("/settings list --json"));
        assert!(!model_read_only_command("/settings list --json extra"));
        for input in [
            "/settings list private-example",
            "/settings list --json --json",
            "/settings list fleet extra",
            "/settings assist load C:\\keys\\test.pfx",
        ] {
            let error = session
                .dispatch_line(input)
                .await
                .err()
                .ok_or("invalid request accepted")?;
            assert!(
                !error.message.contains("private-example") && !error.message.contains("test.pfx")
            );
        }
        assert_eq!(session.config, before);
        assert!(
            !root
                .join("home")
                .join(".roster")
                .join("config.yml")
                .exists()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reviewed_limits_preserve_named_sources_and_respect_startup_overrides()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let private = root.join("home").join(".roster");
        files::create_private_directories(&private)?;
        let source = include_str!("../../../roster.config.example.yml")
            .replace("profile: \"\"", "profile: ollama")
            .replace("model: \"\"", "model: fixture-model");
        let file = private.join("config.yml");
        files::atomic_write_file(&file, &Text::from(source.as_str()))?;
        session.config = crate::config::read(&file)?.as_value().clone();
        let url = session
            .config
            .get("llm")
            .and_then(|llm| llm.get("base_url"))
            .cloned();
        for args in [
            "propose start.sync offline",
            "propose start.base current",
            "propose seat.scope_expansion 0",
            "propose seat.evidence_workspace true",
            "propose llm.context_max 65536",
            "propose notify all",
        ] {
            session
                .review_setting(args, ProposalSource::Model, |_, _, card| {
                    assert!(card.contains("Model proposal"));
                    assert_eq!(card.contains("config.yml"), !args.contains("notify"));
                    Ok(())
                })
                .await?;
        }
        let loaded = session.load_delivery_config(&session.cwd, &session.environment)?;
        let saved = loaded.config.as_value();
        let llm = saved.get("llm").ok_or("missing model")?;
        assert_eq!(llm.get("base_url"), url.as_ref());
        assert!(domain::is_text(llm.get("profile"), "ollama"));
        assert_eq!(llm.get("context_max"), Some(&Value::Number(65536.0)));
        assert_eq!(session.display.get("contextMax"), llm.get("context_max"));
        assert_eq!(
            saved.get("seat").and_then(|s| s.get("scope_expansion")),
            Some(&Value::Number(0.0))
        );
        assert_eq!(
            saved.get("seat").and_then(|s| s.get("evidence_workspace")),
            Some(&Value::Boolean(true))
        );
        assert!(domain::is_text(
            saved.get("start").and_then(|s| s.get("sync")),
            "offline"
        ));
        assert!(domain::is_text(
            saved.get("start").and_then(|s| s.get("base")),
            "current"
        ));
        assert_eq!(session.notify.label(), "all");
        let previous = fs::read(&file)?;
        domain::put(
            &mut session.environment,
            "ROSTER_START_SYNC",
            Value::string("fetch"),
        )?;
        for args in [
            "propose start.sync offline",
            "propose start.base other",
            "propose seat.scope_expansion 17",
            "propose seat.evidence_workspace yes",
            "propose llm.context_max -1",
            "propose notify test",
            "propose reviewer.required false",
            "propose publish.enabled true",
        ] {
            let mut prompted = false;
            let result = session
                .review_setting(args, ProposalSource::Model, |_, _, _| {
                    prompted = true;
                    Ok(())
                })
                .await;
            assert!(result.is_err() && !prompted, "{args}");
        }
        assert_eq!(fs::read(&file)?, previous);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fleet_limits_require_verification_and_preserve_binding_and_concurrent_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let private = root.join("home").join(".roster");
        files::create_private_directories(&private)?;
        let file = private.join("fleet.yml");
        files::atomic_write_file(&file, &Text::from(FLEET))?;
        domain::put(
            &mut session.environment,
            "ROSTER_REQUIRE_PASSKEY",
            Value::string("true"),
        )?;
        let change = "propose fleet.concurrency local-gpu:4";
        let blocked = session.propose_setting(change, ProposalSource::Model).await;
        assert!(blocked.is_err_and(|error| error.message.contains("/passkey verify")));
        session.passkey_verified = true;
        for args in [
            "propose fleet.concurrency local-gpu:0",
            "propose fleet.request_timeout_ms local-gpu:2147483648",
            "propose fleet.context_max absent:123",
            "propose fleet.api_key_env local-gpu:OTHER",
        ] {
            let mut prompted = false;
            let result = session
                .review_setting(args, ProposalSource::Model, |_, _, _| {
                    prompted = true;
                    Ok(())
                })
                .await;
            assert!(result.is_err() && !prompted, "{args}");
        }
        let newer = FLEET.replace("concurrency: 2", "concurrency: 3");
        let stale = session
            .review_setting(change, ProposalSource::Operator, |_, _, card| {
                assert!(card.contains("from local-gpu:2 to local-gpu:4"));
                files::atomic_write_file(&file, &Text::from(newer.as_str()))?;
                Ok(())
            })
            .await;
        assert!(stale.is_err());
        assert_eq!(fs::read_to_string(&file)?, newer);
        for args in [
            change,
            "propose fleet.context_max local-gpu:65536",
            "propose fleet.request_timeout_ms local-gpu:90000",
        ] {
            session
                .review_setting(args, ProposalSource::Model, |_, _, card| {
                    assert!(card.contains("fleet.yml") && !card.contains("BOUND_CREDENTIAL"));
                    Ok(())
                })
                .await?;
        }
        assert!(session.fleet_profile_id.is_none());
        let profile = session.session_profile("local-gpu")?;
        assert!(domain::is_text(
            profile.as_value().get("api_key_env"),
            "BOUND_CREDENTIAL"
        ));
        assert!(domain::is_text(
            profile.as_value().get("base_url"),
            "https://source.example.invalid:8443/private-path/v1"
        ));
        session.use_session_profile(&profile)?;
        for (field, value) in [
            ("concurrency", 4.0),
            ("context_max", 65536.0),
            ("request_timeout_ms", 90000.0),
        ] {
            let detail = json(
                session
                    .dispatch_line(&format!("/settings explain fleet.{field} --json"))
                    .await?,
            )?;
            assert_eq!(detail.get("value"), Some(&Value::Number(value)));
            assert_eq!(
                detail.get("permissionRequired"),
                Some(&Value::Boolean(true))
            );
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_proposal_applies_one_typed_change_without_persisting_session_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let private = root.join("home").join(".roster");
        files::create_private_directories(&private)?;
        files::atomic_write_file(&private.join("fleet.yml"), &Text::from(FLEET))?;
        let list = output(session.dispatch_line("/fleet list").await?)?;
        assert!(list.contains("hardware DGX Spark | concurrency 2"));
        assert!(!list.contains("private-path"));
        assert!(!list.contains("BOUND_CREDENTIAL"));
        domain::put(&mut session.display, "outputTokens", Value::Number(123.0))?;
        domain::put(
            &mut session.display,
            "lastFinishReason",
            Value::string("stop"),
        )?;
        session
            .review_setting(
                "propose model team/first",
                ProposalSource::Operator,
                |_, action, card| {
                    assert_eq!(action.target, "settings:model");
                    assert!(card.contains("Operator proposal"));
                    Ok(())
                },
            )
            .await?;
        assert_eq!(
            session.display.get("model"),
            Some(&Value::string("team/first"))
        );
        assert_eq!(session.display.get("outputTokens"), Some(&Value::Null));
        assert_eq!(session.display.get("lastFinishReason"), Some(&Value::Null));
        let delivery = session.load_delivery_config(&session.cwd, &session.environment)?;
        assert!(domain::is_text(
            delivery
                .config
                .as_value()
                .get("llm")
                .and_then(|llm| llm.get("model")),
            "team/first"
        ));
        let mut changed = session.environment.clone();
        domain::put(
            &mut changed,
            "ROSTER_LLM_BASE_URL",
            Value::string("https://another.invalid/v1"),
        )?;
        assert!(
            session
                .load_delivery_config(&session.cwd, &changed)
                .is_err_and(|error| error.message.contains("pinned model source changed"))
        );
        let measured = Value::object(vec![
            ("model", Value::string("team/first")),
            ("output", Value::Number(42.0)),
        ]);
        session.last_measured_seat = Some(measured.clone());
        session.dispatch_line("/route on").await?;
        let output = session
            .review_setting(
                "propose profile local-gpu",
                ProposalSource::Model,
                |session, action, card| {
                    assert!(session.fleet_profile_id.is_none());
                    assert_eq!(action, Action::new(Kind::Tool, "settings:profile"));
                    for term in [
                        "Model proposal",
                        "local-gpu",
                        "source.example.invalid:8443",
                        "team/deepseek-v4",
                        "DGX Spark",
                        "Session only",
                    ] {
                        assert!(card.contains(term), "{term}");
                    }
                    for term in ["private-path", "BOUND_CREDENTIAL", "private-example"] {
                        assert!(!card.contains(term));
                    }
                    Ok(())
                },
            )
            .await?;
        assert!(output.contains("Approved once: profile = local-gpu."));
        assert_eq!(session.last_measured_seat, Some(measured));
        assert!(!private.join("config.yml").exists());
        for (command, field) in [
            ("propose statusbar off", "statusbar"),
            ("propose verbosity quiet", "verbosity"),
            ("propose effort x", "effort"),
            ("propose seat.context_chars 18432", "context_budget"),
            ("propose openshell.enabled true", "openshell.enabled"),
        ] {
            session
                .review_setting(command, ProposalSource::Model, |_, action, card| {
                    assert_eq!(action.target, format!("settings:{field}"));
                    assert_eq!(
                        card.contains("config.yml"),
                        !matches!(field, "statusbar" | "verbosity")
                    );
                    Ok(())
                })
                .await?;
        }
        let current = json(session.dispatch_line("/settings --json").await?)?;
        assert_eq!(current.get("profile"), Some(&Value::string("local-gpu")));
        assert_eq!(current.get("hardware"), Some(&Value::string("DGX Spark")));
        assert_eq!(
            current.get("host"),
            Some(&Value::string("source.example.invalid:8443"))
        );
        assert_eq!(
            current.get("model"),
            Some(&Value::string("team/deepseek-v4"))
        );
        assert_eq!(current.get("statusbar"), Some(&Value::Boolean(false)));
        assert_eq!(current.get("verbosity"), Some(&Value::string("quiet")));
        assert_eq!(current.get("effort"), Some(&Value::string("x")));
        assert_eq!(current.get("contextBudget"), Some(&Value::Number(18432.0)));
        assert_eq!(current.get("openshell"), Some(&Value::Boolean(true)));
        assert_eq!(session.auto_route_mode, "off");
        assert!(!session.route_next);
        let delivery = session.load_delivery_config(&session.cwd, &session.environment)?;
        assert!(domain::is_text(
            delivery
                .config
                .as_value()
                .get("llm")
                .and_then(|llm| llm.get("model")),
            "team/deepseek-v4"
        ));
        let saved = crate::config::read(&private.join("config.yml"))?;
        let saved = saved.as_value();
        assert_eq!(
            saved.get("seat").and_then(|s| s.get("context_chars")),
            current.get("contextBudget")
        );
        assert_eq!(
            saved.get("llm").and_then(|s| s.get("effort")),
            current.get("effort")
        );
        assert!(!saved.json().contains("source.example.invalid"));
        assert!(!saved.json().contains("team/deepseek-v4"));
        assert!(
            session
                .dispatch_line("/settings propose model other")
                .await
                .is_err()
        );
        assert_eq!(session.effective_settings()?, current);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fleet_source_uses_only_its_bound_key_and_requires_fresh_consent()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let private = root.join("home").join(".roster");
        files::create_private_directories(&private)?;
        let fleet = private.join("fleet.yml");
        let unbound = FLEET.replace("    api_key_env: BOUND_CREDENTIAL\n", "");
        files::atomic_write_file(&fleet, &Text::from(unbound.as_str()))?;
        domain::put(
            &mut session.environment,
            "ROSTER_API_KEY",
            Value::string("fixture-other-source"),
        )?;
        let error = session
            .dispatch_line("/fleet use local-gpu")
            .await
            .err()
            .ok_or("missing source binding accepted")?;
        assert!(
            error.message.contains("cannot inherit"),
            "{}",
            error.message
        );
        files::atomic_write_file(&fleet, &Text::from(FLEET))?;
        session.handle_permissions_command("deny Tool(settings:profile) --scope session")?;
        session.handle_permissions_command("deny Tool(fleet:probe) --scope session")?;
        for command in [
            "/fleet use local-gpu",
            "/fleet probe local-gpu",
            "/remediate tests/example.rs",
        ] {
            assert!(
                session
                    .dispatch_line(command)
                    .await
                    .is_err_and(|error| error.name == "PermissionDenied")
            );
        }
        assert!(session.fleet_profile_id.is_none());
        session.save_session_secret("BOUND_CREDENTIAL", "fixture-model-credential")?;
        let profile = session.session_profile("local-gpu")?;
        let next = crate::fleet::with_profile(&session.config, profile.as_value())?;
        let mut unbound = profile.as_value().clone();
        domain::remove(&mut unbound, "api_key_env")?;
        assert!(
            crate::fleet::check_profile_binding(&next, &unbound, &session.environment)
                .is_err_and(|error| error.message.contains("cannot inherit"))
        );
        crate::fleet::check_profile_binding(&next, profile.as_value(), &session.environment)?;
        let credentials = session.llm_credentials(next.get("llm"), None)?;
        assert_eq!(credentials.environment, Some(Value::object(Vec::new())));
        assert_eq!(
            credentials.vault_entries,
            Some(Value::object(vec![(
                "BOUND_CREDENTIAL",
                Value::string("fixture-model-credential")
            )]))
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn assistance_keeps_private_requests_out_of_history_and_validates_limits_and_hardware()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let private = root.join("home").join(".roster");
        files::create_private_directories(&private)?;
        files::atomic_write_file(&private.join("fleet.yml"), &Text::from(FLEET))?;
        assert!(output(session.dispatch_line("/settings assist").await?)?.contains("offline"));
        assert!(
            session
                .dispatch_line("/settings assist set private-example")
                .await
                .is_err()
        );
        assert!(
            session
                .history
                .lines()
                .iter()
                .all(|line| !line.contains("private-example"))
        );
        for proposal in [
            "propose seat.max_attempts 17",
            "propose planner.turn_budget 0",
            "propose llm.max_requests 10001",
            "propose hardware local-gpu:unknown",
        ] {
            let mut prompted = false;
            let result = session
                .review_setting(proposal, ProposalSource::Model, |_, _, _| {
                    prompted = true;
                    Ok(())
                })
                .await;
            assert!(result.is_err() && !prompted, "{proposal}");
        }
        session
            .review_setting(
                "propose seat.max_attempts 4",
                ProposalSource::Model,
                |_, _, card| {
                    assert!(card.contains("seat.max_attempts") && card.contains("config.yml"));
                    Ok(())
                },
            )
            .await?;
        let detail = json(
            session
                .dispatch_line("/settings explain seat.max_attempts --json")
                .await?,
        )?;
        assert_eq!(detail.get("value"), Some(&Value::Number(4.0)));
        session
            .review_setting(
                "propose hardware local-gpu:rtx-3090-24gb",
                ProposalSource::Model,
                |_, _, card| {
                    assert!(card.contains("DGX Spark") && card.contains("fleet.yml"));
                    Ok(())
                },
            )
            .await?;
        let list = output(session.dispatch_line("/fleet list").await?)?;
        assert!(list.contains("rtx-3090-24gb") && list.contains("source.example.invalid"));
        assert!(session.fleet_profile_id.is_none());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_proposal_refuses_unsafe_values_before_approval_and_does_not_bypass_denials()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let before = session.effective_settings()?;
        let mut requested = false;
        for args in [
            "propose model private-example",
            "propose model team/key.pem",
            "propose model https://example.invalid",
            "propose profile absent",
            "propose model x --save",
            "propose statusbar on; /model x",
            "propose effort x\n/quit",
            "propose context.budget 9007199254740992",
            "propose debug maybe",
            "propose llm.api_key_env private-example",
            "propose llm.base_url https://example.invalid",
            "propose permissions.mode accept-edits",
            "propose openshell.runtime_path tool.exe",
            "propose openshell.gateway_url https://example.invalid",
            "propose agent-policy.yml allow",
        ] {
            let error = session
                .review_setting(args, ProposalSource::Model, |_, _, _| {
                    requested = true;
                    Ok(())
                })
                .await
                .err()
                .ok_or("unsafe proposal accepted")?;
            assert!(!error.message.contains("private-example"));
            assert!(!error.message.contains("key.pem"));
        }
        assert!(!requested);
        session.handle_permissions_command("allow Tool(settings:statusbar) --scope session")?;
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            let result = session
                .propose_setting("propose statusbar off", ProposalSource::Model)
                .await;
            assert!(result.is_err_and(|error| error.message.contains("interactive terminal")));
            assert_eq!(session.effective_settings()?, before);
        }
        session.handle_permissions_command("deny Tool(settings:statusbar) --scope session")?;
        let error = session
            .dispatch_line("/settings propose statusbar off")
            .await
            .err()
            .ok_or("deny rule bypassed")?;
        assert_eq!(error.name, "PermissionDenied");
        assert_eq!(session.effective_settings()?, before);
        assert!(
            !root
                .join("home")
                .join(".roster")
                .join("config.yml")
                .exists()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_proposal_rechecks_profile_and_cancellation_after_approval()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let private = root.join("home").join(".roster");
        files::create_private_directories(&private)?;
        let fleet = private.join("fleet.yml");
        files::atomic_write_file(&fleet, &Text::from(FLEET))?;
        let before = session.config.clone();
        let changed = session
            .review_setting(
                "propose profile local-gpu",
                ProposalSource::Model,
                |_, _, _| {
                    let updated = FLEET.replace("private-path", "different-path");
                    files::atomic_write_file(&fleet, &Text::from(updated.as_str()))?;
                    Ok(())
                },
            )
            .await;
        assert!(changed.is_err_and(|error| error.message.contains("changed during approval")));
        let config = private.join("config.yml");
        let concurrent = crate::config::format(crate::config::defaults()?.as_value())?;
        let changed = session
            .review_setting(
                "propose seat.max_attempts 4",
                ProposalSource::Model,
                |_, _, _| {
                    files::atomic_write_file(&config, &concurrent)?;
                    Ok(())
                },
            )
            .await;
        assert!(changed.is_err_and(|error| error.message.contains("changed during setup")));
        assert_eq!(fs::read_to_string(&config)?, concurrent.to_utf8()?);
        assert_eq!(session.config, before);
        fs::remove_file(config)?;
        let cancelled = session
            .review_setting(
                "propose effort l",
                ProposalSource::Model,
                |session, _, _| {
                    session
                        .cancellation
                        .cancel(crate::cancel::Reason::Cancelled)?;
                    Ok(())
                },
            )
            .await;
        assert!(cancelled.is_err());
        assert_eq!(session.config, before);
        assert!(session.fleet_profile_id.is_none());
        assert!(!private.join("config.yml").exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_explain_reports_effective_values_and_dedicated_scopes()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        session.dispatch_line("/model served-model").await?;
        session.dispatch_line("/effort x").await?;
        session.dispatch_line("/statusbar off").await?;
        session.dispatch_line("/verbosity quiet").await?;
        session.dispatch_line("/permissions mode read-only").await?;
        session.dispatch_line("/queue first").await?;
        session.dispatch_line("/queue pause").await?;
        session.dispatch_line("/steer note").await?;
        session.fleet_profile_id = Some("spark-test".to_owned());
        let mut llm = session.config.get("llm").cloned().ok_or("missing LLM")?;
        domain::put(
            &mut llm,
            "base_url",
            Value::string("https://example.test:8443/v1"),
        )?;
        domain::put(&mut session.config, "llm", llm)?;
        let grouped = json(session.dispatch_line("/settings --json").await?)?;
        for key in [
            "model",
            "profile",
            "host",
            "effort",
            "contextBudget",
            "statusbar",
            "notify",
            "debug",
            "verbosity",
            "permissionMode",
            "openshell",
            "queue",
            "steering",
        ] {
            let detail = json(
                session
                    .dispatch_line(&format!("/settings explain {key} --json"))
                    .await?,
            )?;
            assert_eq!(detail.get("key"), Some(&Value::string(key)));
            assert_eq!(detail.get("canonicalKey"), Some(&Value::string(key)));
            assert_eq!(detail.get("value"), grouped.get(key), "{key}");
            assert!(detail.get("scope").is_some());
            assert_eq!(
                detail.get("permissionRequired"),
                Some(&Value::Boolean(matches!(
                    key,
                    "openshell" | "profile" | "host"
                )))
            );
        }
        assert_eq!(
            grouped.get("host"),
            Some(&Value::string("example.test:8443"))
        );
        let model = json(
            session
                .dispatch_line("/settings explain llm.model --json")
                .await?,
        )?;
        assert_eq!(model.get("key"), Some(&Value::string("llm.model")));
        assert_eq!(model.get("canonicalKey"), Some(&Value::string("model")));
        assert_eq!(model.get("value"), Some(&Value::string("served-model")));
        assert_eq!(
            model.get("scope"),
            Some(&Value::string("session; private config with --save"))
        );
        assert_eq!(
            model.get("setter"),
            Some(&Value::string("/model ID|clear [--save]"))
        );
        assert!(
            model
                .get("note")
                .and_then(Value::as_string)
                .is_some_and(|value| {
                    value
                        .to_utf8()
                        .is_ok_and(|value| value.contains("ROSTER_LLM_MODEL"))
                })
        );
        let host = json(
            session
                .dispatch_line("/settings explain llm.base_url --json")
                .await?,
        )?;
        assert_eq!(host.get("value"), grouped.get("host"));
        assert!(
            host.get("note")
                .and_then(Value::as_string)
                .is_some_and(|value| {
                    value
                        .to_utf8()
                        .is_ok_and(|value| value.contains("ROSTER_LLM_BASE_URL"))
                })
        );
        let profile = json(
            session
                .dispatch_line("/settings explain profile --json")
                .await?,
        )?;
        assert_eq!(profile.get("value"), Some(&Value::string("spark-test")));
        assert_eq!(profile.get("setter"), Some(&Value::string("/fleet use ID")));
        let context = json(
            session
                .dispatch_line("/settings explain seat.context_chars --json")
                .await?,
        )?;
        assert_eq!(
            context.get("canonicalKey"),
            Some(&Value::string("contextBudget"))
        );
        assert_eq!(context.get("value"), Some(&Value::Number(200000.0)));
        assert_eq!(
            context.get("setter"),
            Some(&Value::string("/settings set context.budget VALUE"))
        );
        assert_eq!(context.get("type"), Some(&Value::string("integer")));
        assert_eq!(
            context.get("permission"),
            Some(&Value::string("none for this setting"))
        );
        let count = json(
            session
                .dispatch_line("/settings explain queue.count --json")
                .await?,
        )?;
        assert_eq!(count.get("value"), Some(&Value::Number(1.0)));
        assert_eq!(count.get("setter"), Some(&Value::Null));
        let paused = json(
            session
                .dispatch_line("/settings explain queue.paused --json")
                .await?,
        )?;
        assert_eq!(paused.get("value"), Some(&Value::Boolean(true)));
        assert_eq!(
            paused.get("setter"),
            Some(&Value::string("/queue pause|resume"))
        );
        let text = output(session.dispatch_line("/settings explain effort").await?)?;
        assert!(text.contains("Setting: effort\nEffective value: x\n"));
        assert!(text.contains("Canonical key: effort\nType: string\n"));
        assert!(text.contains("Scope: session via /effort; private config via /settings set"));
        assert!(
            text.contains("Dedicated setter: /effort l|m|h|x|none; /settings set effort VALUE")
        );
        assert!(text.contains("Permission: none for this setting"));
        assert!(text.contains("Permission required: no"));
        let grouped = output(session.dispatch_line("/settings").await?)?;
        assert!(grouped.contains("Use /settings explain KEY [--json]"));
        assert!(
            !root
                .join("project")
                .join(".roster")
                .join("config.yml")
                .exists()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_explain_is_a_bounded_read_only_model_proposal()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let before = session.config.clone();
        for key in [
            "model",
            "llm.model",
            "llm.profile",
            "llm.base_url",
            "llm.effort",
            "context",
            "context-budget",
            "context_budget",
            "context.budget",
            "context_chars",
            "seat.context_chars",
            "statusbar",
            "notify",
            "debug",
            "verbosity",
            "permissionMode",
            "permission_mode",
            "permissions.mode",
            "openshell",
            "openshell.enabled",
            "openshell_enabled",
            "openshell.runtime_path",
            "openshell.prover_path",
            "openshell.gateway_url",
            "openshell.sandbox_image",
            "queue",
            "queue.count",
            "queue.paused",
            "steering",
        ] {
            let command = format!("/settings explain {key} --json");
            assert!(model_read_only_command(&command), "{command}");
            let detail = json(session.dispatch_line(&command).await?)?;
            assert_eq!(detail.get("key"), Some(&Value::string(key)));
        }
        for command in [
            "/settings explain",
            "/settings explain --json",
            "/settings explain effort --json extra",
            "/settings explain effort --json --json",
            "/settings explain llm.api_key_env",
            "/settings explain GITHUB_APP_PRIVATE_KEY_PATH",
            "/settings explain agent-policy.yml",
            "/settings explain openshell.policy",
            "/settings explain private-example",
            "/settings explain missing",
        ] {
            assert!(!model_read_only_command(command), "{command}");
            let error = session
                .dispatch_line(command)
                .await
                .err()
                .ok_or("unsafe explanation accepted")?;
            assert_eq!(error.name, "TypeError");
            assert!(!error.message.contains("private-example"));
            assert!(!error.message.contains("GITHUB_APP_PRIVATE_KEY_PATH"));
        }
        for command in [
            "/settings set effort h",
            "/settings set openshell.enabled true",
            "/model served-model --save",
            "/fleet use spark-test",
            "/identity setup",
            "/vault set API_KEY",
            "/permissions auto",
            "/settings explain effort\n/status",
            "/settings explain\teffort",
            "/settings explain effort; /status",
        ] {
            assert!(!model_read_only_command(command), "{command}");
        }
        assert!(model_read_only_command("/settings path"));
        let translated = parse_natural_language_translation_json(
            r#"{"intent":"command","command":"/settings explain openshell.enabled --json"}"#,
            "explain OpenShell",
            false,
            &[],
        );
        assert!(
            matches!(translated, Some(NaturalLanguageTranslation::ShellCommand { command, .. }) if model_read_only_command(&command))
        );
        assert_eq!(session.config, before);
        assert!(session.pending_permission.is_none());
        assert!(
            !root
                .join("project")
                .join(".roster")
                .join("config.yml")
                .exists()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_explain_openshell_reports_permission_without_exposing_protected_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let initial = json(
            session
                .dispatch_line("/settings explain openshell.runtime_path --json")
                .await?,
        )?;
        assert_eq!(initial.get("value"), Some(&Value::Null));
        assert_eq!(
            initial.get("permissionRequired"),
            Some(&Value::Boolean(true))
        );
        assert!(
            initial
                .get("permission")
                .and_then(Value::as_string)
                .is_some_and(|value| value
                    .to_utf8()
                    .is_ok_and(|value| value.contains("scoped Tool approval")))
        );
        domain::put(
            &mut session.config,
            "openshell",
            Value::object(vec![
                ("enabled", Value::Boolean(true)),
                ("runtime_path", Value::string(r"C:\tools\openshell.exe")),
                ("prover_path", Value::string(r"D:\keys\private.PEM")),
                (
                    "gateway_url",
                    Value::string("https://user:private-example@host.test/v1"),
                ),
                (
                    "sandbox_image",
                    Value::string("registry.example/team/runner:1"),
                ),
            ]),
        )?;
        let before = session.config.clone();
        for (key, expected) in [
            ("openshell", Some(Value::Boolean(true))),
            ("openshell.enabled", Some(Value::Boolean(true))),
            (
                "openshell.runtime_path",
                Some(Value::string(r"C:\tools\openshell.exe")),
            ),
            (
                "openshell.prover_path",
                Some(Value::string("[redacted PEM path]")),
            ),
            (
                "openshell.gateway_url",
                Some(Value::string("[redacted URL]")),
            ),
            (
                "openshell.sandbox_image",
                Some(Value::string("registry.example/team/runner:1")),
            ),
        ] {
            let detail = json(
                session
                    .dispatch_line(&format!("/settings explain {key} --json"))
                    .await?,
            )?;
            assert_eq!(detail.get("value"), expected.as_ref(), "{key}");
            assert_eq!(
                detail.get("permissionRequired"),
                Some(&Value::Boolean(true))
            );
            assert!(
                detail
                    .get("setter")
                    .and_then(Value::as_string)
                    .is_some_and(|value| value
                        .to_utf8()
                        .is_ok_and(|value| value.contains("/settings set openshell.")))
            );
            assert!(
                detail
                    .get("note")
                    .and_then(Value::as_string)
                    .is_some_and(|value| value
                        .to_utf8()
                        .is_ok_and(|value| value.contains("does not prove containment")))
            );
        }
        assert_eq!(session.config, before);
        let text = output(
            session
                .dispatch_line("/settings explain openshell.prover_path")
                .await?,
        )?;
        assert!(text.contains("[redacted PEM path]"));
        assert!(text.contains("Permission required: yes"));
        assert!(!text.contains("private.PEM"));
        let mut openshell = session
            .config
            .get("openshell")
            .cloned()
            .ok_or("missing OpenShell")?;
        domain::put(
            &mut openshell,
            "runtime_path",
            Value::string("D:\\private-example\\runner"),
        )?;
        domain::put(
            &mut openshell,
            "gateway_url",
            Value::string("https://host.test/v1?token=private-example"),
        )?;
        domain::put(
            &mut openshell,
            "sandbox_image",
            Value::string("-----BEGIN PRIVATE KEY-----"),
        )?;
        domain::put(&mut session.config, "openshell", openshell)?;
        let before = session.config.clone();
        for (key, expected) in [
            ("openshell.runtime_path", "D:\\[redacted]\\runner"),
            ("openshell.gateway_url", "[redacted URL]"),
            ("openshell.sandbox_image", "[REDACTED:PRIVATE_KEY]"),
        ] {
            let detail = json(
                session
                    .dispatch_line(&format!("/settings explain {key} --json"))
                    .await?,
            )?;
            assert_eq!(detail.get("value"), Some(&Value::string(expected)));
            assert!(!detail.json().contains("private-example"));
        }
        assert!(session.pending_permission.is_none());
        assert_eq!(session.config, before);
        assert!(
            !root
                .join("project")
                .join(".roster")
                .join("config.yml")
                .exists()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
