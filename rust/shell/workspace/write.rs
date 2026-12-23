use super::discovery::{
    DriveEntry, RepoEntry, discover_drives, discover_repositories, resolve_inventory_target_path,
};
use super::inspect::deep_inspect_repositories;
use super::report::{in_requested_directory, render_markdown_as_html_report, wants_html_report};
use crate::json::Value;
use crate::shell::ShellSession;
use crate::shell::agent::collect_workspace_file_map;
use crate::shell::chat::{TextTask, text_request};
use crate::{Error, domain};
use std::path::Path;

impl ShellSession {
    pub(in crate::shell) async fn execute_direct_workspace_file_task(
        &mut self,
        text: &str,
        suggested_file: Option<&str>,
        summary_hint: Option<&str>,
    ) -> Result<String, Error> {
        let drives = discover_drives(&self.cwd, &self.environment);
        let repos = discover_repositories(&self.cwd, &self.environment);
        self.write_workspace_report(text, suggested_file, summary_hint, &drives, repos)
            .await
    }

    pub(super) async fn write_workspace_report(
        &mut self,
        text: &str,
        suggested_file: Option<&str>,
        summary_hint: Option<&str>,
        drives: &[DriveEntry],
        mut repos: Vec<RepoEntry>,
    ) -> Result<String, Error> {
        self.begin_phase("drafting")?;
        let mut target_path = resolve_inventory_target_path(text, &self.cwd, &self.environment);
        if let Some(sf) = suggested_file.filter(|s| !s.is_empty() && !s.contains("..")) {
            if target_path.file_name().and_then(|n| n.to_str())
                == Some("DEV_DRIVES_AND_REPOSITORIES.md")
                && !text
                    .to_lowercase()
                    .contains("dev_drives_and_repositories.md")
            {
                let clean_name = Path::new(sf)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("OUTPUT.md");
                if let Some(parent) = target_path.parent() {
                    target_path = parent.join(clean_name);
                }
            }
        }

        let local_files = collect_workspace_file_map(&self.cwd);
        let matched_repos = self.targets_with_attachments(text, &mut repos);
        let deep_evidence = if !matched_repos.is_empty() {
            deep_inspect_repositories(
                &matched_repos,
                &self.environment,
                self.api_key_env().as_deref(),
            )
        } else {
            String::new()
        };

        let generated_body = if self.has_configured_endpoint() {
            let request = self.report_request(
                text,
                &target_path,
                drives,
                &repos,
                &local_files,
                &deep_evidence,
            )?;
            self.complete_text(TextTask::Report, &request).await?
        } else {
            None
        };
        self.cancellation.token().check()?;
        if wants_html_report(text)
            && target_path
                .extension()
                .and_then(|e| e.to_str())
                .is_none_or(|e| !e.eq_ignore_ascii_case("html"))
        {
            let stem = matched_repos
                .first()
                .map(|r| {
                    r.name
                        .split('-')
                        .next()
                        .unwrap_or(&r.name)
                        .to_ascii_uppercase()
                })
                .unwrap_or_else(|| "REPOSITORY".to_owned());
            if let Some(parent) = target_path.parent() {
                target_path = parent.join(format!("{stem}_REPORT.html"));
            }
        }

        let content = match generated_body {
            Some(llm_doc) if !deep_evidence.is_empty() => {
                format!(
                    "{llm_doc}\n\n---\n\n## Appendix: Automated Repository Inspection Evidence\n\n{deep_evidence}"
                )
            }
            Some(llm_doc) => llm_doc,
            None if !deep_evidence.is_empty() => {
                let title = summary_hint.unwrap_or(text);
                format!("# {title}\n\n{deep_evidence}")
            }
            None => {
                let title = summary_hint.unwrap_or(text);
                let mut fallback = format!("# {title}\n\n");
                fallback.push_str(&format!("- **Directory**: `{}`\n", self.cwd.display()));
                if !local_files.is_empty() {
                    fallback.push_str("\n## Workspace Files\n\n");
                    for f in &local_files {
                        fallback.push_str(&format!("- `{f}`\n"));
                    }
                }
                fallback
            }
        };
        let file_body = if target_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
        {
            let repo_label = matched_repos
                .first()
                .map(|r| r.name.as_str())
                .unwrap_or("Repository");
            render_markdown_as_html_report(repo_label, &content, &deep_evidence)
        } else {
            content
        };
        let target_path =
            in_requested_directory(target_path, text, &matched_repos, "COMPLIANCE_REPORT.md");
        let final_content = self.write_text_output(&target_path, &file_body)?;
        domain::put(&mut self.display, "state", Value::string("passed"))?;
        self.redact_text(&format!(
            "Translated natural language -> Direct workspace file delivery\nWrote file: {}\n\n{}",
            target_path.display(),
            final_content
        ))
    }

    fn report_request(
        &self,
        text: &str,
        target_path: &Path,
        drives: &[DriveEntry],
        repos: &[RepoEntry],
        local_files: &[String],
        deep_evidence: &str,
    ) -> Result<Value, Error> {
        let repo_list_summary = repos
            .iter()
            .take(24)
            .map(|r| {
                format!(
                    "- {} ({}) at `{}` [branch `{}`, {}, modified {}]",
                    r.name, r.kind, r.path, r.branch, r.state, r.modified_utc
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let is_compliance_audit = regex_lite::Regex::new(
            r"(?i)\b(?:compli(?:ant|ance)|security\s+and\s+sdlc|sdlc\s+standards|vulnerability\s+audit|security\s+audit)\b",
        )
        .map_err(|e| Error::new("Error",e.to_string()))?
        .is_match(text);
        let structure_instructions = if is_compliance_audit {
            "Include:\n1. Executive Summary & Overall Compliance Scorecard Table\n2. Critical & High-Severity Security and Secret-Hygiene Findings (with exact file paths)\n3. Repository-by-Repository Architecture, Code Quality & Testing Assessment\n4. CI/CD, SDLC Governance & Branch Hygiene Gaps\n5. Prioritized Remediation Roadmap (P0 Immediate, P1 Short-Term, P2 Medium-Term)"
        } else {
            "Structure the document with clear headings, concrete technical details, exact file paths/signatures, and actionable specifications tailored directly to the user's request. Do not add unrelated compliance scorecards unless requested."
        };
        let ctx_prompt = format!(
            "User request:\n{text}\n\nWorking directory: {}\nTarget output file: {}\nFiles in working directory: {}\nDiscovered drives ({}): {}\nDiscovered Git repositories ({}):\n{}\n\nDeep Repository Inspection Evidence:\n{}\n\nWrite a comprehensive, deeply technical, evidence-grounded Markdown document for `{}` that directly fulfills the user's request.\n{structure_instructions}",
            self.cwd.display(),
            target_path.display(),
            if local_files.is_empty() {
                "-".to_owned()
            } else {
                local_files.join(", ")
            },
            drives.len(),
            drives
                .iter()
                .map(|d| format!("{} ({})", d.mount, d.free_gib))
                .collect::<Vec<_>>()
                .join(", "),
            repos.len(),
            repo_list_summary,
            if deep_evidence.is_empty() {
                "(No specific target repository matched; use workspace overview)"
            } else {
                deep_evidence
            },
            target_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("OUTPUT.md")
        );
        Ok(text_request(
            "You are a Principal Software Architect, Application Security Auditor, and SDLC Compliance Engineer. Author a thorough, board-ready, evidence-grounded Markdown report based strictly on the supplied repository inspection evidence. Cite real file paths, configurations, workflows, and defects found in the inspected repositories; never output generic placeholder templates or invent unsupported version tables. Output only the Markdown document without outer code fences.",
            &ctx_prompt,
        ))
    }
}
