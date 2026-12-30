use crate::json::Value;
use crate::shell::session::{Verbosity, WorkspaceContext};
use crate::shell::terminal::{
    LiveRunInputGuard, PermissionChoice, PermissionOptions, flush_permission_input,
    permission_hint, permission_menu,
};
use crate::shell::{
    ShellSession, delete_or_close_github_project_board, is_protected_agent_edit_path, local_copy,
    local_tasks,
};
use crate::state::secure;
use crate::{Error, domain, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

mod commands;
pub(super) mod policy;
pub(super) mod rules;
pub(super) mod store;
use policy::{Action, Decision, Effect, Kind, Risk, safe_read_only_git, safe_read_only_shell};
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

    fn actions(&self) -> Vec<Action> {
        match self {
            Self::Copy(request) => vec![
                Action::path(Kind::Read, request.source()),
                Action::path(Kind::Write, request.target()),
            ],
            Self::Workspace(request) => request.permission_actions(),
            Self::Shell(command) => vec![Action::new(Kind::Shell, command)],
            Self::DeleteProject { owner, number } => vec![Action::new(
                Kind::Tool,
                format!("board:delete:{owner}:{number}"),
            )],
        }
    }
}

fn safe_shell_grant(command: &str) -> bool {
    safe_read_only_shell(command)
}

fn operation_key(description: &str) -> String {
    Value::object(vec![
        ("kind", Value::string("operation")),
        ("description", Value::string(description)),
    ])
    .json()
}

fn project_check_key(name: &str, root: &Path) -> Result<String, Error> {
    let root = paths::absolute(root)?;
    let root = root.to_string_lossy().replace('\\', "/");
    let root = if cfg!(windows) {
        root.to_ascii_lowercase()
    } else {
        root
    };
    Ok(Value::object(vec![
        ("kind", Value::string("project-check")),
        ("check", Value::string(name)),
        ("root", Value::string(&root)),
    ])
    .json())
}

fn aggregate_decisions(decisions: Vec<Decision>) -> Decision {
    let mut selected: Option<Decision> = None;
    for decision in decisions {
        if decision.effect == Effect::Deny {
            return decision;
        }
        if selected.is_none()
            || (decision.effect == Effect::Ask
                && selected.as_ref().is_some_and(|current| {
                    current.effect != Effect::Ask || current.source == "default"
                }))
        {
            selected = Some(decision);
        }
    }
    selected.unwrap_or_else(|| Decision::new(Effect::Allow, "default", "all actions are allowed"))
}

fn permission_card(
    description: &str,
    actions: &[Action],
    decision: &Decision,
    cwd: &Path,
) -> String {
    let risk = actions
        .iter()
        .map(Action::risk)
        .max_by_key(|risk| match risk {
            Risk::Low => 0,
            Risk::Medium => 1,
            Risk::High => 2,
        })
        .unwrap_or(Risk::Medium);
    let labels = actions
        .iter()
        .map(|action| action.kind.label())
        .collect::<Vec<_>>()
        .join(" + ");
    let proposed = if actions.len() == 1 {
        actions
            .first()
            .map(|action| action.proposed_rule(cwd))
            .unwrap_or_default()
    } else {
        "Exact compound action only".to_owned()
    };
    format!(
        "{description}\nRisk: {} | Action: {labels}\nCwd: {}\nDecision: {} ({})\nSource: {}\nProposed rule: {proposed}",
        risk.label(),
        cwd.display(),
        decision.effect.label(),
        decision.reason,
        decision.source
    )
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
    fn grant_options(&self, options: PermissionOptions) -> Result<PermissionOptions, Error> {
        if self.passkey_pending()? {
            return Ok(PermissionOptions {
                session: false,
                permanent: false,
            });
        }
        Ok(options)
    }

    pub(super) fn pending_options(&self) -> Result<PermissionOptions, Error> {
        self.grant_options(
            self.pending_permission
                .as_ref()
                .ok_or_else(|| Error::type_error("No pending permission request."))?
                .options(),
        )
    }

    pub(super) fn evaluate_actions(&mut self, actions: &[Action]) -> Result<Decision, Error> {
        self.permission_rules.refresh()?;
        let mut decisions = actions
            .iter()
            .map(|action| self.permission_rules.evaluate(action))
            .collect::<Vec<_>>();
        if decisions
            .iter()
            .any(|decision| decision.effect == Effect::Deny)
        {
            return Ok(aggregate_decisions(decisions));
        }
        if self.permission_mode == "read-only"
            && actions.iter().any(|action| {
                !matches!(action.kind, Kind::Read)
                    && !(action.kind == Kind::Shell && safe_read_only_shell(&action.target))
                    && !(action.kind == Kind::Git && safe_read_only_git(&action.target))
            })
        {
            return Ok(Decision::new(
                Effect::Deny,
                "read-only mode",
                "read-only mode blocks mutations, shell execution and external tools",
            ));
        }
        if actions.iter().any(|action| action.elevated) {
            return Ok(Decision::new(
                Effect::Ask,
                "elevation",
                "OS elevation always requires a fresh operator decision",
            ));
        }
        if actions
            .iter()
            .any(|action| action.kind == Kind::Tool && action.target.starts_with("board:delete:"))
        {
            return Ok(Decision::new(
                Effect::Ask,
                "destructive board action",
                "project deletion always requires a fresh operator decision",
            ));
        }
        if self.permission_mode == "read-only"
            && actions.iter().all(|action| {
                (action.kind == Kind::Read
                    && (rules::within(
                        self.permission_rules.workspace(),
                        Path::new(&action.target),
                    ) || rules::within(
                        self.permission_rules.project(),
                        Path::new(&action.target),
                    )))
                    || (action.kind == Kind::Shell && safe_read_only_shell(&action.target))
                    || (action.kind == Kind::Git && safe_read_only_git(&action.target))
            })
        {
            let decision = aggregate_decisions(decisions);
            if decision.effect == Effect::Ask && decision.source == "default" {
                return Ok(Decision::new(
                    Effect::Allow,
                    "read-only mode",
                    "read-only actions are explicitly accepted for this session",
                ));
            }
            return Ok(decision);
        }
        if self.permission_mode == "accept-edits"
            && !actions.is_empty()
            && actions.iter().all(|action| {
                action.kind == Kind::Write
                    && rules::within(self.permission_rules.workspace(), Path::new(&action.target))
            })
        {
            let decision = aggregate_decisions(decisions);
            if decision.effect == Effect::Ask && decision.source == "default" {
                return Ok(Decision::new(
                    Effect::Allow,
                    "accept-edits mode",
                    "bounded workspace file edits are explicitly accepted for this session",
                ));
            }
            return Ok(decision);
        }
        if decisions.is_empty() {
            decisions.push(Decision::new(
                Effect::Ask,
                "default",
                "no action could be classified",
            ));
        }
        Ok(aggregate_decisions(decisions))
    }

    pub(super) fn resolve_pending(&mut self) -> Result<Decision, Error> {
        let action = self
            .pending_permission
            .as_ref()
            .ok_or_else(|| Error::type_error("No pending permission request."))?
            .clone();
        let actions = action.actions();
        let mut decision = self.evaluate_actions(&actions)?;
        if decision.effect == Effect::Ask && decision.source == "default" {
            if let Some(grant) = self.recorded_permission()? {
                decision = Decision::new(
                    Effect::Allow,
                    format!("{} grant {}", grant.scope.label(), grant.short_id()),
                    "exact recorded action",
                )
                .with_id(grant.id.clone());
            }
        }
        Ok(decision)
    }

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
        let options = self.grant_options(action.options())?;
        let actions = action.actions();
        let key = action.key(&self.cwd);
        let mut decision = self.evaluate_actions(&actions)?;
        if decision.effect == Effect::Ask && decision.source == "default" {
            self.permission_store.refresh()?;
            if let Some(grant) = self.permission_store.matching(&key) {
                decision = Decision::new(
                    Effect::Allow,
                    format!("{} grant {}", grant.scope.label(), grant.short_id()),
                    "exact recorded action",
                )
                .with_id(grant.id.clone());
            }
        }
        if decision.effect == Effect::Ask {
            flush_permission_input()?;
        }
        self.pending_permission = Some(action);
        let mut card = permission_card(&description, &actions, &decision, &self.cwd);
        if decision.effect == Effect::Deny {
            return Ok(format!("\n[Permission Denied]\n{card}\n"));
        }
        if decision.effect == Effect::Allow {
            return Ok(format!("\n[Permission Granted]\n{card}\n"));
        }
        if !options.session {
            card.push_str("\nTo save a grant, deny, run /passkey verify, then repeat the action.");
        }
        Ok(format!(
            "\n[Permission Required]\n{card}\n{}\n",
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
        if choice.allows() {
            let decision = self.resolve_pending()?;
            if decision.effect == Effect::Deny {
                self.pending_permission = None;
                self.remember_permission_outcome(
                    "Permission denied; no workspace action executed.",
                    self.active_workspace_name(),
                )?;
                return Err(Error::new(
                    "PermissionDenied",
                    format!("Denied: {} ({})", decision.reason, decision.source),
                ));
            }
        }
        let action = self
            .pending_permission
            .take()
            .ok_or_else(|| Error::type_error("No pending permission request."))?;
        if !matches!(
            &action,
            PendingPermission::Copy(_) | PendingPermission::Workspace(_)
        ) {
            self.pending_permission_ask = None;
        }
        if !choice.allows() {
            self.remember_permission_outcome(
                "Permission denied; no workspace action executed.",
                self.active_workspace_name(),
            )?;
            return Ok(
                "Denied. No action taken. Adjust the request and try again if needed.\n".to_owned(),
            );
        }
        let recorded = match choice {
            PermissionChoice::Session => {
                self.require_passkey()?;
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
                self.require_passkey()?;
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
                let target = request.target().to_path_buf();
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
                    .map_err(|e| Error::new("CopyError", format!("Local copy interrupted: {e}")))
                    .and_then(|result| result)
                    .map(|output| local_tasks::WorkspaceResult {
                        output,
                        context: target.join(".git").exists().then_some(WorkspaceContext {
                            repository: target,
                            requested_worktree: None,
                            worktree: None,
                            branch: None,
                        }),
                    })
            }
            PendingPermission::Workspace(request) => {
                let source = crate::cancel::CancellationSource::default();
                let token = source.token();
                let mut worker =
                    tokio::task::spawn_blocking(move || request.execute_with_context(&token));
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
                    .map_err(|e| {
                        Error::new(
                            "WorkspaceError",
                            format!("Local workspace action interrupted: {e}"),
                        )
                    })
                    .and_then(|result| result)
            }
            PendingPermission::Shell(command) => {
                self.execute_bang_shell_command(&command).map(|output| {
                    local_tasks::WorkspaceResult {
                        output,
                        context: None,
                    }
                })
            }
            PendingPermission::DeleteProject { owner, number } => {
                delete_or_close_github_project_board(&owner, number, true).map(|output| {
                    local_tasks::WorkspaceResult {
                        output,
                        context: None,
                    }
                })
            }
        };
        match result {
            Ok(result) => {
                if let Some(context) = result.context {
                    self.workspace_context = Some(context);
                    self.persist_session_warning();
                }
                self.remember_permission_outcome(&result.output, self.active_workspace_name())?;
                if let Some(grant) = recorded {
                    Ok(format!(
                        "Recorded {} permission {} (exact action only).\n{}",
                        grant.scope.label(),
                        grant.short_id(),
                        result.output
                    ))
                } else {
                    Ok(result.output)
                }
            }
            Err(error) => {
                self.remember_permission_outcome(
                    &format!("Action failed: {}", error.message),
                    self.active_workspace_name(),
                )?;
                Err(error)
            }
        }
    }

    pub(super) fn approve_operation(&mut self, description: &str) -> Result<(), Error> {
        self.approve_action(Action::new(Kind::Tool, description), description)
    }

    pub(super) fn approve_project_check(&mut self, name: &str, root: &Path) -> Result<(), Error> {
        let action = Action::new(Kind::Tool, format!("check:{name}"));
        let description = format!("Execute project code: {name} in {}", root.display());
        if name != "cargo_test" {
            return self.approve_action(action, &description);
        }
        let permanent = name == "cargo_test";
        let scope =
            permanent.then(|| format!("Permanent scope: cargo_test in {} only.", root.display()));
        self.approve_action_key(
            action,
            &description,
            &project_check_key(name, root)?,
            PermissionOptions {
                session: true,
                permanent,
            },
            scope.as_deref(),
        )
    }

    pub(super) fn approve_action(
        &mut self,
        action: Action,
        description: &str,
    ) -> Result<(), Error> {
        self.approve_action_key(
            action,
            description,
            &operation_key(description),
            PermissionOptions {
                session: true,
                permanent: false,
            },
            None,
        )
    }

    pub(super) fn approve_once(&mut self, action: Action, description: &str) -> Result<(), Error> {
        self.approve_action_key(
            action,
            description,
            "",
            PermissionOptions {
                session: false,
                permanent: false,
            },
            Some("This proposal needs a new decision. No grant will be saved."),
        )
    }

    fn approve_action_key(
        &mut self,
        action: Action,
        description: &str,
        key: &str,
        options: PermissionOptions,
        scope_note: Option<&str>,
    ) -> Result<(), Error> {
        self.cancellation.token().check()?;
        if description.chars().any(char::is_control)
            || self.redact_text(description)? != description
            || description.len() > 4096
        {
            return Err(Error::type_error(
                "Cannot display this request safely. No action taken.",
            ));
        }
        let mut decision = self.evaluate_actions(std::slice::from_ref(&action))?;
        if !options.session && decision.effect != Effect::Deny {
            decision = Decision::new(
                Effect::Ask,
                "operator confirmation",
                "this action requires explicit one-time approval",
            );
        } else if decision.effect == Effect::Ask && decision.source == "default" {
            self.permission_store.refresh()?;
            if let Some(grant) = self.permission_store.matching(key) {
                decision = Decision::new(
                    Effect::Allow,
                    format!("{} grant {}", grant.scope.label(), grant.short_id()),
                    "exact recorded action",
                )
                .with_id(grant.id.clone());
            }
        }
        if decision.effect == Effect::Deny {
            return Err(Error::new(
                "PermissionDenied",
                format!("Denied: {} ({})", decision.reason, decision.source),
            ));
        }
        if decision.effect == Effect::Allow {
            if decision.source != "read-only default" && decision.source != "workspace default" {
                println!("Using {} permission.", decision.source);
            }
            return self.cancellation.token().check();
        }
        let locked = options.session && self.passkey_pending()?;
        let options = self.grant_options(options)?;
        let queue = self
            .live_reader
            .take()
            .map(|reader| reader.live_queue.clone());
        let result = (|| {
            flush_permission_input()?;
            println!(
                "\n[Permission Required]\n{}",
                permission_card(
                    description,
                    std::slice::from_ref(&action),
                    &decision,
                    &self.cwd
                )
            );
            if locked {
                println!("To save a grant, deny, run /passkey verify, then repeat the action.");
            } else if let Some(note) = scope_note {
                println!("{note}");
            }
            println!("{}", permission_hint(options));
            let choice = permission_menu(options)?;
            self.cancellation.token().check()?;
            let scope = match choice {
                PermissionChoice::Once => return Ok(()),
                PermissionChoice::Session if options.session => Scope::Session,
                PermissionChoice::Permanent if options.permanent => Scope::Permanent,
                _ => {
                    return Err(Error::new(
                        "PermissionDenied",
                        "Denied. Requested operation not performed.",
                    ));
                }
            };
            self.require_passkey()?;
            let grant = self.permission_store.record(key, description, scope)?;
            println!(
                "Recorded {} permission {} (exact action only).",
                scope.label(),
                grant.short_id()
            );
            Ok(())
        })();
        if let Some(queue) = queue {
            self.live_reader = LiveRunInputGuard::enter(self, queue)?;
        }
        result?;
        self.cancellation.token().check()
    }

    pub(super) fn authorize_write(&mut self, target: &Path) -> Result<PathBuf, Error> {
        self.cancellation.token().check()?;
        let path = paths::resolve(&self.cwd, target)?;
        validate_output_path(&path)?;
        let action = Action::path(Kind::Write, &path);
        let decision = self.evaluate_actions(std::slice::from_ref(&action))?;
        if decision.effect == Effect::Deny {
            return Err(Error::new(
                "PermissionDenied",
                format!("Denied: {} ({})", decision.reason, decision.source),
            ));
        }
        if decision.effect == Effect::Ask
            && (decision.source != "default" || !path.starts_with(paths::absolute(&self.cwd)?))
        {
            self.approve_action(
                action,
                &format!(
                    "Write outside the working directory (may overwrite): {}",
                    path.display()
                ),
            )?;
            validate_output_path(&path)?;
        }
        Ok(path)
    }

    pub(super) fn authorize_read(&mut self, target: &Path) -> Result<(), Error> {
        self.cancellation.token().check()?;
        secure::check_components(target)?;
        let action = Action::path(Kind::Read, target);
        let decision = self.evaluate_actions(std::slice::from_ref(&action))?;
        if decision.effect == Effect::Deny {
            return Err(Error::new(
                "PermissionDenied",
                format!("Denied: {} ({})", decision.reason, decision.source),
            ));
        }
        if decision.effect == Effect::Ask {
            self.approve_action(
                action,
                &format!("Read outside the working directory: {}", target.display()),
            )?;
        }
        Ok(())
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
        self.remember_turn(
            &format!("!{cmd_str}"),
            &format!("shell_escape (exit {code})"),
            redacted.trim(),
            None,
        )?;
        if !output.status.success() {
            return Err(Error::new(
                "CommandError",
                format!("Shell command failed (exit {code}).\n{redacted}"),
            ));
        }
        Ok(redacted)
    }

    pub fn handle_permissions_command(&mut self, raw_args: &str) -> Result<String, Error> {
        commands::permissions(self, raw_args)
    }

    pub fn handle_directory_command(&mut self, raw_args: &str) -> Result<String, Error> {
        commands::directory(self, raw_args)
    }
}

pub(super) async fn settle_permission(session: &mut ShellSession) -> Result<bool, Error> {
    if session.pending_permission.is_none() {
        return Ok(true);
    }
    let decision = session.resolve_pending()?;
    if decision.effect == Effect::Deny {
        session.pending_permission = None;
        session.remember_permission_outcome(
            "Permission denied; no workspace action executed.",
            session.active_workspace_name(),
        )?;
        eprintln!("Denied: {} ({})", decision.reason, decision.source);
        session.note_failure_parts(
            "PermissionDenied",
            None,
            &format!("Denied: {} ({})", decision.reason, decision.source),
        );
        domain::put(&mut session.display, "state", Value::string("blocked"))?;
        return Ok(false);
    }
    let answer = if decision.effect == Effect::Allow {
        println!("Using {} permission.", decision.source);
        PermissionChoice::Once
    } else {
        permission_menu(session.pending_options()?)?
    };
    let result = if decision.effect == Effect::Allow {
        session.decide_permission(true).await
    } else {
        session.decide_permission_choice(answer).await
    };
    let result = match result {
        Ok(result) => {
            print!("{result}");
            domain::put(
                &mut session.display,
                "state",
                Value::string(if answer.allows() { "passed" } else { "blocked" }),
            )?;
            if answer.allows() {
                session.note_work_success();
            } else {
                session.note_failure_parts("PermissionDenied", None, result.trim());
            }
            Ok(answer.allows())
        }
        Err(e) => {
            domain::put(&mut session.display, "state", Value::string("failed"))?;
            eprintln!("Action failed: {}", session.redact_text(&e.message)?);
            session.note_failure(&e);
            Ok(false)
        }
    };
    if decision.effect == Effect::Ask {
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

    #[test]
    fn cargo_test_permanent_grants_match_only_the_exact_repository()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "roster-cargo-permission-{}",
            crate::state::files::nonce()?
        ));
        let project = root.join("project");
        let other = root.join("other");
        crate::state::files::create_private_directories(&project)?;
        crate::state::files::create_private_directories(&other)?;
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.display().to_string()),
        )]);
        let mut session = ShellSession::new(&project, &root, &env, false)?;
        let key = project_check_key("cargo_test", &project)?;
        assert_ne!(key, project_check_key("cargo_test", &other)?);
        session.permission_store.record(
            &key,
            &format!("Execute project code: cargo_test in {}", project.display()),
            Scope::Permanent,
        )?;
        session.approve_project_check("cargo_test", &project)?;
        assert!(session.permission_store.matching(&key).is_some());
        assert!(
            session
                .permission_store
                .matching(&project_check_key("cargo_test", &other)?)
                .is_none()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn permission_rules_modes_and_directory_grants_are_explicit()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "roster-permission-policy-{}",
            crate::state::files::nonce()?
        ));
        let external = root.join("external");
        let project = root.join("project");
        crate::state::files::create_private_directories(&external)?;
        crate::state::files::create_private_directories(&project)?;
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        let mut session = ShellSession::new(&project, &root, &env, false)?;
        assert!(
            session
                .handle_permissions_command("allow Shell(git status*) --scope session")?
                .contains("Recorded ALLOW")
        );
        assert!(
            session
                .handle_permissions_command("test Shell(git status --short)")?
                .contains("Decision: ALLOW")
        );
        assert!(
            session
                .handle_permissions_command("ask Shell(git status*) --scope project")?
                .contains("Recorded ASK")
        );
        assert!(
            session
                .handle_permissions_command("test Shell(git status)")?
                .contains("Decision: ASK")
        );
        assert!(
            session
                .handle_permissions_command("deny Shell(git status*) --scope machine")?
                .contains("Recorded DENY")
        );
        assert!(
            session
                .handle_permissions_command("test Shell(git status)")?
                .contains("Decision: DENY")
        );
        assert!(
            session
                .handle_permissions_command("rules")?
                .contains("deny > ask > allow")
        );
        assert!(
            session
                .handle_permissions_command("mode read-only")?
                .contains("read-only")
        );
        assert!(
            session
                .handle_permissions_command(&format!(
                    "test Read \"{}\"",
                    external.join("file").display()
                ))?
                .contains("Decision: ASK")
        );
        assert!(
            session
                .handle_permissions_command("test Write(src/lib.rs)")?
                .contains("Decision: DENY")
        );
        assert!(
            session
                .handle_permissions_command("mode accept-edits")?
                .contains("accept-edits")
        );
        assert!(
            session
                .handle_permissions_command("test Write(src/lib.rs)")?
                .contains("Decision: ALLOW")
        );
        assert!(
            session
                .handle_permissions_command("test Delete(src/lib.rs)")?
                .contains("Decision: ASK")
        );
        assert!(
            session
                .handle_permissions_command("mode prompt")?
                .contains("prompt")
        );
        assert!(
            session
                .handle_permissions_command("sandbox")?
                .contains("does not prove containment")
        );
        assert!(
            session
                .handle_permissions_command("sandbox host-approved")
                .is_err()
        );
        assert!(session.handle_permissions_command("auto").is_err());
        assert!(session.handle_permissions_command("always").is_err());
        assert!(
            session
                .handle_permissions_command("allow Shell(*)")
                .is_err()
        );
        assert!(
            session
                .handle_permissions_command("test fs:write agent-policy.yml")?
                .contains("Decision: DENY")
        );
        assert!(
            session
                .handle_permissions_command("test Read(agent-policy.yml)")?
                .contains("Decision: ALLOW")
        );
        assert!(
            session
                .handle_permissions_command("test --json Shell(git status)")?
                .contains("\"effect\":\"DENY\"")
        );
        assert!(
            session
                .handle_permissions_command("allow Read(src/**) --scope project --session")
                .is_err()
        );
        assert!(
            session
                .handle_permissions_command("test cmd:host rm -rf /")?
                .contains("Decision: DENY")
        );
        assert!(
            session
                .handle_directory_command(&format!(
                    "add \"{}\" --read-only --scope session",
                    external.display()
                ))?
                .contains("read-only")
        );
        assert!(
            session
                .handle_permissions_command(&format!(
                    "test Read \"{}\"",
                    external.join("file").display()
                ))?
                .contains("Decision: ALLOW")
        );
        assert!(
            session
                .handle_permissions_command(&format!(
                    "test Write \"{}\"",
                    external.join("file").display()
                ))?
                .contains("Decision: ASK")
        );
        assert!(
            session
                .handle_directory_command(&format!("remove \"{}\"", external.display()))?
                .contains("Revoked 1")
        );
        assert!(
            session
                .handle_permissions_command(&format!(
                    "test Read \"{}\"",
                    external.join("file").display()
                ))?
                .contains("Decision: ASK")
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exec_and_directory_aliases_share_the_permission_gate()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "roster-permission-alias-{}",
            crate::state::files::nonce()?
        ));
        let project = root.join("project");
        let external = root.join("external");
        crate::state::files::create_private_directories(&project)?;
        crate::state::files::create_private_directories(&external)?;
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        let mut session = ShellSession::new(&project, &root, &env, false)?;
        session.handle_permissions_command(
            "allow Shell(echo roster-permission-proof) --scope session",
        )?;
        assert!(
            matches!(session.dispatch_line("/exec echo roster-permission-proof").await?, crate::shell::ShellAction::Continue(ref out) if out.contains("Permission Granted"))
        );
        assert!(
            session
                .decide_permission(true)
                .await?
                .contains("roster-permission-proof")
        );
        assert!(
            matches!(session.dispatch_line(&format!("/add-dir \"{}\" --read-only --scope session", external.display())).await?, crate::shell::ShellAction::Continue(ref out) if out.contains("Granted session read-only"))
        );
        assert!(
            session
                .handle_permissions_command("test --json Git(status)")?
                .contains("\"effect\":\"ALLOW\"")
        );
        session.handle_permissions_command("deny Git(status) --scope session")?;
        assert!(session.dispatch_line("/git status").await.is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ask_rules_override_exact_grants_and_deny_stops_execution()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "roster-permission-precedence-{}",
            crate::state::files::nonce()?
        ));
        crate::state::files::create_private_directories(&root)?;
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        let mut session = ShellSession::new(&root, &root, &env, false)?;
        session.dispatch_line("/fs mkdir allowed").await?;
        session
            .decide_permission_choice(PermissionChoice::Permanent)
            .await?;
        session.handle_permissions_command("ask Write(allowed) --scope project")?;
        assert!(
            matches!(session.dispatch_line("/fs mkdir allowed").await?, crate::shell::ShellAction::Continue(ref out) if out.contains("Permission Required"))
        );
        assert!(session.decide_permission(false).await?.contains("Denied"));
        session.handle_permissions_command("deny Write(allowed) --scope session")?;
        assert!(
            matches!(session.dispatch_line("/fs mkdir allowed").await?, crate::shell::ShellAction::Continue(ref out) if out.contains("Permission Denied"))
        );
        assert!(session.decide_permission(true).await.is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
