use super::input::{Report, TurnInput};
use super::tools::ToolActivity;
use crate::json::Value;
use crate::shell::workspace::in_requested_directory;
use crate::shell::{ShellSession, render_markdown_as_html_report};
use crate::state::secure;
use crate::{Error, domain};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn synthesis_request(input: &TurnInput<'_>, messages: &[Value]) -> Value {
    let mut collected_tool_evidence = String::new();
    for msg in messages {
        if domain::is_text(msg.get("role"), "tool") {
            let tname = msg
                .get("name")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_else(|| "tool".to_owned());
            let tcontent = msg
                .get("content")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default();
            if !tcontent.is_empty() && collected_tool_evidence.len() < 48_000 {
                let snip: String = tcontent.chars().take(6000).collect();
                collected_tool_evidence
                    .push_str(&format!("\n### Tool Output (`{tname}`)\n{snip}\n"));
            }
        }
    }
    let synth_user = if input.planning_only {
        format!(
            "{}\n\nAdditional Tool Inspection Evidence:\n{collected_tool_evidence}\n\nReturn a bounded implementation plan grounded in the supplied repository evidence. Include current state, a first executable slice with allowed files and acceptance checks, dependencies, blockers and the next operator action. Do not claim implementation or tests ran. Output only Markdown, without tool calls.",
            input.prompt
        )
    } else {
        format!(
            "{}\n\nAdditional Tool Inspection Evidence:\n{collected_tool_evidence}\n\nWrite the complete, self-contained, deeply technical Markdown report fulfilling the user's request in a single response (covering repository structure, supported features & functionality, outstanding items, and quality, security & maintainability evaluations and numeric scores out of 100). Output ONLY the Markdown document; do not emit <tool_call> tags, function calls, or raw HTML tags.",
            input.prompt
        )
    };
    let system = if input.planning_only {
        "You are Roster's planning seat. Inspect only supplied evidence and produce a bounded plan for an unscoped Ask. Never claim that code, tests, delivery or publication completed. Output only Markdown."
    } else {
        "You are Roster, a Principal Software Architect, Application Security Auditor, and SDLC Compliance Engineer. Author a thorough, board-ready, evidence-grounded Markdown report based strictly on the supplied repository inspection evidence and tool outputs. Cite real file paths, configurations, workflows, and policies found in the repository. Output only pure Markdown without any <tool_call> tags or tool invocations."
    };
    let grace_messages = vec![
        Value::object(vec![
            ("role", Value::string("system")),
            ("content", Value::string(system)),
        ]),
        Value::object(vec![
            ("role", Value::string("user")),
            ("content", Value::string(&synth_user)),
        ]),
    ];
    Value::object(vec![
        ("messages", Value::Array(grace_messages)),
        ("max_tokens", Value::Number(4096.0)),
    ])
}

impl ShellSession {
    pub(super) fn finish_agent_turn(
        &mut self,
        input: &TurnInput<'_>,
        activity: ToolActivity,
        mut final_text: Option<String>,
    ) -> Result<Option<String>, Error> {
        let ToolActivity {
            files: mut wrote_files,
            trace: tool_trace,
            outputs: command_outputs,
            ..
        } = activity;
        if let Some(first_written) = wrote_files.first().filter(|_| final_text.is_none()) {
            if let Ok(written_body) = fs::read_to_string(first_written) {
                final_text = Some(written_body.trim().to_owned());
            }
        }
        if final_text.is_none() && input.planning_only {
            if self.pending_clarification.is_some() {
                return Ok(Some(
                    "Planning only: the model did not return a bounded plan. No implementation or publication started. Reply with a named first slice, allowed files and acceptance checks; /clarify cancel keeps the workspace unchanged.\n".to_owned(),
                ));
            }
            let root = input
                .matched_repos
                .first()
                .map(|repo| PathBuf::from(&repo.path))
                .unwrap_or_else(|| self.cwd.clone());
            let clarification = self.request_clarification(
                &root,
                input.user_text.to_owned(),
                crate::shell::ask::AskMode::Explicit,
            )?;
            return Ok(Some(format!(
                "Planning only: repository evidence was inspected, but the model did not return a bounded plan. No implementation or publication started.\n{clarification}"
            )));
        }
        if final_text.is_none() && !input.evidence.is_empty() {
            final_text = Some(input.evidence.clone());
        }

        domain::put(&mut self.display, "lastTestName", Value::Null)?;
        if input.planning_only && final_text.is_some() && self.pending_clarification.is_some() {
            self.clear_clarification()?;
        }
        let Some(reply) = final_text else {
            if !command_outputs.is_empty() {
                let joined = command_outputs.join("\n");
                self.remember_turn(
                    input.user_text,
                    &tool_trace.join(", "),
                    &joined,
                    self.turn_target_repo(input),
                )?;
                domain::put(&mut self.display, "state", Value::string("passed"))?;
                return self.redact_text(&joined).map(Some);
            }
            return Ok(None);
        };
        let reply = self.finish_report(input, &mut wrote_files, reply)?;
        let mut header = String::new();
        if input.planning_only {
            header.push_str(
                "Planning only: no implementation or publication started. Review the proposed first slice before authorizing delivery.\n",
            );
        }
        if !tool_trace.is_empty() {
            header.push_str(&format!(
                "Agent tools executed ({}): {}\n",
                tool_trace.len(),
                tool_trace.join(" -> ")
            ));
        }
        for wf in &wrote_files {
            header.push_str(&format!("Wrote file: {}\n", wf.display()));
        }
        for cmd_out in &command_outputs {
            header.push_str(cmd_out);
            if !header.ends_with('\n') {
                header.push('\n');
            }
        }
        if !header.is_empty() {
            header.push('\n');
        }

        self.remember_turn(
            input.user_text,
            &tool_trace.join(", "),
            &reply,
            self.turn_target_repo(input),
        )?;

        domain::put(&mut self.display, "state", Value::string("passed"))?;
        let combined = format!("{header}{reply}\n");
        Ok(Some(self.redact_text(&combined)?))
    }

    fn turn_target_repo(&self, input: &TurnInput<'_>) -> Option<String> {
        let matched = input.matched_repos.first()?;
        if let Some(context) = &self.workspace_context
            && (crate::shell::session::same_workspace_path(
                Path::new(&matched.path),
                &context.repository,
            ) || context.worktree.as_deref().is_some_and(|path| {
                crate::shell::session::same_workspace_path(Path::new(&matched.path), path)
            }))
        {
            return self.active_workspace_name();
        }
        Some(matched.name.clone())
    }

    fn finish_report(
        &mut self,
        input: &TurnInput<'_>,
        wrote_files: &mut Vec<PathBuf>,
        mut reply: String,
    ) -> Result<String, Error> {
        let user_text = input.user_text;
        let matched_repos = &input.matched_repos;
        let deep_initial_evidence = input.evidence.as_str();
        if input.report == Report::None {
            return Ok(reply);
        }
        let wants_html_report = input.report == Report::Html;
        let repo_label = matched_repos
            .first()
            .map_or("Repository", |repo| repo.name.as_str());
        let mut has_html_written = false;
        if wants_html_report {
            for wf in wrote_files.iter() {
                if wf
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_none_or(|e| !e.eq_ignore_ascii_case("html"))
                {
                    continue;
                }
                has_html_written = true;
                let existing =
                    fs::read_to_string(wf).map_err(|e| secure::io_error("Read report", wf, e))?;
                let trimmed = existing.trim_start();
                if !trimmed.starts_with("<!DOCTYPE")
                    && !trimmed.starts_with("<!doctype")
                    && !trimmed.starts_with("<html")
                {
                    let upgraded = render_markdown_as_html_report(
                        repo_label,
                        &existing,
                        deep_initial_evidence,
                    );
                    self.write_text_output(wf, &upgraded)?;
                }
            }
        }

        if wrote_files.is_empty() || (wants_html_report && !has_html_written) {
            let default_name = if let Some(first) = matched_repos.first() {
                let stem = first
                    .name
                    .split('-')
                    .next()
                    .unwrap_or(&first.name)
                    .to_ascii_uppercase();
                if wants_html_report {
                    format!("{stem}_REPORT.html")
                } else {
                    format!("{stem}_COMPLIANCE_REPORT.md")
                }
            } else if wants_html_report {
                "REPOSITORY_REPORT.html".to_owned()
            } else {
                "COMPLIANCE_REPORT.md".to_owned()
            };
            let mut target_path = self.resolve_session_report_path(user_text);
            if target_path.file_name().and_then(|n| n.to_str())
                == Some("DEV_DRIVES_AND_REPOSITORIES.md")
                && !user_text
                    .to_lowercase()
                    .contains("dev_drives_and_repositories.md")
            {
                if let Some(parent) = target_path.parent() {
                    target_path = parent.join(&default_name);
                }
            }
            if wants_html_report
                && target_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_none_or(|e| !e.eq_ignore_ascii_case("html"))
            {
                if let Some(parent) = target_path.parent() {
                    target_path = parent.join(&default_name);
                }
            }
            let target_path =
                in_requested_directory(target_path, user_text, matched_repos, &default_name);
            if wants_html_report {
                let html =
                    render_markdown_as_html_report(repo_label, &reply, deep_initial_evidence);
                self.write_text_output(&target_path, html.trim_end())?;
            } else {
                if !deep_initial_evidence.is_empty() && !reply.contains("## Appendix:") {
                    reply.push_str(
                        "\n\n---\n\n## Appendix: Automated Repository Inspection Evidence\n\n",
                    );
                    reply.push_str(deep_initial_evidence);
                }
                self.write_text_output(&target_path, reply.trim_end())?;
            }
            wrote_files.push(target_path);
        }
        Ok(reply)
    }
}
