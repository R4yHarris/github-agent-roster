use crate::shell::permissions::policy::{Action, Kind};
use crate::shell::{ShellAction, ShellSession};
use crate::{Error, app_identity, credential, local_cli};

impl ShellSession {
    pub(in crate::shell) fn startup_access(&self) -> Result<String, Error> {
        let app = app_identity::readiness(&self.environment, &self.cwd)?;
        let access = if self.passkey_pending()? {
            "Passkey required for sensitive actions: /passkey verify"
        } else {
            "Access: /auth status"
        };
        Ok(format!("GitHub App: {app} | {access}"))
    }

    pub(super) fn command_identity(&mut self, raw: &str) -> Result<ShellAction, Error> {
        let args = split_args(raw)?;
        let action = local_cli::parse_identity_args(&args)?;
        let output = match action {
            local_cli::IdentityCommand::Status => {
                app_identity::format_status(&app_identity::status(&self.environment, &self.cwd)?)?
            }

            local_cli::IdentityCommand::Setup { id, key, replace } => {
                self.require_passkey()?;
                let operation = if replace { "Replace" } else { "Configure" };
                self.approve_action(
                    Action::new(Kind::Tool, "identity:setup"),
                    &format!(
                        "{operation} machine GitHub App ID {id} using the external key path {}. No key contents stored.",
                        key.display()
                    ),
                )?;
                let path = app_identity::setup(
                    &self.environment,
                    &self.cwd,
                    &self.installation,
                    &id,
                    &key,
                    replace,
                )?;
                format!(
                    "Configured GitHub App identity in {}. Key contents were not stored.\n",
                    path.display()
                )
            }
            local_cli::IdentityCommand::Clear => {
                self.require_passkey()?;
                self.approve_action(Action::new(Kind::Tool, "identity:clear"), "Clear machine GitHub App identity configuration; preserve the external key file.")?;
                let path = app_identity::clear(&self.environment)?;
                format!(
                    "Cleared GitHub App identity configuration in {}. The external key file was preserved.\n",
                    path.display()
                )
            }
        };
        Ok(ShellAction::Continue(output))
    }

    pub(super) fn command_passkey(&mut self, raw: &str) -> Result<ShellAction, Error> {
        let command = raw.trim().to_ascii_lowercase();
        let provider = credential::Provider::native();
        let output = match command.as_str() {
            "" | "status" => {
                let status = provider.status()?;
                format!(
                    "Credential store: {}. Passkey: {}. {}\n{}\n",
                    if status.store {
                        "available"
                    } else {
                        "unavailable"
                    },
                    if status.passkey {
                        "available"
                    } else {
                        "unavailable"
                    },
                    status.detail,
                    self.passkey_status()?
                )
            }
            "verify" => {
                self.passkey_verified = false;
                use std::io::IsTerminal;
                if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                    return Err(Error::type_error(
                        "Passkey verification requires an interactive terminal.",
                    ));
                }
                self.approve_once(
                    Action::new(Kind::Tool, "passkey:verify"),
                    "Request native operator passkey or OS credential verification.",
                )?;
                provider.verify()?;
                self.cancellation.token().check()?;
                self.passkey_verified = true;
                "Passkey verification succeeded for this session. Use /passkey forget to revoke verification.\n".to_owned()
            }
            "forget" => {
                self.passkey_verified = false;
                "Session verification cleared. Existing permissions and stored credentials are unchanged.\n".to_owned()
            }
            _ => return Err(Error::type_error("Use /passkey status|verify|forget.")),
        };
        Ok(ShellAction::Continue(output))
    }

    pub(in crate::shell) fn passkey_status(&self) -> Result<String, Error> {
        let policy = if credential::required(&self.environment)? {
            "required"
        } else {
            "optional"
        };
        let state = if self.passkey_verified {
            "verified"
        } else {
            "not verified"
        };
        Ok(format!("Passkey policy: {policy} | Session: {state}."))
    }

    pub(in crate::shell) fn passkey_pending(&self) -> Result<bool, Error> {
        Ok(credential::required(&self.environment)? && !self.passkey_verified)
    }

    pub(in crate::shell) fn require_passkey(&self) -> Result<(), Error> {
        if self.passkey_pending()? {
            return Err(Error::type_error(
                "Passkey verification is required for this action; run /passkey verify first.",
            ));
        }
        Ok(())
    }
}

fn split_args(raw: &str) -> Result<Vec<String>, Error> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in raw.chars() {
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if matches!(ch, '"' | '\'') && current.is_empty() {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                args.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if quote.is_some() {
        return Err(Error::type_error(
            "Use matching quotes around identity paths.",
        ));
    }
    if !current.is_empty() {
        args.push(current);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Value;
    use crate::state::files;
    use std::fs;

    #[tokio::test(flavor = "current_thread")]
    async fn identity_commands_are_explicit_and_inline_secrets_never_reach_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-identity-shell-{}", files::nonce()?));
        let project = root.join("project");
        let external = root.join("external");
        files::create_private_directories(&project)?;
        files::create_private_directories(&external)?;
        let key = external.join("app.pem");
        fs::write(&key, "fixture")?;
        let environment = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        let mut session = ShellSession::new(&project, &project, &environment, false)?;
        assert!(
            session
                .dispatch_line("/auth token PROOF inline-secret")
                .await
                .is_err()
        );
        assert!(
            session
                .history
                .lines()
                .iter()
                .all(|line| !line.contains("inline-secret"))
        );
        assert!(
            matches!(session.dispatch_line("/identity status").await?, ShellAction::Continue(ref out) if out.contains("not configured"))
        );
        assert!(session.startup_access()?.contains("/identity setup"));
        crate::domain::put(
            &mut session.environment,
            "GITHUB_APP_PRIVATE_KEY_PATH",
            Value::string(&key.to_string_lossy()),
        )?;
        let warning = session.startup_access()?;
        assert!(warning.contains("blocked; check /identity status"));
        assert!(!warning.contains("app.pem"));
        session.environment = Value::object(vec![
            (
                "ROSTER_MACHINE_HOME",
                Value::string(&root.to_string_lossy()),
            ),
            ("ROSTER_REQUIRE_PASSKEY", Value::string("true")),
        ]);
        assert!(session.startup_access()?.contains("/passkey verify"));
        let error = session
            .dispatch_line(&format!(
                "/identity setup --id 42 --key \"{}\"",
                key.display()
            ))
            .await
            .err()
            .ok_or("missing passkey gate")?;
        assert!(error.message.contains("Passkey verification is required"));
        for command in [
            "/auth token SERVICE_PASSWORD",
            "/vault set SERVICE_PASSWORD",
            "/vault get SERVICE_PASSWORD",
            "/vault secure",
            "/permissions allow Tool(identity:setup) --scope machine",
            "/permissions mode accept-edits",
            "/directory add .",
        ] {
            let error = session
                .dispatch_line(command)
                .await
                .err()
                .ok_or("missing passkey gate")?;
            assert!(
                error.message.contains("/passkey verify"),
                "{command}: {error}"
            );
            assert!(session.pending_secret.is_none());
        }
        assert!(
            matches!(session.dispatch_line("/vault status").await?, ShellAction::Continue(text) if text.contains("required") && text.contains("not verified"))
        );
        session.passkey_verified = true;
        session.handle_permissions_command("allow Tool(identity:setup) --scope session")?;
        assert!(
            matches!(session.dispatch_line(&format!("/identity setup --id 42 --key \"{}\"", key.display())).await?, ShellAction::Continue(ref out) if out.contains("Configured GitHub App identity"))
        );
        assert!(
            matches!(session.dispatch_line("/passkey status").await?, ShellAction::Continue(ref out) if out.contains("Credential store:"))
        );
        assert!(matches!(
            session.dispatch_line("/vault set SERVICE_PASSWORD").await?,
            ShellAction::PromptSecret(_)
        ));
        session.dispatch_line("fixture-protected-value").await?;
        assert!(session.environment.get("SERVICE_PASSWORD").is_none());
        assert_ne!(
            session.redact_text("fixture-protected-value")?,
            "fixture-protected-value"
        );
        let status = session.dispatch_line("/auth status").await?;
        assert!(
            matches!(status, ShellAction::Continue(text) if text.contains("configured") && text.contains("private file key") && !text.contains("app.pem") && !text.contains("fixture-protected-value"))
        );
        session.dispatch_line("/passkey forget").await?;
        assert!(session.dispatch_line("/identity clear").await.is_err());
        assert!(app_identity::resolve(&session.environment)?.is_some());
        assert!(session.dispatch_line("/permissions list").await.is_ok());
        assert!(session.dispatch_line("/permissions reset").await.is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn secret_input_fails_closed_without_hidden_terminal() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = std::env::temp_dir().join(format!("roster-hidden-input-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        let history = crate::shell::ShellHistory::new(&root, None);
        let mut stdout = std::io::stdout();
        let error = crate::shell::terminal::read_interactive_line(
            &mut stdout,
            "Secret:",
            &history,
            true,
            80,
            &root,
            None,
        )
        .err()
        .ok_or("secret input unexpectedly accepted")?;
        assert!(error.message.contains("echo disabled"));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
