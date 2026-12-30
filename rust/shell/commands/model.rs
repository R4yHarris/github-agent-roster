use crate::json::Value;
use crate::shell::configuration::{ProposalSource, endpoint_host, save_config_value};
use crate::shell::permissions::policy::{Action, Kind};
use crate::shell::{ShellAction, ShellSession, clean_display};
use crate::text::Text;
use crate::{Error, arguments, domain};

pub(super) fn public_label(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    value.len() <= 256
        && !lower.contains("://")
        && !lower.contains("..")
        && ![
            ".pem",
            ".key",
            ".pfx",
            ".env",
            "agent-policy",
            ".github/",
            "vendor/",
            "private_key",
            "api_key",
            "password",
            "secret",
            "github_pat_",
            "ghp_",
        ]
        .iter()
        .any(|part| lower.contains(part))
        && !lower.starts_with("sk-")
}

pub(super) fn hardware_label(source: &Value) -> String {
    let label = clean_display(source.get("hardware"), "-");
    if public_label(&label)
        && label.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.' | b'+' | b'(' | b')')
        })
    {
        label
    } else {
        "[redacted]".to_owned()
    }
}

impl ShellSession {
    pub(in crate::shell) fn refresh_model_selection(&mut self) -> Result<(), Error> {
        self.sync_model_display();
        for field in [
            "outputTokens",
            "cachedTokens",
            "lastFinishReason",
            "toolCount",
            "thinking",
            "maxTokens",
            "startedAt",
        ] {
            domain::put(&mut self.display, field, Value::Null)?;
        }
        Ok(())
    }

    pub(super) fn public_model_id(&self, model: &str) -> Result<String, Error> {
        let model = crate::fleet::actual_model(Some(&Value::string(model)))?.to_utf8()?;
        if model == "builtin-stub" {
            return Err(Error::type_error(
                "Use an actual served model ID, not builtin-stub.",
            ));
        }
        if self.redact_text(&model)? != model || !public_label(&model) {
            return Err(Error::type_error("Use a public model ID, not a secret."));
        }
        Ok(model)
    }

    pub(super) fn command_route(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !matches!(raw_args, "" | "status" | "on" | "off" | "auto") {
            return Err(Error::type_error("Use /route [on|off|auto|status]."));
        }
        if matches!(raw_args, "on" | "off" | "auto") {
            self.auto_route_mode = raw_args.to_owned();
            self.route_next = raw_args != "off";
        }
        let out = self.format_route_status()?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) async fn command_model(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            let model = self
                .config
                .get("llm")
                .and_then(|l| l.get("model"))
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(unset)".to_owned());
            let out = format!("Model: {model}\nHost: {}\n", self.host_str());
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        let parts = raw_args.split_whitespace().collect::<Vec<_>>();
        if parts.is_empty()
            || parts.len() > 2
            || parts[0].starts_with('-')
            || (parts.len() == 2 && parts[1] != "--save")
        {
            return Err(Error::type_error("Use /model [ID|clear] [--save]."));
        }
        let save = parts.len() == 2;
        let selected = if parts[0] == "clear" {
            String::new()
        } else {
            self.public_model_id(parts[0])?
        };
        if save {
            save_config_value(
                &self.private_settings_root()?,
                "model",
                &selected,
                Some(&self.cancellation.token()),
            )
            .await?;
        }
        let mut llm = self
            .config
            .get("llm")
            .cloned()
            .unwrap_or_else(|| Value::object(Vec::new()));
        domain::put(&mut llm, "model", Value::string(&selected))?;
        domain::put(&mut self.config, "llm", llm)?;
        self.route_next = selected.is_empty();
        if !selected.is_empty() {
            self.auto_route_mode = "off".to_owned();
        }
        self.refresh_model_selection()?;
        let label = if selected.is_empty() {
            "(unset)"
        } else {
            &selected
        };
        let out = format!("Model: {label}\nHost: {}\n", self.host_str());
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_effort(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() || raw_args == "status" {
            let eff = self
                .config
                .get("llm")
                .and_then(|l| l.get("effort"))
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_else(|| "h".to_owned());
            return Ok(ShellAction::Continue(format!("Effort: {eff}\n")));
        }
        if !matches!(raw_args, "l" | "m" | "h" | "x" | "none") {
            return Err(Error::type_error("Use /effort l|m|h|x|none|status."));
        }
        let mut llm = self
            .config
            .get("llm")
            .cloned()
            .unwrap_or_else(|| Value::object(Vec::new()));
        domain::put(&mut llm, "effort", Value::string(raw_args))?;
        domain::put(&mut llm, "effort_override", Value::string(raw_args))?;
        domain::put(&mut self.config, "llm", llm)?;
        self.refresh_model_selection()?;
        Ok(ShellAction::Continue(format!("Effort: {raw_args}\n")))
    }

    pub(super) fn command_provider(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /provider."));
        }
        let prof = self.fleet_profile_id.clone().unwrap_or_else(|| {
            self.config
                .get("llm")
                .and_then(|l| l.get("profile"))
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(custom)".to_owned())
        });
        let out = format!("Profile: {prof}\nHost: {}\n", self.host_str());
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn session_profile(&self, id: &str) -> Result<crate::fleet::Profile, Error> {
        let loaded = crate::fleet::load_with_env(
            &self.current_root(),
            Some(&self.installation),
            Some(&self.environment),
        )?;
        crate::fleet::get_profile(&loaded, &Value::string(id)).cloned()
    }

    pub(super) fn use_session_profile(
        &mut self,
        profile: &crate::fleet::Profile,
    ) -> Result<ShellAction, Error> {
        let next_cfg = crate::fleet::with_profile(&self.config, profile.as_value())?;
        let id = clean_display(profile.as_value().get("id"), "-");
        let model = clean_display(profile.as_value().get("model"), "-");
        self.config = next_cfg;
        self.fleet_profile_id = Some(id.clone());
        self.route_next = false;
        self.auto_route_mode = "off".to_owned();
        self.refresh_model_selection()?;
        let out = format!(
            "Session profile: {id}\nModel: {model}\nHost: {}\nHardware: {} (declared)\n",
            self.host_str(),
            hardware_label(profile.as_value())
        );
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) async fn command_fleet(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let words = arguments::split(&Text::from(raw_args), crate::fleet::FLEET_CLI_USAGE)?
            .into_iter()
            .map(|w| w.to_utf8())
            .collect::<Result<Vec<_>, _>>()?;
        let sub = words.first().map_or("list", String::as_str);
        let root = self.current_root();
        if sub == "list" {
            if words.len() > 1 {
                return Err(Error::type_error("Use /fleet or /fleet list."));
            }
            let loaded = crate::fleet::load_with_env(
                &root,
                Some(&self.installation),
                Some(&self.environment),
            )?;
            if loaded.profiles().is_empty() {
                return Ok(ShellAction::Continue(
                    "No fleet profiles configured.\n".to_owned(),
                ));
            }
            let mut out = String::new();
            for prof in loaded.profiles() {
                let pv = prof.as_value();
                let id = clean_display(pv.get("id"), "-");
                let base_url = clean_display(pv.get("base_url"), "");
                let host = endpoint_host(&base_url).unwrap_or_else(|| "-".to_owned());
                let model = clean_display(pv.get("model"), "-");
                let ctx = domain::safe_integer(pv.get("context_max"))
                    .filter(|&n| n > 0)
                    .map_or_else(|| "-".to_owned(), |n| n.to_string());
                let hardware = hardware_label(pv);
                let concurrency = clean_display(pv.get("concurrency"), "-");
                out.push_str(&format!(
                    "{id} | {host} | {model} | ctx {ctx} | hardware {hardware} | concurrency {concurrency}\n"
                ));
            }
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        if sub == "use" {
            if words.len() != 2 {
                return Err(Error::type_error("Use /fleet use ID."));
            }
            return self
                .propose_setting(
                    &format!("propose profile {}", words[1]),
                    ProposalSource::Operator,
                )
                .await
                .map(ShellAction::Continue);
        }

        let parsed_cmd = crate::fleet::parse_fleet_cli_args(&words)?;
        self.require_passkey()?;
        use crate::fleet::FleetCliCommand;
        let snapshot = |session: &Self| -> Result<_, Error> {
            let fleet = session.fleet_settings_root()?;
            let config = crate::config::resolve_config_root_with_env(
                &session.installation,
                &root,
                Some(&session.environment),
            )?;
            let catalog = crate::settings::read_private_file(&fleet, crate::settings::Name::Fleet)?;
            let settings =
                crate::settings::read_private_file(&config, crate::settings::Name::Config)?;
            Ok((fleet, catalog, config, settings))
        };
        let before = snapshot(self)?;
        let description = match &parsed_cmd {
            FleetCliCommand::Add { id, base_url, .. } => {
                let host = endpoint_host(base_url)
                    .ok_or_else(|| Error::type_error("Invalid fleet endpoint."))?;
                format!(
                    "Add private fleet profile {id} on {host}. Probe model inventory; only a matching configured endpoint may use its credential."
                )
            }
            FleetCliCommand::Remove { id } => format!("Remove private fleet profile {id}."),
            FleetCliCommand::Default { id } => {
                let profile = self.session_profile(id)?;
                let profile = profile.as_value();
                let host = endpoint_host(&clean_display(profile.get("base_url"), ""))
                    .ok_or_else(|| Error::type_error("Invalid fleet endpoint."))?;
                let model = self.public_model_id(&clean_display(profile.get("model"), ""))?;
                format!(
                    "Save {id} as the private default. Future requests use model {model} on {host}."
                )
            }
            FleetCliCommand::Hardware { id, hardware } => {
                return self
                    .propose_setting(
                        &format!("propose hardware {id}:{hardware}"),
                        ProposalSource::Operator,
                    )
                    .await
                    .map(ShellAction::Continue);
            }
            FleetCliCommand::Discover { save, wsl } => format!(
                "Probe local and configured discovery hosts for model inventory. Include WSL: {wsl}. Save new private profiles: {save}."
            ),
            FleetCliCommand::Probe {
                id,
                set_model,
                model,
            } => {
                let profile = self.session_profile(id)?;
                let host = endpoint_host(&clean_display(profile.as_value().get("base_url"), ""))
                    .ok_or_else(|| Error::type_error("Invalid fleet endpoint."))?;
                let selection = if *set_model {
                    self.public_model_id(model.as_deref().ok_or_else(|| {
                        Error::type_error("Specify the model ID after --set-model.")
                    })?)?
                } else {
                    "no change".to_owned()
                };
                format!(
                    "Probe fleet profile {id} on {host} for model inventory using its bound credential if configured. Save model: {selection}."
                )
            }
            FleetCliCommand::List | FleetCliCommand::Assist => {
                return Err(Error::type_error("Use /fleet list or /settings assist."));
            }
        };
        self.approve_once(
            Action::new(Kind::Tool, format!("fleet:{sub}")),
            &description,
        )?;
        if before != snapshot(self)? {
            return Err(Error::type_error(
                "Fleet or private settings changed during approval. Inspect /fleet list and retry.",
            ));
        }
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let out = crate::fleet::run_fleet_cli(
            &parsed_cmd,
            &root,
            &self.installation,
            &self.environment,
            true,
            &mut transport,
            Some(&self.cancellation.token()),
        )
        .await?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }
}
