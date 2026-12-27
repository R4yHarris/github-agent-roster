use crate::json::Value;
use crate::shell::board::resolve_gh_token_for_owner;
use crate::shell::configuration::{SettingKey, settings_explain_args};
use crate::shell::environment::ensure_delivery_tool_env;
use crate::shell::{
    ConfigSettingValue, ShellAction, ShellSession, clean_display, config_setting,
    private_config_path, public_config, set_config_value,
};
use crate::text::Text;
use crate::update::run_self_update;
use crate::{Error, arguments, domain};
use std::path::Path;

impl ShellSession {
    pub(super) async fn command_settings(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args == "path" || raw_args.starts_with("set ") {
            return self.command_config(raw_args).await;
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
                "Use /settings [status|path|explain KEY|set KEY VALUE] [--json].",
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
        let effort = clean_display(effective.get("effort"), "-");
        let context = effective
            .get("contextBudget")
            .and_then(|value| domain::safe_integer(Some(value)))
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let statusbar = effective.get("statusbar") == Some(&Value::Boolean(true));
        let debug = effective.get("debug") == Some(&Value::Boolean(true));
        let verbosity = clean_display(effective.get("verbosity"), "-");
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
            "Settings (effective session values)\nModel: {model} | Profile: {profile} | Host: {host}\nEffort: {effort} | Context budget: {context} characters\nStatus bar: {} | Debug: {} | Verbosity: {verbosity}\nPermission mode: {permission_mode} | OpenShell: {} (readiness is separate)\nQueue: {count}/16 ({}) | Steering: {steering} pending\nUse /settings explain KEY [--json] or /settings set KEY VALUE for safe fields; /model --save, /fleet, /permissions, /identity and /vault are dedicated controls.\n",
            if statusbar { "on" } else { "off" },
            if debug { "on" } else { "off" },
            if openshell { "enabled" } else { "disabled" },
            if paused { "paused" } else { "ready" },
        );
        Ok(ShellAction::Continue(self.redact_text(&out)?))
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
            ("effort", Value::string(&effort)),
            (
                "contextBudget",
                context.map_or(Value::Null, |value| Value::Number(value as f64)),
            ),
            ("statusbar", Value::Boolean(self.statusbar)),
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

    pub(super) fn command_update(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() && raw_args != "--check" {
            return Err(Error::type_error("Use /update [--check]."));
        }
        let out = run_self_update(&self.installation, &self.environment, raw_args == "--check")?;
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
            let path = private_config_path(&self.installation, &self.cwd)?;
            return Ok(ShellAction::Continue(format!("{}\n", path.display())));
        }
        if words.len() != 3 || words[0] != "set" {
            return Err(Error::type_error(
                "Use /config, /config path, or /config set KEY VALUE.",
            ));
        }
        let api_key_env = self.api_key_env();
        let setting = config_setting(
            &words[1],
            &words[2],
            Some(&self.environment),
            api_key_env.as_deref(),
        )?;
        if setting.field.starts_with("openshell.") {
            self.approve_action(
                crate::shell::permissions::policy::Action::new(
                    crate::shell::permissions::policy::Kind::Tool,
                    format!("settings:{}", setting.field),
                ),
                &format!(
                    "Change OpenShell setting {} to {}.",
                    setting.field, words[2]
                ),
            )?;
        }
        match setting.field {
            "statusbar" => {
                self.statusbar = setting.value == ConfigSettingValue::Boolean(true);
            }
            "debug" => {
                self.debug
                    .set_enabled(setting.value == ConfigSettingValue::Boolean(true))?;
            }
            "effort"
            | "context_budget"
            | "openshell.runtime_path"
            | "openshell.prover_path"
            | "openshell.gateway_url"
            | "openshell.sandbox_image" => {
                let ConfigSettingValue::Text(val_str) = setting.value else {
                    return Err(Error::type_error("Config setting must be text"));
                };
                let source = crate::cancel::CancellationSource::default();
                let saved = set_config_value(
                    &self.installation,
                    &self.cwd,
                    setting.field,
                    &val_str,
                    Some(&source.token()),
                )
                .await?;
                self.config = saved;
                self.sync_model_display();
            }
            "openshell.enabled" => {
                let ConfigSettingValue::Boolean(flag_val) = setting.value else {
                    return Err(Error::type_error("Config setting must be boolean"));
                };
                let source = crate::cancel::CancellationSource::default();
                let saved = set_config_value(
                    &self.installation,
                    &self.cwd,
                    setting.field,
                    if flag_val { "true" } else { "false" },
                    Some(&source.token()),
                )
                .await?;
                self.config = saved;
            }
            _ => {}
        }
        let suffix = if matches!(setting.field, "statusbar" | "debug") {
            " for this process"
        } else {
            ""
        };
        Ok(ShellAction::Continue(format!(
            "Config {} set{suffix}.\n",
            setting.field
        )))
    }

    pub(super) fn command_vault(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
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
                self.pending_secret = Some(name.to_owned());
                return Ok(ShellAction::PromptSecret(
                    "Secret (input hidden): ".to_owned(),
                ));
            }
        }
        Err(Error::type_error(
            "Use /vault [list], /vault get NAME, or /vault set NAME.",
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
                let gh_tok = resolve_gh_token_for_owner(None);
                let gh_status = if gh_tok.is_some() {
                    "authenticated (token resolved)"
                } else {
                    "unauthenticated (run `gh auth login --scopes repo,project,read:project` or `/auth token GH_TOKEN`)"
                };
                let app_id = crate::config::environment_value(&self.environment, "GITHUB_APP_ID")
                    .ok()
                    .flatten()
                    .and_then(|t| t.to_utf8().ok())
                    .or_else(|| std::env::var("GITHUB_APP_ID").ok())
                    .unwrap_or_default();
                let key_path = crate::config::environment_value(
                    &self.environment,
                    "GITHUB_APP_PRIVATE_KEY_PATH",
                )
                .ok()
                .flatten()
                .and_then(|t| t.to_utf8().ok())
                .or_else(|| std::env::var("GITHUB_APP_PRIVATE_KEY_PATH").ok())
                .unwrap_or_default();
                let app_status = if !app_id.is_empty() && Path::new(&key_path).is_file() {
                    format!("configured (App ID {app_id}, key file present)")
                } else if !app_id.is_empty() {
                    format!("incomplete (App ID {app_id}, private key path missing)")
                } else {
                    "not configured in current environment".to_owned()
                };
                let api_key_name = self
                    .api_key_env()
                    .unwrap_or_else(|| "ROSTER_API_KEY".to_owned());
                let has_vault_key = crate::vault::FileVault::from_environment(&self.environment)
                    .ok()
                    .and_then(|v| v.get(&api_key_name).ok().flatten())
                    .is_some();
                let has_env_key =
                    crate::config::environment_value(&self.environment, &api_key_name)
                        .ok()
                        .flatten()
                        .is_some();
                let llm_key_status = if has_vault_key {
                    format!("{api_key_name} (stored in encrypted vault)")
                } else if has_env_key {
                    format!("{api_key_name} (present in environment)")
                } else {
                    format!("{api_key_name} (unset; use `/auth token {api_key_name}`)")
                };
                Ok(format!(
                    "Authentication & Credential Status:\n- GitHub CLI (gh): {gh_status}\n- GitHub App Publisher: {app_status}\n- Active LLM Credential: {llm_key_status}\n"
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
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("settings-explain-{}", files::nonce()?));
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
                Some(&Value::Boolean(key == "openshell"))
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
