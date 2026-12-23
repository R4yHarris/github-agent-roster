use crate::json::Value;
use crate::shell::{ShellAction, ShellSession, clean_display, set_config_value};
use crate::text::Text;
use crate::{Error, arguments, domain};

impl ShellSession {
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
            let resolved = crate::run::resolve_publish_model(
                None,
                Some(&Value::object(vec![("AI_MODEL", Value::string(parts[0]))])),
                None,
                false,
            )?;
            if resolved == "builtin-stub" {
                return Err(Error::type_error(
                    "Use an actual served model ID, not builtin-stub.",
                ));
            }
            if self.redact_text(&resolved)? != resolved {
                return Err(Error::type_error("Use a public model ID, not a secret."));
            }
            resolved
        };
        if save {
            let source = crate::cancel::CancellationSource::default();
            set_config_value(
                &self.installation,
                &self.cwd,
                "model",
                &selected,
                Some(&source.token()),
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
        self.sync_model_display();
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
        self.sync_model_display();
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
                let host = url::Url::parse(&base_url)
                    .ok()
                    .and_then(|u| {
                        let h = u.host_str()?.to_owned();
                        Some(match u.port() {
                            Some(p) => format!("{h}:{p}"),
                            None => h,
                        })
                    })
                    .unwrap_or_else(|| "-".to_owned());
                let model = clean_display(pv.get("model"), "-");
                let ctx = domain::safe_integer(pv.get("context_max"))
                    .filter(|&n| n > 0)
                    .map_or_else(|| "-".to_owned(), |n| n.to_string());
                out.push_str(&format!("{id} | {host} | {model} | ctx {ctx}\n"));
            }
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        if sub == "use" {
            if words.len() != 2 {
                return Err(Error::type_error("Use /fleet use ID."));
            }
            let loaded = crate::fleet::load_with_env(
                &root,
                Some(&self.installation),
                Some(&self.environment),
            )?;
            let prof = crate::fleet::get_profile(&loaded, &Value::string(&words[1]))?;
            let next_cfg = crate::fleet::with_profile(&self.config, prof.as_value())?;
            let id = clean_display(prof.as_value().get("id"), &words[1]);
            let model = clean_display(prof.as_value().get("model"), "-");
            self.config = next_cfg;
            self.fleet_profile_id = Some(id.clone());
            self.route_next = false;
            self.sync_model_display();
            let out = format!(
                "Session profile: {id}\nModel: {model}\nHost: {}\n",
                self.host_str()
            );
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        let parsed_cmd = crate::fleet::parse_fleet_cli_args(&words)?;
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let source = crate::cancel::CancellationSource::default();
        let out = crate::fleet::run_fleet_cli(
            &parsed_cmd,
            &root,
            &self.installation,
            &self.environment,
            true,
            &mut transport,
            Some(&source.token()),
        )
        .await?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }
}
