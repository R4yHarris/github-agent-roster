use crate::json::Value;
use crate::shell::session::Verbosity;
use crate::shell::terminal::{
    LiveRunInputGuard, PermissionChoice, PermissionOptions, flush_permission_input,
    permission_hint, permission_menu,
};
use crate::shell::{
    ConversationTurn, ShellSession, delete_or_close_github_project_board,
    is_protected_agent_edit_path, local_copy, local_tasks,
};
use crate::state::secure;
use crate::{Error, domain, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

pub(super) mod store;
use store::{Grant, Scope};

#[derive(Debug, Clone)]
pub(super) enum PendingPermission {
    Copy(local_copy::Request),
    Workspace(local_tasks::Request),
    Shell(String),
    DeleteProject { owner: String, number: u64 },
}

impl PendingPermission {
    fn description(&self, cwd: &Path) -> String {
        match self {
            Self::Copy(request) => request.description(),
            Self::Workspace(request) => request.description(),
            Self::Shell(command) => format!("Run shell command in {}\n  !{command}", cwd.display()),
            Self::DeleteProject { owner, number } => {
                format!("Permanently delete GitHub Project #{number} (owner: {owner})")
            }
        }
    }

    fn key(&self, cwd: &Path) -> String {
        let path = |path: &Path| Value::string(&path.to_string_lossy());
        match self {
            Self::Copy(request) => Value::object(vec![
                ("kind", Value::string("copy")),
                ("source", path(request.source())),
                ("target", path(request.target())),
            ])
            .json(),
            Self::Workspace(request) => request.permission_key(),
            Self::Shell(command) => Value::object(vec![
                ("kind", Value::string("shell")),
                ("cwd", path(cwd)),
                ("command", Value::string(command)),
            ])
            .json(),
            Self::DeleteProject { owner, number } => Value::object(vec![
                ("kind", Value::string("delete_project")),
                ("owner", Value::string(owner)),
                ("number", Value::Number(*number as f64)),
            ])
            .json(),
        }
    }

    pub(super) fn options(&self) -> PermissionOptions {
        match self {
            Self::Copy(_) | Self::Workspace(_) => PermissionOptions::default(),
            Self::Shell(command) => PermissionOptions {
                session: true,
                permanent: safe_shell_grant(command),
            },
            Self::DeleteProject { .. } => PermissionOptions {
                session: true,
                permanent: false,
            },
        }
    }
}

fn safe_shell_grant(command: &str) -> bool {
    let lower = command.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "git status"
            | "git status -sb"
            | "git status --short"
            | "git diff"
            | "git diff --stat"
            | "git log"
            | "git branch --show-current"
            | "pwd"
            | "whoami"
            | "ls"
            | "dir"
            | "get-childitem"
            | "get-location"
    )
}

fn operation_key(description: &str) -> String {
    Value::object(vec![
        ("kind", Value::string("operation")),
        ("description", Value::string(description)),
    ])
    .json()
}

pub(super) fn validate_output_path(path: &Path) -> Result<(), Error> {
    secure::check_components(path)?;
    if is_protected_agent_edit_path(path)
        || path.components().any(|c| {
            c.as_os_str().eq_ignore_ascii_case(".git")
                || c.as_os_str().eq_ignore_ascii_case(".roster")
        })
        || (path
            .try_exists()
            .map_err(|e| secure::io_error("Inspect output", path, e))?
            && (!path.is_file() || paths::file_information(path)?.links != 1))
    {
        return Err(Error::type_error(
            "Refusing to write a protected, linked or non-file target.",
        ));
    }
    Ok(())
}

impl ShellSession {
    pub(super) fn request_permission(
        &mut self,
        action: PendingPermission,
    ) -> Result<String, Error> {
        if self.pending_permission.is_some() {
            return Err(Error::type_error(
                "Answer the current permission request first.",
            ));
        }
        let description = action.description(&self.cwd);
        if self.redact_text(&description)? != description
            || description.chars().any(|c| c.is_control() && c != '\n')
        {
            return Err(Error::type_error(
                "Cannot display the entire request safely. No action taken.",
            ));
        }
        self.permission_store.refresh()?;
        let recorded = self
            .permission_store
            .matching(&action.key(&self.cwd))
            .cloned();
        let options = action.options();
        if let Some(grant) = recorded {
            self.pending_permission = Some(action);
            return Ok(format!(
                "\n[Permission Granted]\n{description}\nUsing recorded {} permission {} (exact action only).\n",
                grant.scope.label(),
                grant.short_id()
            ));
        }
        flush_permission_input()?;
        self.pending_permission = Some(action);
        Ok(format!(
            "\n[Permission Required]\n{description}\n{}\n",
            permission_hint(options)
        ))
    }

    pub(super) async fn decide_permission(&mut self, approve: bool) -> Result<String, Error> {
        self.decide_permission_choice(if approve {
            PermissionChoice::Once
        } else {
            PermissionChoice::Deny
        })
        .await
    }

    pub(super) fn recorded_permission(&mut self) -> Result<Option<Grant>, Error> {
        self.permission_store.refresh()?;
        Ok(self
            .pending_permission
            .as_ref()
            .and_then(|action| self.permission_store.matching(&action.key(&self.cwd)))
            .cloned())
    }

    pub(super) async fn decide_permission_choice(
        &mut self,
        choice: PermissionChoice,
    ) -> Result<String, Error> {
        let action = self
            .pending_permission
            .take()
            .ok_or_else(|| Error::type_error("No pending permission request."))?;
        if !choice.allows() {
            return Ok(
                "Denied. No action taken. Adjust the request and try again if needed.\n".to_owned(),
            );
        }
        let recorded = match choice {
            PermissionChoice::Session => {
                if !action.options().session {
                    return Err(Error::type_error(
                        "Session approval is unavailable for this action.",
                    ));
                }
                Some(self.permission_store.record(
                    &action.key(&self.cwd),
                    &action.description(&self.cwd),
                    Scope::Session,
                )?)
            }
            PermissionChoice::Permanent => {
                if !action.options().permanent {
                    return Err(Error::type_error(
                        "Permanent approval is unavailable for this action.",
                    ));
                }
                Some(self.permission_store.record(
                    &action.key(&self.cwd),
                    &action.description(&self.cwd),
                    Scope::Permanent,
                )?)
            }
            _ => None,
        };
        let result = match action {
            PendingPermission::Copy(request) => {
                let progress = self.live_output && self.verbosity != Verbosity::Quiet;
                if progress {
                    eprintln!("Checking local repository and destination...");
                }
                let source = crate::cancel::CancellationSource::default();
                let token = source.token();
                let mut worker =
                    tokio::task::spawn_blocking(move || request.execute(progress, &token));
                let result = tokio::select! {
                    result = &mut worker => result,
                    signal = tokio::signal::ctrl_c() => {
                        if let Err(e) = signal {
                            eprintln!("Cannot listen for Ctrl+C: {e}");
                        }
                        let cancelled = source.cancel(crate::cancel::Reason::Cancelled);
                        let result = worker.await;
                        cancelled?;
                        result
                    }
                };
                result
                    .map_err(|e| Error::new("CopyError", format!("Local copy interrupted: {e}")))?
            }
            PendingPermission::Workspace(request) => {
                let source = crate::cancel::CancellationSource::default();
                let token = source.token();
                let mut worker = tokio::task::spawn_blocking(move || request.execute(&token));
                let result = tokio::select! {
                    result = &mut worker => result,
                    signal = tokio::signal::ctrl_c() => {
                        if let Err(e) = signal {
                            eprintln!("Cannot listen for Ctrl+C: {e}");
                        }
                        let cancelled = source.cancel(crate::cancel::Reason::Cancelled);
                        let result = worker.await;
                        cancelled?;
                        result
                    }
                };
                result.map_err(|e| {
                    Error::new(
                        "WorkspaceError",
                        format!("Local workspace action interrupted: {e}"),
                    )
                })?
            }
            PendingPermission::Shell(command) => self.execute_bang_shell_command(&command),
            PendingPermission::DeleteProject { owner, number } => {
                delete_or_close_github_project_board(&owner, number, true)
            }
        };
        match (recorded, result) {
            (Some(grant), Ok(output)) => Ok(format!(
                "Recorded {} permission {} (exact action only).\n{output}",
                grant.scope.label(),
                grant.short_id()
            )),
            (_, result) => result,
        }
    }

    pub(super) fn approve_operation(&mut self, description: &str) -> Result<(), Error> {
        self.cancellation.token().check()?;
        if description.chars().any(char::is_control)
            || self.redact_text(description)? != description
            || description.len() > 4096
        {
            return Err(Error::type_error(
                "Cannot display this request safely. No action taken.",
            ));
        }
        let key = operation_key(description);
        self.permission_store.refresh()?;
        if let Some(grant) = self.permission_store.matching(&key) {
            println!(
                "Using recorded {} permission {} (exact action only).",
                grant.scope.label(),
                grant.short_id()
            );
            return self.cancellation.token().check();
        }
        flush_permission_input()?;
        let queue = self
            .live_reader
            .take()
            .map(|reader| reader.live_queue.clone());
        let options = PermissionOptions {
            session: true,
            permanent: false,
        };
        println!(
            "\n[Permission Required]\n{description}\n{}",
            permission_hint(options)
        );
        let choice = match permission_menu(options) {
            Ok(choice) => choice,
            Err(error) => {
                if let Some(queue) = queue {
                    self.live_reader = LiveRunInputGuard::enter(self, queue)?;
                }
                return Err(error);
            }
        };
        if !choice.allows() {
            if let Some(queue) = queue {
                self.live_reader = LiveRunInputGuard::enter(self, queue)?;
            }
            return Err(Error::new(
                "PermissionDenied",
                "Denied. Requested operation not performed.",
            ));
        }
        if choice == PermissionChoice::Session {
            self.permission_store
                .record(&key, description, Scope::Session)?;
        }
        if let Some(queue) = queue {
            self.live_reader = LiveRunInputGuard::enter(self, queue)?;
        }
        self.cancellation.token().check()
    }

    pub(super) fn authorize_write(&mut self, target: &Path) -> Result<PathBuf, Error> {
        self.cancellation.token().check()?;
        let path = paths::resolve(&self.cwd, target)?;
        validate_output_path(&path)?;
        if !path.starts_with(paths::absolute(&self.cwd)?) {
            self.approve_operation(&format!(
                "Write outside the working directory (may overwrite): {}",
                path.display()
            ))?;
            validate_output_path(&path)?;
        }
        Ok(path)
    }

    pub(super) fn write_text_output(&mut self, path: &Path, text: &str) -> Result<String, Error> {
        let mut body = self.redact_text(text)?;
        if !body.ends_with('\n') {
            body.push('\n');
        }
        let path = self.authorize_write(path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| secure::io_error("Create output directory", parent, e))?;
        }
        self.cancellation.token().check()?;
        fs::write(&path, &body).map_err(|e| secure::io_error("Write output", &path, e))?;
        Ok(body)
    }

    pub(super) fn block_tool(&mut self, error: Error) -> String {
        self.blocked_tool = Some(error);
        String::new()
    }

    fn execute_bang_shell_command(&mut self, cmd_str: &str) -> Result<String, Error> {
        let output = if cfg!(windows) {
            StdCommand::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", cmd_str])
                .current_dir(&self.cwd)
                .output()
        } else {
            StdCommand::new("sh")
                .args(["-c", cmd_str])
                .current_dir(&self.cwd)
                .output()
        }
        .map_err(|e| Error::new("Error", format!("Failed to execute !{cmd_str}: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut combined = String::new();
        if !stdout.trim().is_empty() {
            combined.push_str(stdout.trim_end());
            combined.push('\n');
        }
        if !stderr.trim().is_empty() {
            combined.push_str(stderr.trim_end());
            combined.push('\n');
        }
        let code = output.status.code().unwrap_or(-1);
        if combined.is_empty() {
            combined = format!("(exit {code})\n");
        }
        let clipped: String = combined.chars().take(12_000).collect();
        let redacted = self.redact_text(&clipped)?;
        self.conversation_turns.push(ConversationTurn {
            user: format!("!{cmd_str}"),
            tool_summary: format!("shell_escape (exit {code})"),
            assistant: redacted.trim().to_owned(),
            target_repo: None,
        });
        if !output.status.success() {
            return Err(Error::new(
                "CommandError",
                format!("Shell command failed (exit {code}).\n{redacted}"),
            ));
        }
        Ok(redacted)
    }

    pub fn handle_permissions_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim().to_lowercase();
        let words = trimmed.split_whitespace().collect::<Vec<_>>();
        if matches!(words.as_slice(), [] | ["status"] | ["list"]) {
            self.permission_store.refresh()?;
        }
        match words.as_slice() {
            [] | ["status"] => Ok(format!(
                "Permission gate mode: {}\nDeny, allow once, allow for this session, or allow permanently when available. No timeout or implicit approvals. Recorded grants match exact actions only. Session: {}; {} session / {} permanent grants.\nPermanent configuration: {}\nSession configuration: {}\n/sudo and --elevated still request native UAC or sudo separately.\n",
                self.permission_mode,
                self.permission_store.session_id(),
                self.permission_store.grants(Scope::Session).len(),
                self.permission_store.grants(Scope::Permanent).len(),
                self.permission_store.path(Scope::Permanent).display(),
                self.permission_store.path(Scope::Session).display(),
            )),
            ["prompt"] | ["ask"] | ["interactive"] => {
                self.permission_mode = "prompt".to_owned();
                Ok("Permission gate mode: prompt (sensitive actions require interactive approval).\n".to_owned())
            }
            ["list"] => {
                let mut lines = vec![format!(
                    "Recorded permissions (session {}):",
                    self.permission_store.session_id()
                )];
                for scope in [Scope::Session, Scope::Permanent] {
                    for grant in self.permission_store.grants(scope) {
                        lines.push(format!(
                            "{} {} {}",
                            grant.short_id(),
                            grant.scope.label(),
                            self.redact_text(&grant.description)?
                        ));
                    }
                }
                if lines.len() == 1 {
                    lines.push(
                        "None. /permissions revoke ID or /permissions clear session|permanent|all."
                            .to_owned(),
                    );
                }
                Ok(format!("{}\n", lines.join("\n")))
            }
            ["revoke", prefix] => {
                let count = self.permission_store.revoke(prefix, None)?;
                Ok(format!("Revoked {count} permission grant(s).\n"))
            }
            ["revoke", scope, prefix] => {
                let scope = Scope::parse(scope).ok_or_else(|| {
                    Error::type_error("Use /permissions revoke [session|permanent] ID.")
                })?;
                let count = self.permission_store.revoke(prefix, Some(scope))?;
                Ok(format!(
                    "Revoked {count} {} permission grant(s).\n",
                    scope.label()
                ))
            }
            ["clear", scope] => {
                let scope = if *scope == "all" {
                    None
                } else {
                    Some(Scope::parse(scope).ok_or_else(|| {
                        Error::type_error("Use /permissions clear session|permanent|all.")
                    })?)
                };
                let count = self.permission_store.clear(scope)?;
                Ok(format!("Cleared {count} permission grant(s).\n"))
            }
            _ => Err(Error::type_error(
                "Use /permissions [status|prompt|list], /permissions revoke [session|permanent] ID, or /permissions clear session|permanent|all.",
            )),
        }
    }
}

pub(super) async fn settle_permission(session: &mut ShellSession) -> Result<bool, Error> {
    if session.pending_permission.is_none() {
        return Ok(true);
    }
    let recorded = session.recorded_permission()?;
    let answer = if let Some(grant) = &recorded {
        println!(
            "Using recorded {} permission {} (exact action only).",
            grant.scope.label(),
            grant.short_id()
        );
        PermissionChoice::Once
    } else {
        let options = session
            .pending_permission
            .as_ref()
            .map(PendingPermission::options)
            .unwrap_or_default();
        permission_menu(options)?
    };
    let decision = if recorded.is_some() {
        session.decide_permission(true).await
    } else {
        session.decide_permission_choice(answer).await
    };
    let result = match decision {
        Ok(result) => {
            print!("{result}");
            domain::put(
                &mut session.display,
                "state",
                Value::string(if answer.allows() { "passed" } else { "blocked" }),
            )?;
            Ok(answer.allows())
        }
        Err(e) => {
            domain::put(&mut session.display, "state", Value::string("failed"))?;
            eprintln!("Action failed: {}", session.redact_text(&e.message)?);
            Ok(false)
        }
    };
    if recorded.is_none() {
        session.suppress_empty_until =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(500));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_shell_grants_are_limited_to_exact_safe_commands() {
        assert!(
            PendingPermission::Shell("git status".to_owned())
                .options()
                .permanent
        );
        assert!(
            !PendingPermission::Shell("git branch -D main".to_owned())
                .options()
                .permanent
        );
        assert!(
            !PendingPermission::Shell("echo x; git push".to_owned())
                .options()
                .permanent
        );
        assert!(
            !PendingPermission::DeleteProject {
                owner: "owner".to_owned(),
                number: 1
            }
            .options()
            .permanent
        );
    }
}
