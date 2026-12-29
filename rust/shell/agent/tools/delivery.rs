use super::{TurnInput, str_arg};
use crate::domain;
use crate::json::Value;
use crate::shell::board::resolve_board_owner_and_repo;
use crate::shell::{
    ShellSession, create_project_board_card, format_project_board_view,
    normalize_and_validate_allowed_files, set_project_card_status,
};
use std::path::PathBuf;

impl ShellSession {
    pub(super) fn tool_manage_project_board(
        &mut self,
        args: &Value,
        command_outputs: &mut Vec<String>,
    ) -> String {
        let action = str_arg(args, "action").to_lowercase();
        let Some(proj_num) = domain::safe_integer(args.get("project_number")).filter(|n| *n > 0)
        else {
            return Value::object(vec![("error", Value::string("Supply a project number."))])
                .json();
        };
        let root = self.current_root();
        let (owner, repo_slug) = resolve_board_owner_and_repo(&root);
        if matches!(
            action.as_str(),
            "plan_board"
                | "create_cards"
                | "batch_create"
                | "create_card"
                | "add"
                | "move_card"
                | "move"
                | "set_status"
        ) {
            if let Err(e) = self.approve_action(
                crate::shell::permissions::policy::Action::new(
                    crate::shell::permissions::policy::Kind::Tool,
                    format!("board:{action}"),
                ),
                &format!(
                    "Change GitHub Project #{proj_num} for {repo_slug}: {}",
                    args.json()
                ),
            ) {
                return self.block_tool(e);
            }
        }
        match action.as_str() {
            "list" | "view" | "status" => match format_project_board_view(&owner, proj_num)
            {
                Ok(view) => {
                    command_outputs.push(view.clone());
                    Value::object(vec![
                        ("project_number", Value::Number(proj_num as f64)),
                        ("board", Value::string(&view)),
                    ])
                    .json()
                }
                Err(e) => Value::object(vec![("error", Value::string(&e.message))]).json(),
            },
            "plan_board" | "create_cards" | "batch_create" => {
                let Some(cards_arr) = args.get("cards").and_then(domain::items) else {
                    return Value::object(vec![(
                        "error",
                        Value::string("plan_board requires a cards array"),
                    )])
                    .json();
                };
                let mut created = Vec::new();
                for card_item in cards_arr {
                    let c_title = card_item
                        .get("title")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    if c_title.trim().is_empty() {
                        continue;
                    }
                    let c_body = card_item
                        .get("body")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let c_status = card_item
                        .get("status")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "Todo".to_owned());
                    if let Ok((inum, iurl)) = create_project_board_card(
                        &root, &owner, &repo_slug, proj_num, &c_title, &c_body, &c_status,
                    ) {
                        let msg = format!(
                            "Created issue #{inum} ({iurl}) on Project #{proj_num} [{c_status}]."
                        );
                        command_outputs.push(msg);
                        created.push(Value::object(vec![
                            ("issue_number", Value::Number(inum as f64)),
                            ("issue_url", Value::string(&iurl)),
                            ("title", Value::string(&c_title)),
                            ("status", Value::string(&c_status)),
                        ]));
                    }
                }
                Value::object(vec![
                    ("project_number", Value::Number(proj_num as f64)),
                    ("created_count", Value::Number(created.len() as f64)),
                    ("cards", Value::Array(created)),
                ])
                .json()
            }
            "create_card" | "add" => {
                let title = str_arg(args, "title");
                let body = str_arg(args, "body");
                let status_col = {
                    let s = str_arg(args, "status");
                    if s.is_empty() { "Todo".to_owned() } else { s }
                };
                if title.is_empty() {
                    return Value::object(vec![(
                        "error",
                        Value::string("create_card requires a non-empty title"),
                    )])
                    .json();
                }
                match create_project_board_card(
                    &root,
                    &owner,
                    &repo_slug,
                    proj_num,
                    &title,
                    &body,
                    &status_col,
                ) {
                    Ok((issue_num, issue_url)) => {
                        let msg = format!(
                            "Created issue #{issue_num} ({issue_url}) on Project #{proj_num} [{status_col}]."
                        );
                        command_outputs.push(msg.clone());
                        Value::object(vec![
                            ("issue_number", Value::Number(issue_num as f64)),
                            ("issue_url", Value::string(&issue_url)),
                            ("status", Value::string(&status_col)),
                            ("message", Value::string(&msg)),
                        ])
                        .json()
                    }
                    Err(e) => {
                        Value::object(vec![("error", Value::string(&e.message))]).json()
                    }
                }
            }
            "move_card" | "move" | "set_status" => {
                let issue_num = domain::safe_integer(args.get("issue_number")).unwrap_or(0);
                let status_col = str_arg(args, "status");
                if issue_num == 0 || status_col.is_empty() {
                    return Value::object(vec![(
                        "error",
                        Value::string("move_card requires issue_number and status"),
                    )])
                    .json();
                }
                match set_project_card_status(&owner, proj_num, issue_num, &status_col) {
                    Ok(()) => {
                        let msg = format!(
                            "Moved issue #{issue_num} on Project #{proj_num} to '{status_col}'."
                        );
                        command_outputs.push(msg.clone());
                        Value::object(vec![
                            ("issue_number", Value::Number(issue_num as f64)),
                            ("status", Value::string(&status_col)),
                            ("message", Value::string(&msg)),
                        ])
                        .json()
                    }
                    Err(e) => {
                        Value::object(vec![("error", Value::string(&e.message))]).json()
                    }
                }
            }
            _ => Value::object(vec![(
                "error",
                Value::string(
                    "Unknown manage_project_board action; use list, plan_board, create_card or move_card",
                ),
            )])
            .json(),
        }
    }

    pub(super) async fn tool_start_sdlc_delivery(
        &mut self,
        args: &Value,
        input: &TurnInput<'_>,
        command_outputs: &mut Vec<String>,
    ) -> String {
        let repos = &input.repos;
        let matched_repos = &input.matched_repos;
        let user_text = input.user_text;
        let raw_repo = str_arg(args, "repo");
        let outcome = str_arg(args, "outcome");
        let target_repo = if raw_repo.is_empty() {
            matched_repos
                .first()
                .map(|r| PathBuf::from(&r.path))
                .or_else(|| {
                    self.workspace_context
                        .as_ref()
                        .map(|context| context.target().to_path_buf())
                })
                .unwrap_or_else(|| self.current_root())
        } else {
            self.resolve_agent_target(&raw_repo, repos)
        };
        if !target_repo.join(".git").exists() {
            return Value::object(vec![(
                "error",
                Value::string("Select an existing Git repository for local delivery."),
            )])
            .json();
        }
        if !raw_repo.is_empty()
            && let Err(error) = self.remember_explicit_workspace(&target_repo)
        {
            return self.block_tool(error);
        }
        let raw_files = args
            .get("files_allowed")
            .and_then(domain::items)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_string()?.to_utf8().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let valid_files = normalize_and_validate_allowed_files(&target_repo, &raw_files);
        let Some(first_file) = valid_files.first() else {
            return Value::object(vec![(
                "error",
                Value::string(
                    "No valid worktree-relative files_allowed could be resolved for this repository; use list_dir or git_inspect(ls_files) first.",
                ),
            )])
            .json();
        };
        let raw_checks = args
            .get("acceptance_checks")
            .and_then(domain::items)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_string()?.to_utf8().ok())
                    .filter(|c| !c.trim().is_empty())
                    .take(4)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let checks = if raw_checks.is_empty() {
            vec![format!("{first_file} is updated to satisfy: {outcome}")]
        } else {
            raw_checks
        };
        let file_bullets = valid_files
            .iter()
            .map(|f| format!("- `{f}`"))
            .collect::<Vec<_>>()
            .join("\n");
        let check_bullets = checks
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n");
        let has_js = valid_files
            .iter()
            .any(|f| f.ends_with(".mjs") || f.ends_with(".js"));
        let esm_hint = if has_js {
            "\n\nNote for JavaScript tests: when testing a newly added ESM export in `tests/*.test.mjs`, place `import * as mod from '../src/...'` at module top level and call `mod.<fn>(...)` inside `test('...', ...)` so counterfactual evaluation at base fails inside the named test rather than at top-level import time."
        } else {
            ""
        };
        let structured_ask = format!(
            "{}\n\nOriginal request: {}{esm_hint}\n\n## Allowed Files\n{}\n\n## Acceptance checks\n{}\n",
            if outcome.is_empty() {
                user_text
            } else {
                &outcome
            },
            user_text,
            file_bullets,
            check_bullets
        );
        if target_repo != self.current_root() {
            if let Err(error) = self.approve_operation(&format!(
                "Start local delivery in {} for: {}",
                target_repo.display(),
                valid_files.join(", ")
            )) {
                return self.block_tool(error);
            }
        }
        let delivery = match self.deliver_slice(&target_repo, &structured_ask).await {
            Ok(delivery) => delivery,
            Err(error) => return self.block_tool(error),
        };
        let files = delivery
            .applied_files
            .iter()
            .map(|file| Value::string(file))
            .collect();
        let result = Value::object(vec![
            ("status", Value::string(delivery.status.as_str())),
            ("applied_files", Value::Array(files)),
            ("output", Value::string(&delivery.output)),
        ]);
        command_outputs.push(delivery.output);
        result.json()
    }
}
