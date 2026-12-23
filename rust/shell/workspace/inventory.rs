use super::discovery::{
    DriveEntry, RepoEntry, discover_drives, discover_repositories, resolve_inventory_target_path,
};
use super::inspect::deep_inspect_repositories;
use super::targets::match_target_repositories;
use crate::json::Value;
use crate::shell::ShellSession;
use crate::shell::chat::{TextTask, text_request};
use crate::{Error, domain};
use std::path::Path;

impl ShellSession {
    pub(in crate::shell) async fn execute_workspace_inventory(
        &mut self,
        text: &str,
        allow_write: bool,
    ) -> Result<String, Error> {
        self.begin_phase("drafting")?;
        self.last_ask_text = Some(text.to_owned());

        let drives = discover_drives(&self.cwd, &self.environment);
        let repos = discover_repositories(&self.cwd, &self.environment);
        let matched = match_target_repositories(text, &repos, &self.cwd);
        let is_deep_audit = regex_lite::Regex::new(
            r"(?i)\b(?:complian\w*|audit|security|sdlc|quality|analysis|analy[sz]e|gaps?|assess\w*|dig\s+into)\b",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?
        .is_match(text);

        let wants_file = allow_write && regex_lite::Regex::new(
            r"(?i)\b(?:markdown|\.md\b|file|report|place\s+it|save\s+it|write\s+it|make\s+me\s+a)\b",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?
        .is_match(text);

        let drive_inventory = regex_lite::Regex::new(r"(?i)\bdrives\b.*\brepos(?:itories)?\b")
            .map_err(|e| Error::new("Error", e.to_string()))?
            .is_match(text);
        if (is_deep_audit || (!drive_inventory && !matched.is_empty())) && wants_file {
            let default_report_name = if let Some(first) = matched.first() {
                let stem = first
                    .name
                    .split('-')
                    .next()
                    .unwrap_or(&first.name)
                    .to_ascii_uppercase();
                format!("{stem}_COMPLIANCE_REPORT.md")
            } else {
                "COMPLIANCE_REPORT.md".to_owned()
            };
            return self
                .write_workspace_report(text, Some(&default_report_name), None, &drives, repos)
                .await;
        }

        if wants_file {
            let llm_summary = self
                .try_summarize_inventory_with_llm(text, &drives, &repos)
                .await?;
            let report_md = render_workspace_inventory_markdown(
                text,
                &self.cwd,
                &drives,
                &repos,
                llm_summary.as_deref(),
            );
            let target_path = resolve_inventory_target_path(text, &self.cwd, &self.environment);
            let report_md = self.write_text_output(&target_path, &report_md)?;
            let mut out = format!(
                "Wrote markdown report: {}\nDrives discovered: {} | Git repositories/worktrees discovered: {}\n\n{}",
                target_path.display(),
                drives.len(),
                repos.len(),
                report_md
            );
            if !out.ends_with('\n') {
                out.push('\n');
            }
            domain::put(&mut self.display, "state", Value::string("passed"))?;
            return self.redact_text(&out);
        }

        let answer = match self
            .answer_workspace_query_with_llm(text, &drives, &repos, &matched)
            .await?
        {
            Some(llm_ans) => llm_ans,
            None => render_targeted_workspace_answer(text, &self.cwd, &drives, &repos),
        };
        let mut out = answer;
        if !out.ends_with('\n') {
            out.push('\n');
        }
        self.cancellation.token().check()?;
        domain::put(&mut self.display, "state", Value::string("passed"))?;
        self.redact_text(&out)
    }

    async fn answer_workspace_query_with_llm(
        &mut self,
        ask_text: &str,
        drives: &[DriveEntry],
        repos: &[RepoEntry],
        matched: &[RepoEntry],
    ) -> Result<Option<String>, Error> {
        if !self.has_configured_endpoint() {
            return Ok(None);
        }
        let mut sorted_repos = repos.iter().collect::<Vec<_>>();
        sorted_repos.sort_by_key(|a| std::cmp::Reverse(a.modified_epoch));

        let drive_lines = drives
            .iter()
            .map(|d| {
                format!(
                    "- {} ({}) | total={} | free={} | used={} | dev_roots={}",
                    d.mount,
                    d.kind,
                    d.total_gib,
                    d.free_gib,
                    d.used_pct,
                    if d.dev_roots.is_empty() {
                        "-".to_owned()
                    } else {
                        d.dev_roots.join(", ")
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let repo_lines = sorted_repos
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let wts = if r.linked_worktrees.is_empty() {
                    "none".to_owned()
                } else {
                    r.linked_worktrees.join(", ")
                };
                format!(
                    "{}. {} | kind={} | path={} | branch={} | state={} | modified_utc={} (epoch={}) | last_commit={} | linked_worktrees=[{}] | remote={}",
                    idx + 1,
                    r.name,
                    r.kind,
                    r.path,
                    r.branch,
                    r.state,
                    r.modified_utc,
                    r.modified_epoch,
                    r.last_commit,
                    wts,
                    r.remote
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let deep_evidence = if !matched.is_empty() {
            deep_inspect_repositories(matched, &self.environment, self.api_key_env().as_deref())
        } else {
            String::new()
        };

        let user_payload = format!(
            "Current working directory: {}\n\nDiscovered Drives / Mounts:\n{}\n\nDiscovered Git Repositories & Worktrees (pre-sorted in descending order from most recently modified #1 to oldest):\n{}\n\n{}\nUser question / request:\n{}",
            self.cwd.display(),
            drive_lines,
            repo_lines,
            if deep_evidence.is_empty() {
                String::new()
            } else {
                format!("Deep Target Repository Inspection Evidence:\n{deep_evidence}\n")
            },
            ask_text
        );

        let request = text_request(
            "You are Roster, an intelligent software engineering and workspace orchestrator CLI. Answer the user's specific question or request directly, accurately, and concisely using the live discovered drive, repository, worktree, and modification-timestamp data provided. Filter, group, or sort the repositories exactly as the user asked (for example, only repositories on a specific drive/directory, which repositories have linked worktrees, the single most recently modified repository directory, or a ranked list in descending order of modification time). Do not dump unrelated boilerplate.",
            &user_payload,
        );
        self.complete_text(TextTask::InventoryAnswer, &request)
            .await
    }

    async fn try_summarize_inventory_with_llm(
        &mut self,
        ask_text: &str,
        drives: &[DriveEntry],
        repos: &[RepoEntry],
    ) -> Result<Option<String>, Error> {
        if !self.has_configured_endpoint() {
            return Ok(None);
        }
        let drive_summary = drives
            .iter()
            .map(|d| {
                format!(
                    "{} ({}, free {} / {})",
                    d.mount, d.kind, d.free_gib, d.total_gib
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let repo_summary = repos
            .iter()
            .take(20)
            .map(|r| format!("{} [{} | {}] at {}", r.name, r.branch, r.state, r.path))
            .collect::<Vec<_>>()
            .join("; ");
        let prompt = format!(
            "User request: {ask_text}\nDiscovered drives: {drive_summary}\nDiscovered repositories ({} total): {repo_summary}\nWrite a concise 2-sentence executive summary of the development drives and repository state.",
            repos.len()
        );
        let request = text_request(
            "Provide a concise 2-sentence plain-text executive summary of the discovered development drives and Git repositories. Do not use markdown headings or code fences.",
            &prompt,
        );
        self.complete_text(TextTask::InventorySummary, &request)
            .await
    }
}

pub fn render_workspace_inventory_markdown(
    ask_text: &str,
    cwd: &Path,
    drives: &[DriveEntry],
    repos: &[RepoEntry],
    llm_summary: Option<&str>,
) -> String {
    let platform = if cfg!(windows) {
        "Windows"
    } else if Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || std::env::var_os("WSL_DISTRO_NAME").is_some()
    {
        "WSL 2 (Linux)"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    };
    let mut md = String::new();
    md.push_str("# Development Drives & Git Repositories Inventory\n\n");
    md.push_str(&format!("- **Environment**: {platform}\n"));
    md.push_str(&format!("- **Working Directory**: `{}`\n", cwd.display()));
    md.push_str(&format!(
        "- **Discovered Drives / Mounts**: {}\n",
        drives.len()
    ));
    md.push_str(&format!(
        "- **Discovered Git Repositories & Worktrees**: {}\n\n",
        repos.len()
    ));

    if let Some(summary) = llm_summary {
        md.push_str("## Executive Summary\n\n");
        md.push_str(summary);
        md.push_str("\n\n");
    } else {
        md.push_str("## Overview\n\n");
        md.push_str(&format!(
            "Scanned development drives and workspace roots for: _{}_\n\n",
            ask_text.replace('\n', " ")
        ));
    }

    md.push_str("## Development Drives & Filesystem Mounts\n\n");
    md.push_str(
        "| Mount / Drive | Type | Total Capacity | Free Space | Used | Active Dev Roots |\n",
    );
    md.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for d in drives {
        let roots = if d.dev_roots.is_empty() {
            "-".to_owned()
        } else {
            d.dev_roots
                .iter()
                .map(|r| format!("`{r}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        md.push_str(&format!(
            "| `{}` | {} | {} | {} | {} | {} |\n",
            d.mount, d.kind, d.total_gib, d.free_gib, d.used_pct, roots
        ));
    }
    md.push('\n');

    md.push_str("## Git Repositories & Worktrees\n\n");
    if repos.is_empty() {
        md.push_str("_No Git repositories found in the scanned roots._\n");
    } else {
        md.push_str("| Repository | Kind | Branch | State | Last Modified (UTC) | Latest Commit | Path | Remote |\n");
        md.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
        for r in repos {
            let commit_clean = r.last_commit.replace('|', "/");
            md.push_str(&format!(
                "| **{}** | {} | `{}` | {} | `{}` | {} | `{}` | `{}` |\n",
                r.name, r.kind, r.branch, r.state, r.modified_utc, commit_clean, r.path, r.remote
            ));
        }
    }
    md
}

pub fn render_targeted_workspace_answer(
    ask_text: &str,
    cwd: &Path,
    drives: &[DriveEntry],
    repos: &[RepoEntry],
) -> String {
    let lower = ask_text.to_lowercase();
    let mut filtered = repos.to_vec();

    if let Some(caps) = regex_lite::Regex::new(r"(?i)\b([a-z])\s*(?:drive|:\\)\b")
        .ok()
        .and_then(|re| re.captures(ask_text))
    {
        if let Some(letter) = caps.get(1).and_then(|m| m.as_str().chars().next()) {
            let win_prefix = format!("{}:\\", letter.to_ascii_uppercase());
            let wsl_prefix = format!("/mnt/{}/", letter.to_ascii_lowercase());
            let drive_matches = filtered
                .iter()
                .filter(|r| {
                    r.path
                        .to_uppercase()
                        .starts_with(&win_prefix.to_uppercase())
                        || r.path.to_lowercase().starts_with(&wsl_prefix)
                })
                .cloned()
                .collect::<Vec<_>>();
            if !drive_matches.is_empty() {
                filtered = drive_matches;
            }
        }
    } else if lower.contains("this wsl directory") || lower.contains("current directory") {
        let cwd_prefix = cwd.display().to_string();
        let cwd_matches = filtered
            .iter()
            .filter(|r| r.path.starts_with(&cwd_prefix))
            .cloned()
            .collect::<Vec<_>>();
        if !cwd_matches.is_empty() {
            filtered = cwd_matches;
        }
    }

    let wants_most_recent_single = regex_lite::Regex::new(
        r"(?i)\b(?:which|what)\b.*\b(?:most\s+recently|latest)\b.*\b(?:modif\w*|updated|changed|touched)\b|\b(?:modif\w*|updated|changed)\s+most\s+recently\b",
    )
    .is_ok_and(|re| re.is_match(ask_text))
        && !lower.contains("list out")
        && !lower.contains("descending");

    let wants_sorted_recent = regex_lite::Regex::new(
        r"(?i)\b(?:descending|most\s+recently\s+modif\w*|order\s+of\s+.*modif\w*|by\s+.*modif\w*)\b",
    )
    .is_ok_and(|re| re.is_match(ask_text));

    let wants_worktrees = regex_lite::Regex::new(r"(?i)\b(?:working\s+trees?|worktrees?)\b")
        .is_ok_and(|re| re.is_match(ask_text));

    filtered.sort_by_key(|a| std::cmp::Reverse(a.modified_epoch));

    if wants_most_recent_single {
        if let Some(top) = filtered.first() {
            return format!(
                "Most recently modified repository directory:\n- **{}** (`{}`)\n  - **Last Modified**: `{}`\n  - **Kind**: {} | **Branch**: `{}` | **State**: {}\n  - **Latest Commit**: {}\n",
                top.name,
                top.path,
                top.modified_utc,
                top.kind,
                top.branch,
                top.state,
                top.last_commit
            );
        }
    }

    if wants_sorted_recent {
        let mut out = String::from(
            "Repositories in descending order of most recently modified:\n\n| # | Repository | Kind | Last Modified (UTC) | Branch | State | Path |\n| --- | --- | --- | --- | --- | --- | --- |\n",
        );
        for (idx, r) in filtered.iter().enumerate() {
            out.push_str(&format!(
                "| {} | **{}** | {} | `{}` | `{}` | {} | `{}` |\n",
                idx + 1,
                r.name,
                r.kind,
                r.modified_utc,
                r.branch,
                r.state,
                r.path
            ));
        }
        return out;
    }

    if wants_worktrees {
        let mut out = format!("Repositories and Working Trees in `{}`:\n\n", cwd.display());
        for r in &filtered {
            if r.kind == "Repository" {
                let wt_info = if r.linked_worktrees.is_empty() {
                    "no linked worktrees".to_owned()
                } else {
                    format!(
                        "{} linked worktree(s): {}",
                        r.linked_worktrees.len(),
                        r.linked_worktrees
                            .iter()
                            .map(|w| format!("`{w}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                out.push_str(&format!(
                    "- **{}** (`{}`) — branch `{}` ({}) — {}\n",
                    r.name, r.path, r.branch, r.state, wt_info
                ));
            } else {
                out.push_str(&format!(
                    "- **{}** [Worktree] (`{}`) — branch `{}` ({})\n",
                    r.name, r.path, r.branch, r.state
                ));
            }
        }
        return out;
    }

    let mut out = String::new();
    out.push_str("| Repository | Kind | Branch | State | Last Modified (UTC) | Path |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for r in &filtered {
        out.push_str(&format!(
            "| **{}** | {} | `{}` | {} | `{}` | `{}` |\n",
            r.name, r.kind, r.branch, r.state, r.modified_utc, r.path
        ));
    }
    if filtered.is_empty() && !drives.is_empty() {
        out.push_str("\nNo repositories matched the filter.\n");
    }
    out
}
