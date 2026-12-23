use crate::json::Value;
use crate::shell::session::Verbosity;
use crate::shell::terminal::{LiveRunInputGuard, permission_menu};
use crate::shell::{
    ConversationTurn, ShellSession, delete_or_close_github_project_board,
    is_protected_agent_edit_path, local_copy, local_tasks,
};
use crate::state::secure;
use crate::{Error, domain, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

#[derive(Debug, Clone)]
pub(super) enum PendingPermission {
    Copy(local_copy::Request),
    Workspace(local_tasks::Request),
    Shell(String),
    DeleteProject { owner: String, number: u64 },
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
        let description = match &action {
            PendingPermission::Copy(request) => request.description(),
            PendingPermission::Workspace(request) => request.description(),
            PendingPermission::Shell(command) => {
                format!("Run shell command in {}\n  !{command}", self.cwd.display())
            }
            PendingPermission::DeleteProject { owner, number } => {
                format!("Permanently delete GitHub Project #{number} (owner: {owner})")
            }
        };
        if self.redact_text(&description)? != description
            || description.chars().any(|c| c.is_control() && c != '\n')
        {
            return Err(Error::type_error(
                "Cannot display the entire request safely. No action taken.",
            ));
        }
        self.pending_permission = Some(action);
        Ok(format!("\n[Permission Required]\n{description}\n"))
    }

    pub(super) async fn decide_permission(&mut self, approve: bool) -> Result<String, Error> {
        let action = self
            .pending_permission
            .take()
            .ok_or_else(|| Error::type_error("No pending permission request."))?;
        if !approve {
            return Ok(
                "Denied. No action taken. Adjust the request and try again if needed.\n".to_owned(),
            );
        }
        match action {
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
        let queue = self
            .live_reader
            .take()
            .map(|reader| reader.live_queue.clone());
        println!("\n[Permission Required]\n{description}");
        if !permission_menu()? {
            return Err(Error::new(
                "PermissionDenied",
                "Denied. Requested operation not performed.",
            ));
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
        match trimmed.as_str() {
            "" | "status" => Ok(format!(
                "Permission gate mode: {}\nApprove once or deny: /copyrepo, /fs, /git mutations, !shell commands, external files, model checks and board changes, and project deletion. No timeout or automatic approvals. /sudo and --elevated request native UAC or sudo separately.\n",
                self.permission_mode
            )),
            "prompt" | "ask" | "interactive" => {
                self.permission_mode = "prompt".to_owned();
                Ok("Permission gate mode: prompt (sensitive actions require interactive approval).\n".to_owned())
            }
            _ => Err(Error::type_error(
                "Use /permissions [status|prompt]. Sensitive actions require a one-time decision.",
            )),
        }
    }
}

pub(super) async fn settle_permission(session: &mut ShellSession) -> Result<bool, Error> {
    if session.pending_permission.is_none() {
        return Ok(true);
    }
    let answer = permission_menu()?;
    match session.decide_permission(answer).await {
        Ok(result) => {
            print!("{result}");
            domain::put(
                &mut session.display,
                "state",
                Value::string(if answer { "passed" } else { "blocked" }),
            )?;
            Ok(answer)
        }
        Err(e) => {
            domain::put(&mut session.display, "state", Value::string("failed"))?;
            eprintln!("Action failed: {}", session.redact_text(&e.message)?);
            Ok(false)
        }
    }
}
