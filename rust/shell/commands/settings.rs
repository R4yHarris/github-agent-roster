use crate::json::Value;
use crate::shell::board::resolve_gh_token_for_owner;
use crate::shell::environment::ensure_delivery_tool_env;
use crate::shell::{
    ConfigSettingValue, ShellAction, ShellSession, clean_display, config_setting,
    private_config_path, public_config, set_config_value,
};
use crate::text::Text;
use crate::update::run_self_update;
use crate::{Error, arguments};
use std::path::Path;

impl ShellSession {
    pub(super) async fn command_settings(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args == "path" || raw_args.starts_with("set ") {
            return self.command_config(raw_args).await;
        }
        if !matches!(raw_args, "" | "status" | "--json" | "status --json") {
            return Err(Error::type_error(
                "Use /settings [status|path|set KEY VALUE] [--json].",
            ));
        }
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
        if raw_args.contains("--json") {
            let value = Value::object(vec![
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
            ]);
            return Ok(ShellAction::Continue(format!(
                "{}\n",
                self.redact_text(&value.json())?
            )));
        }
        let context = context.map_or_else(|| "-".to_owned(), |value| value.to_string());
        let out = format!(
            "Settings (effective session values)\nModel: {model} | Profile: {profile} | Host: {}\nEffort: {effort} | Context budget: {context} characters\nStatus bar: {} | Debug: {} | Verbosity: {}\nPermission mode: {} | OpenShell: {} (readiness is separate)\nQueue: {}/16 ({}) | Steering: {steering} pending\nUse /settings set KEY VALUE for safe fields; /model --save, /fleet, /permissions, /identity and /vault are dedicated controls.\n",
            self.host_str(),
            if self.statusbar { "on" } else { "off" },
            if self.debug.enabled() { "on" } else { "off" },
            self.verbosity.label(),
            self.permission_mode,
            if openshell { "enabled" } else { "disabled" },
            self.ask_queue.len(),
            if self.queue_paused { "paused" } else { "ready" },
        );
        Ok(ShellAction::Continue(self.redact_text(&out)?))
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
