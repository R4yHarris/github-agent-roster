mod delivery;
mod files;

use super::checks::ProjectCheck;
use super::context::canonical_tool_call_signature;
use super::input::TurnInput;
use super::translation::model_read_only_command;
use crate::json::Value;
use crate::shell::session::Verbosity;
use crate::shell::workspace::{inspect_git_repo, read_workspace_git};
use crate::shell::{
    RepoEntry, ShellAction, ShellSession, deep_inspect_repositories, strip_vt_only,
};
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
                let guard_msg = format!(
                    "Identical tool call '{call_name}' with the same arguments was already executed in this turn. Do not repeat identical tool calls; inspect a different path/range or synthesize your final response now."
                );
                let error = Value::object(vec![("repetition_guard", Value::string(&guard_msg))]);
                messages.push(call.response(&error.json()));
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
            if self.verbosity == Verbosity::Verbose {
                self.agent_progress(&format!(
                    "Running tool: {}",
                    self.redact_text(&strip_vt_only(&status_label))?
                ));
            }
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
