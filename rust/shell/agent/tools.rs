mod delivery;
mod files;

use super::checks::{ProjectCheck, check_label};
use super::context::canonical_tool_call_signature;
use super::input::TurnInput;
use super::translation::model_read_only_command;
use crate::json::Value;
use crate::shell::workspace::{inspect_git_repo, read_workspace_git};
use crate::shell::{RepoEntry, ShellAction, ShellSession, deep_inspect_repositories};
use crate::text::Text;
use crate::{Error, domain};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(in crate::shell) struct ToolActivity {
    pub(super) trace: Vec<String>,
    pub(super) files: Vec<PathBuf>,
    pub(super) outputs: Vec<String>,
    pub(super) seen: BTreeSet<String>,
    pub(super) repeats: usize,
}

struct ToolCall<'a> {
    id: String,
    name: String,
    args: Option<&'a Text>,
}

impl<'a> ToolCall<'a> {
    fn normalize(call: &'a Value, turn: usize, index: usize) -> Self {
        let id = call
            .get("id")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("call_{turn}_{index}"));
        let field = |key| {
            call.get("function")
                .and_then(|f| f.get(key))
                .and_then(Value::as_string)
        };
        Self {
            id,
            name: field("name")
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default(),
            args: field("arguments"),
        }
    }

    fn as_value(&self) -> Value {
        Value::object(vec![
            ("id", Value::string(&self.id)),
            ("type", Value::string("function")),
            (
                "function",
                Value::object(vec![
                    ("name", Value::string(&self.name)),
                    (
                        "arguments",
                        Value::String(self.args.cloned().unwrap_or_default()),
                    ),
                ]),
            ),
        ])
    }

    fn response(&self, output: &str) -> Value {
        Value::object(vec![
            ("role", Value::string("tool")),
            ("tool_call_id", Value::string(&self.id)),
            ("name", Value::string(&self.name)),
            ("content", Value::string(output)),
        ])
    }
}

fn str_arg(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn tool_progress(
    session: &ShellSession,
    name: &str,
    args: &Value,
    input: &TurnInput<'_>,
) -> String {
    let raw = str_arg(args, "path");
    let repo = str_arg(args, "repo");
    let target = |value: &str| {
        session
            .resolve_agent_target(if value.is_empty() { "." } else { value }, &input.repos)
            .display()
            .to_string()
    };
    match name {
        "list_dir" => format!("Inspecting directory {}", target(&raw)),
        "read_file" => format!("Reading file {}", target(&raw)),
        "search_text" => format!(
            "Searching {} for {}",
            target(&raw),
            str_arg(args, "pattern")
        ),
        "git_inspect" => {
            let operation = str_arg(args, "operation");
            format!(
                "Inspecting Git {} in {}",
                if operation.is_empty() {
                    "deep audit"
                } else {
                    &operation
                },
                target(&repo)
            )
        }
        "run_check" => {
            let command = str_arg(args, "command");
            let label = check_label(&command);
            format!(
                "Checking permission and preparing {label} in {}",
                target(&repo)
            )
        }
        "write_file"
            if raw
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("PLAN.md")) =>
        {
            format!("Preparing to write plan file {}", target(&raw))
        }
        "write_file"
            if raw
                .rsplit(['/', '\\'])
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("TASK.md")) =>
        {
            format!("Preparing to write task file {}", target(&raw))
        }
        "write_file" => format!("Preparing to write file {}", target(&raw)),
        "edit_file" => format!("Preparing to edit file {}", target(&raw)),
        "write_report" if raw.is_empty() => "Preparing to write the requested report".to_owned(),
        "write_report" => format!("Preparing to write report {}", target(&raw)),
        "workspace_action" => {
            let operation = str_arg(args, "operation");
            let source = str_arg(args, "source");
            let destination = str_arg(args, "destination");
            let label = match operation.as_str() {
                "git_init" => "Git initialization",
                "git_status" => "Git status",
                "git_worktree_add" => "Git worktree creation",
                "read" => "file read",
                "create" => "file creation",
                "write" => "file write",
                "edit" => "file edit",
                "delete" => "file deletion",
                "mkdir" => "directory creation",
                "copy" => "copy",
                "move" => "move",
                _ => operation.as_str(),
            };
            if destination.is_empty() {
                format!("Preparing {label} in {}", target(&source))
            } else if operation == "git_worktree_add" && !destination.contains(['/', '\\']) {
                format!("Preparing {label} {destination} in {}", target(&source))
            } else {
                format!(
                    "Preparing {label} from {} to {}",
                    target(&source),
                    target(&destination)
                )
            }
        }
        "manage_project_board" => "Inspecting or requesting a GitHub Project action".to_owned(),
        "run_roster_command" => format!("Inspecting Roster: {}", str_arg(args, "command")),
        "start_sdlc_delivery" => "Preparing native planner, coder and reviewer delivery".to_owned(),
        _ => format!("Preparing tool {name}"),
    }
}

fn planning_tool_error(name: &str, args: &Value, input: &TurnInput<'_>) -> Option<String> {
    if !input.planning_only {
        return None;
    }
    let allowed = match name {
        "list_dir" | "read_file" | "search_text" | "git_inspect" | "run_roster_command" => true,
        "run_check" => matches!(str_arg(args, "command").as_str(), "git_status" | "status"),
        "workspace_action" => matches!(str_arg(args, "operation").as_str(), "read" | "git_status"),
        "manage_project_board" => {
            matches!(str_arg(args, "action").as_str(), "list" | "view" | "status")
        }
        "write_report" => input.report != super::input::Report::None,
        _ => false,
    };
    if allowed {
        None
    } else {
        Some(format!(
            "Planning only: '{name}' was not executed. An unbounded Ask may inspect evidence and propose a bounded first slice, but cannot write project files, run implementation tests, start delivery or publish. Ask for explicit allowed files and acceptance checks before implementation."
        ))
    }
}

impl ShellSession {
    pub(in crate::shell) async fn run_agent_tools(
        &mut self,
        input: &TurnInput<'_>,
        activity: &mut ToolActivity,
        messages: &mut Vec<Value>,
        res_message: &Value,
        calls: &[Value],
        turn_index: usize,
    ) -> Result<(), Error> {
        let token = self.cancellation.token();
        token.check()?;
        let normalized_calls = calls
            .iter()
            .take(8)
            .enumerate()
            .map(|(i, call)| ToolCall::normalize(call, turn_index + 1, i + 1))
            .collect::<Vec<_>>();
        let assistant_tool_calls = normalized_calls.iter().map(ToolCall::as_value).collect();
        messages.push(Value::object(vec![
            ("role", Value::string("assistant")),
            (
                "content",
                res_message.get("content").cloned().unwrap_or(Value::Null),
            ),
            ("tool_calls", Value::Array(assistant_tool_calls)),
        ]));

        for call in normalized_calls {
            token.check()?;
            let call_name = call.name.as_str();
            let Some(args_val @ Value::Object(_)) =
                call.args.and_then(|args| crate::json::parse(args).ok())
            else {
                messages
                    .push(call.response(r#"{"error":"Tool arguments must be a JSON object."}"#));
                continue;
            };
            if matches!(call_name, "write_file" | "edit_file" | "write_report") {
                activity.seen.clear();
            }
            let sig = canonical_tool_call_signature(call_name, &args_val);
            if !activity.seen.insert(sig) {
                activity.repeats += 1;
                if activity.repeats == 1 {
                    self.agent_progress(
                        "Repeated action skipped; choosing different evidence is required.",
                    );
                }
                let guard_msg = format!(
                    "Identical tool call '{call_name}' with the same arguments was already executed in this turn. Do not repeat identical tool calls; inspect a different path/range or synthesize your final response now."
                );
                let error = Value::object(vec![("repetition_guard", Value::string(&guard_msg))]);
                messages.push(call.response(&error.json()));
                continue;
            }
            if let Some(error) = planning_tool_error(call_name, &args_val, input) {
                self.agent_progress(&error);
                messages.push(call.response(
                    &Value::object(vec![("planning_guard", Value::string(&error))]).json(),
                ));
                continue;
            }

            let label_arg = args_val
                .get("path")
                .or_else(|| args_val.get("repo"))
                .or_else(|| args_val.get("command"))
                .or_else(|| args_val.get("outcome"))
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default();
            let status_label = if label_arg.is_empty() {
                call_name.to_owned()
            } else {
                format!("{call_name} {label_arg}")
            };
            self.report_activity(
                None,
                &format!(
                    "Action: {}",
                    tool_progress(self, call_name, &args_val, input)
                ),
            )?;
            domain::put(
                &mut self.display,
                "lastTestName",
                Value::string(&status_label),
            )?;
            activity.trace.push(status_label);
            let tool_out = self
                .execute_nlp_agent_tool(call_name, &args_val, input, activity)
                .await;
            let blocked = self.blocked_tool.take();
            token.check()?;
            if let Some(error) = blocked {
                return Err(error);
            }
            messages.push(call.response(&tool_out));
            if self.pending_permission.is_some() {
                return Ok(());
            }
        }

        Ok(())
    }

    async fn execute_nlp_agent_tool(
        &mut self,
        call_name: &str,
        args: &Value,
        input: &TurnInput<'_>,
        activity: &mut ToolActivity,
    ) -> String {
        match call_name {
            "list_dir" => self.tool_list_dir(args, &input.repos),
            "read_file" => self.tool_read_file(args, &input.repos),
            "edit_file" => self.tool_edit_file(args, &input.repos, &mut activity.files),
            "search_text" => self.tool_search_text(args, &input.repos),
            "git_inspect" => self.tool_git_inspect(args, input),
            "workspace_action" => self.tool_workspace_action(args, input, activity),
            "write_file" => self.tool_write_file(args, &input.repos, &mut activity.files),
            "run_check" => self.tool_run_check(args, &input.repos).await,
            "manage_project_board" => self.tool_manage_project_board(args, &mut activity.outputs),
            "write_report" => self.tool_write_report(args, input, &mut activity.files),
            "run_roster_command" => {
                self.tool_run_roster_command(args, &mut activity.outputs)
                    .await
            }
            "start_sdlc_delivery" => {
                self.tool_start_sdlc_delivery(args, input, &mut activity.outputs)
                    .await
            }
            _ => Value::object(vec![("error", Value::string("Unknown tool"))]).json(),
        }
    }

    fn tool_git_inspect(&mut self, args: &Value, input: &TurnInput<'_>) -> String {
        let repos = &input.repos;
        let matched_repos = &input.matched_repos;
        let raw_repo = str_arg(args, "repo");
        let op = str_arg(args, "operation");
        let target_dir =
            self.resolve_agent_target(if raw_repo.is_empty() { "." } else { &raw_repo }, repos);
        if !raw_repo.is_empty()
            && let Err(error) = self.remember_explicit_workspace(&target_dir)
        {
            return self.block_tool(error);
        }
        if let Err(error) = self.approve_action(
            crate::shell::permissions::policy::Action::new(
                crate::shell::permissions::policy::Kind::Git,
                if op.is_empty() { "deep-audit" } else { &op },
            ),
            &format!(
                "Inspect Git {} in {}",
                if op.is_empty() { "deep-audit" } else { &op },
                target_dir.display()
            ),
        ) {
            return self.block_tool(error);
        }
        if op == "deep_audit" || op.is_empty() {
            let inspected;
            let targets = if let Some(found) = repos.iter().find(|r| {
                Path::new(&r.path) == target_dir || r.name.eq_ignore_ascii_case(&raw_repo)
            }) {
                std::slice::from_ref(found)
            } else if !matched_repos.is_empty() {
                matched_repos.as_slice()
            } else {
                inspected = inspect_git_repo(&target_dir, false);
                std::slice::from_ref(&inspected)
            };
            let audit = deep_inspect_repositories(
                targets,
                &self.environment,
                self.api_key_env().as_deref(),
            );
            return Value::object(vec![("audit", Value::string(&audit))]).json();
        }
        let git_args: &[&str] = match op.as_str() {
            "log" => &["log", "-n", "15", "--oneline", "--decorate"],
            "branches" => &["branch", "-a"],
            "worktrees" => &["worktree", "list"],
            "ls_files" | "ls-files" => &["ls-files"],
            "status" => &["status", "-sb"],
            _ => {
                return Value::object(vec![(
                    "error",
                    Value::string("Unknown Git inspection operation"),
                )])
                .json();
            }
        };
        let out_str = match read_workspace_git(&target_dir, git_args) {
            Ok(output) => output,
            Err(e) => return Value::object(vec![("error", Value::string(&e.message))]).json(),
        };
        let clipped: String = out_str
            .lines()
            .take(180)
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .take(10_000)
            .collect();
        Value::object(vec![
            ("repo", Value::string(&target_dir.display().to_string())),
            ("operation", Value::string(&op)),
            ("output", Value::string(&clipped)),
        ])
        .json()
    }

    fn tool_workspace_action(
        &mut self,
        args: &Value,
        input: &TurnInput<'_>,
        activity: &mut ToolActivity,
    ) -> String {
        let recursive = args
            .get("recursive")
            .is_some_and(|value| value == &Value::Boolean(true));
        let elevated = args
            .get("elevated")
            .is_some_and(|value| value == &Value::Boolean(true));
        let operation = str_arg(args, "operation");
        let source = str_arg(args, "source");
        let destination = str_arg(args, "destination");
        let resolve = |value: &str| {
            if value.is_empty() || self.workspace_context.is_none() {
                return value.to_owned();
            }
            self.resolve_agent_target(value, &input.repos)
                .display()
                .to_string()
        };
        let fields = crate::shell::local_tasks::ToolArgs {
            operation: operation.clone(),
            source: resolve(&source),
            destination: if operation == "git_worktree_add" && !destination.contains(['/', '\\']) {
                destination
            } else {
                resolve(&destination)
            },
            branch: str_arg(args, "branch"),
            content: str_arg(args, "content"),
            old: str_arg(args, "old"),
            new: str_arg(args, "new"),
            recursive,
            elevated,
        };
        let request = match crate::shell::local_tasks::Request::from_tool(&self.cwd, fields) {
            Ok(request) => request,
            Err(error) => return self.block_tool(error),
        };
        if request.read_only() {
            match request.outside_read(&self.cwd) {
                Ok(false) => match self.evaluate_actions(&request.permission_actions()) {
                    Ok(decision)
                        if decision.effect == crate::shell::permissions::policy::Effect::Deny =>
                    {
                        return self.block_tool(Error::new(
                            "PermissionDenied",
                            format!("Denied: {} ({})", decision.reason, decision.source),
                        ));
                    }
                    Ok(decision)
                        if decision.effect == crate::shell::permissions::policy::Effect::Allow =>
                    {
                        if let Some(path) = request.read_target().filter(|path| path.is_dir()) {
                            return Value::object(vec![
                                ("status", Value::string("error")),
                                ("path", Value::string(&path.display().to_string())),
                                (
                                    "error",
                                    Value::string("Read target is a directory; use list_dir (or git_inspect for Git state) instead."),
                                ),
                            ])
                            .json();
                        }
                        match request.execute_with_context(&self.cancellation.token()) {
                            Ok(result) => {
                                if let Some(context) = result.context {
                                    self.workspace_context = Some(context);
                                }
                                return Value::object(vec![
                                    ("status", Value::string("ok")),
                                    ("output", Value::string(&result.output)),
                                ])
                                .json();
                            }
                            Err(error) => return self.block_tool(error),
                        }
                    }
                    Ok(_) => {}
                    Err(error) => return self.block_tool(error),
                },
                Err(error) => return self.block_tool(error),
                Ok(true) => {}
            }
        }
        if !request.read_only() {
            self.pending_permission_ask = Some(input.user_text.to_owned());
        }
        match self.request_permission(crate::shell::permissions::PendingPermission::Workspace(
            request,
        )) {
            Ok(output) => {
                activity.outputs.push(output.clone());
                Value::object(vec![
                    ("status", Value::string("approval_required")),
                    ("prompt", Value::string(&output)),
                ])
                .json()
            }
            Err(error) => {
                self.pending_permission_ask = None;
                self.block_tool(error)
            }
        }
    }

    async fn tool_run_check(&mut self, args: &Value, repos: &[RepoEntry]) -> String {
        let raw_repo = str_arg(args, "repo");
        let cmd_kind = str_arg(args, "command");
        let target_dir =
            self.resolve_agent_target(if raw_repo.is_empty() { "." } else { &raw_repo }, repos);
        if !raw_repo.is_empty()
            && let Err(error) = self.remember_explicit_workspace(&target_dir)
        {
            return self.block_tool(error);
        }
        let check = match cmd_kind.as_str() {
            "git_status" | "status" => ProjectCheck::GitStatus,
            "node_build" | "build" => ProjectCheck::NodeBuild,
            "node_test" => match ProjectCheck::node_tests(&target_dir) {
                Ok(files) => ProjectCheck::NodeTest(files),
                Err(error) => return self.block_tool(error),
            },
            "cargo_test" | "cargo" => ProjectCheck::CargoTest,
            "python_test" | "pytest" => ProjectCheck::Pytest(Vec::new()),
            _ => {
                return Value::object(vec![("error", Value::string("Unsupported project check."))])
                    .json();
            }
        };
        match self.run_project_check(&target_dir, &check).await {
            Ok(result) => Value::object(vec![
                ("repo", Value::string(&target_dir.display().to_string())),
                ("exit_code", Value::Number(result.exit_code as f64)),
                ("output", Value::string(&result.output)),
            ])
            .json(),
            Err(error) if error.name == "CheckError" => {
                if let Err(display_error) = self.report_activity(
                    None,
                    &format!(
                        "Result: {} could not finish. {}",
                        check_label(check.name()),
                        error.message
                    ),
                ) {
                    return self.block_tool(display_error);
                }
                Value::object(vec![
                    ("status", Value::string("error")),
                    ("recoverable", Value::Boolean(true)),
                    ("repo", Value::string(&target_dir.display().to_string())),
                    ("error", Value::string(&error.message)),
                ])
                .json()
            }
            Err(error) => self.block_tool(error),
        }
    }

    async fn tool_run_roster_command(
        &mut self,
        args: &Value,
        command_outputs: &mut Vec<String>,
    ) -> String {
        let cmd = str_arg(args, "command");
        if !model_read_only_command(&cmd) {
            return Value::object(vec![(
                "error",
                Value::string("Only read-only shell commands are available to a model. Ask the operator to run other commands directly."),
            )])
            .json();
        }
        match Box::pin(self.dispatch_line(&cmd)).await {
            Ok(ShellAction::Continue(out)) => {
                command_outputs.push(out.clone());
                Value::object(vec![
                    ("command", Value::string(&cmd)),
                    ("output", Value::string(&out)),
                ])
                .json()
            }
            Ok(_) => Value::object(vec![("status", Value::string("ok"))]).json(),
            Err(e) => Value::object(vec![("error", Value::string(&e.message))]).json(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test(flavor = "current_thread")]
    async fn ordinary_planning_tools_cannot_start_settings_assistance()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::state::files;
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("settings-tool-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        let mut session = ShellSession::new(&root, &root, &env, false)?;
        let input = TurnInput {
            user_text: "Please turn off the status bar",
            prompt: String::new(),
            repos: Vec::new(),
            matched_repos: Vec::new(),
            evidence: String::new(),
            deliverables: Vec::new(),
            report: crate::shell::agent::input::Report::None,
            planning_only: true,
        };
        let call = |command: &str| {
            Value::object(vec![(
                "function",
                Value::object(vec![
                    ("name", Value::string("run_roster_command")),
                    (
                        "arguments",
                        Value::string(
                            &Value::object(vec![("command", Value::string(command))]).json(),
                        ),
                    ),
                ]),
            )])
        };
        let mut activity = ToolActivity::default();
        let mut messages = Vec::new();
        let proposal = "/settings propose statusbar off";
        assert!(!model_read_only_command(proposal));
        session.handle_permissions_command("allow Tool(settings:statusbar) --scope session")?;
        session
            .run_agent_tools(
                &input,
                &mut activity,
                &mut messages,
                &Value::Null,
                &[call(proposal), call("/settings assist turn off statusbar")],
                1,
            )
            .await?;
        assert_eq!(messages.len(), 3);
        assert!(
            messages[1..]
                .iter()
                .all(|message| message.json().contains("read-only"))
        );
        assert!(session.statusbar);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cargo_spawn_failure_is_a_recoverable_model_tool_result()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "roster-cargo-tool-failure-{}",
            crate::state::files::nonce()?
        ));
        let project = root.join("project");
        let bin = root.join("toolchains").join("stable").join("bin");
        crate::state::files::create_private_directories(&project)?;
        crate::state::files::create_private_directories(&bin)?;
        let cargo = bin.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        let rustc = bin.join(if cfg!(windows) { "rustc.exe" } else { "rustc" });
        fs::write(&cargo, "not an executable")?;
        fs::write(&rustc, "not an executable")?;
        let env = Value::object(vec![
            (
                "ROSTER_MACHINE_HOME",
                Value::string(&root.display().to_string()),
            ),
            ("RUSTUP_HOME", Value::string(&root.display().to_string())),
            ("ROSTER_CARGO", Value::string(&cargo.display().to_string())),
        ]);
        let mut session = ShellSession::new(&project, &root, &env, false)?;
        session.handle_permissions_command("allow Tool(check:cargo_test) --scope session")?;
        let output = session
            .tool_run_check(
                &Value::object(vec![
                    ("repo", Value::string(".")),
                    ("command", Value::string("cargo_test")),
                ]),
                &[],
            )
            .await;
        assert!(session.blocked_tool.is_none());
        assert!(output.contains("\"recoverable\":true"));
        assert!(output.contains("Cannot run cargo_test"));
        assert!(
            crate::shell::clean_display(session.display.get("agentPhase"), "")
                .starts_with("Result: Cargo tests could not finish.")
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
