use super::BoardDeliveryMode;
use super::github::{resolve_board_owner_and_repo, resolve_gh_token, resolve_gh_token_for_owner};
use super::projects::set_project_card_status;
use super::pull_requests::{inspect_repo_pr_compliance, open_verified_fork_pull_request};
use crate::json::Value;
use crate::shell::delivery::LocalDelivery;
use crate::shell::workspace::{auto_discover_question_files, discover_and_rank_issue_code_files};
use crate::shell::{
    NaturalLanguageTranslation, ShellSession, clean_display, normalize_and_validate_allowed_files,
};
use crate::text::Text;
use crate::{Error, domain};
use std::path::Path;
use std::process::Command as StdCommand;

impl ShellSession {
    pub(in crate::shell) async fn execute_issue_delivery_in_repo_with_mode(
        &mut self,
        issue_num: u64,
        target_root: Option<&Path>,
        target_repo_slug: Option<&str>,
        mode: BoardDeliveryMode,
    ) -> Result<LocalDelivery, Error> {
        let root = match target_root {
            Some(r) => r.to_path_buf(),
            None => self.resolve_target_repo_root(""),
        };
        self.cancellation.token().check()?;
        let mut cmd = StdCommand::new("gh");
        if let Some(tok) = resolve_gh_token() {
            cmd.env("GH_TOKEN", tok);
        }
        cmd.env("GH_PROMPT_DISABLED", "1").args([
            "issue",
            "view",
            &issue_num.to_string(),
            "--json",
            "title,body,state,url",
        ]);
        if let Some(slug) = target_repo_slug.filter(|s| !s.is_empty()) {
            cmd.args(["--repo", slug]);
        }
        let out = cmd
            .current_dir(&root)
            .output()
            .map_err(|e| Error::new("Error", format!("gh issue view #{issue_num} failed: {e}")))?;
        if !out.status.success() {
            let err_s = String::from_utf8_lossy(&out.stderr);
            return Err(Error::new(
                "Error",
                format!("gh issue view #{issue_num} failed: {}", err_s.trim()),
            ));
        }
        let val = crate::json::parse(&Text::from(String::from_utf8_lossy(&out.stdout).as_ref()))?;
        let state = clean_display(val.get("state"), "");
        if !state.eq_ignore_ascii_case("OPEN") {
            return Err(Error::new(
                "IssueClosed",
                format!("GitHub issue #{issue_num} is not open ({state})."),
            ));
        }
        let title = clean_display(val.get("title"), "");
        let body = val
            .get("body")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let mut combined: String = if body.trim().is_empty() {
            title.clone()
        } else {
            format!("{title}\n\n{body}")
        }
        .chars()
        .filter(|&c| c == '\n' || c == '\r' || c == '\t' || (!c.is_control() && c != '\x7f'))
        .collect();
        if !root.join("rust").join("shell.rs").is_file() {
            if let Ok(mut reqs) =
                crate::planning::intake::requirements(&Value::string(&combined), true)
            {
                if !reqs.explicit {
                    let mut inferred = reqs.files.clone();
                    let is_html_report = inferred.iter().any(|f| f.ends_with(".html"))
                        && regex_lite::Regex::new(r"(?i)\b(?:html5?\s+report|review\b|\.html\b)")
                            .is_ok_and(|re| re.is_match(&combined));
                    let is_doc_update = regex_lite::Regex::new(
                        r"(?i)\b(?:document\b|update\s+(?:`?readme\.md`?|`?docs/))",
                    )
                    .is_ok_and(|re| re.is_match(&combined))
                        && !regex_lite::Regex::new(
                            r"(?i)\b(?:add\s+and\s+export|export\s+(?:a\s+)?function|implement\s+(?:a\s+)?function)\b",
                        )
                        .is_ok_and(|re| re.is_match(&combined));
                    if is_html_report {
                        inferred.retain(|f| f.ends_with(".html"));
                    } else if is_doc_update
                        && inferred
                            .iter()
                            .any(|f| f.ends_with(".md") || f.ends_with(".html"))
                    {
                        inferred.retain(|f| f.ends_with(".md") || f.ends_with(".html"));
                    } else {
                        let ranked =
                            discover_and_rank_issue_code_files(&root, &combined, &inferred);
                        if !ranked.is_empty() {
                            inferred = ranked;
                        }
                    }
                    let mut llm_checks: Vec<String> = Vec::new();
                    self.ensure_reachable_fleet_endpoint(&root);
                    if inferred.is_empty() {
                        if let Some(NaturalLanguageTranslation::DeliveryTask {
                            files,
                            checks,
                            ..
                        }) = self
                            .translate_natural_language_with_llm(&combined, &root)
                            .await?
                        {
                            inferred = files;
                            llm_checks = checks;
                        }
                    }
                    if inferred.is_empty() {
                        inferred = auto_discover_question_files(&root, &combined);
                    }
                    if inferred.is_empty() && root.join("README.md").is_file() {
                        inferred.push("README.md".to_owned());
                    }
                    let valid_inferred = normalize_and_validate_allowed_files(&root, &inferred);
                    if !valid_inferred.is_empty() {
                        let bullets = valid_inferred
                            .iter()
                            .map(|f| format!("- `{f}`"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let checks_block = if is_html_report {
                            valid_inferred
                                .iter()
                                .map(|f| {
                                    format!(
                                        "- {f} is created and fulfills the requested repository review and evaluation"
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else if !llm_checks.is_empty() {
                            llm_checks
                                .iter()
                                .take(6)
                                .map(|c| {
                                    format!(
                                        "- {}",
                                        c.replace('`', "").trim_start_matches("- ").trim()
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else {
                            let short_title: String =
                                title.replace('`', "").chars().take(160).collect();
                            format!("- {short_title}")
                        };
                        combined.push_str(&format!(
                            "\n\n## Allowed Files\n{bullets}\n\n## Acceptance checks\n{checks_block}\n"
                        ));
                        if let Ok(updated) =
                            crate::planning::intake::requirements(&Value::string(&combined), true)
                        {
                            reqs = updated;
                        }
                    }
                } else if !combined.to_lowercase().contains("acceptance check")
                    && !combined.to_lowercase().contains("acceptance criteria")
                {
                    let short_title: String = title.replace('`', "").chars().take(160).collect();
                    combined.push_str(&format!("\n\n## Acceptance checks\n- {short_title}\n"));
                }
                let is_native =
                    crate::execution::policy::requires_native(&reqs.files).unwrap_or(false);
                let is_docs = crate::execution::policy::docs_only(&reqs.files).unwrap_or(false);
                let has_test = reqs.files.iter().any(|f| {
                    f.starts_with("tests/")
                        || f.starts_with("test/")
                        || f.contains(".test.")
                        || crate::execution::substance::is_test_file(f).unwrap_or(false)
                });
                let has_js = reqs.files.iter().any(|f| f.ends_with(".mjs"));
                if reqs.explicit
                    && !reqs.files.is_empty()
                    && !is_native
                    && !is_docs
                    && !has_test
                    && root.join("package.json").is_file()
                {
                    let auto_test = format!("tests/issue_{issue_num}.test.mjs");
                    if let Some(pos) = combined.find("## Acceptance") {
                        combined.insert_str(pos, &format!("- `{auto_test}`\n\n"));
                    } else {
                        combined.push_str(&format!("\n- `{auto_test}`\n"));
                    }
                    combined.push_str(&format!(
                        "\n- `{auto_test}` uses `node:test`, `node:assert/strict`, and `node:fs` (`fs.readFileSync` inside `test(...)`) to verify the deliverables and `node --test` exits 0\n"
                    ));
                }
                if has_js {
                    let esm_hint = "\n\nNote for JavaScript tests: when testing a newly added ESM export in `tests/*.test.mjs`, place `import * as mod from '../src/...'` at module top level and call `mod.<fn>(...)` inside `test('...', ...)` so counterfactual evaluation at base fails inside the named test rather than at top-level import time.\n";
                    if let Some(pos) = combined.find("## Allowed Files") {
                        combined.insert_str(pos, esm_hint);
                    } else if let Some(pos) = combined.find("## Files allowed") {
                        combined.insert_str(pos, esm_hint);
                    } else {
                        combined.push_str(esm_hint);
                    }
                }
            }
        }
        self.save_slice(&root, &combined)?;
        self.last_issue = Some(issue_num);
        domain::put(&mut self.display, "issue", Value::Number(issue_num as f64))?;
        if mode == BoardDeliveryMode::DirectTrunk {
            return self.execute_local_ask_delivery_in_root(&root).await;
        }
        let mut delivery = self.run_in_worktree(&root).await?;
        if delivery.status != crate::delivery::Status::Verified {
            return Ok(delivery);
        }
        self.cancellation.token().check()?;
        let wt = &delivery.worktree;
        if let BoardDeliveryMode::ForkPullRequest { draft, auto_merge } = mode {
            let (_, default_slug) = resolve_board_owner_and_repo(&root);
            let slug = target_repo_slug
                .filter(|s| !s.is_empty())
                .unwrap_or(&default_slug);
            delivery.output.push_str(&open_verified_fork_pull_request(
                &root,
                wt,
                slug,
                Some(issue_num),
                &title,
                draft,
                auto_merge,
            )?);
        } else {
            delivery
                .output
                .push_str(&inspect_repo_pr_compliance(&root, wt));
            delivery.output.push_str(&format!(
                "Staged in worktree {} for human review before posting (use `/review --pr` or `/review --draft-pr` to open a fork PR).\n",
                wt.display()
            ));
        }
        Ok(delivery)
    }
}

pub(super) fn post_issue_delivery_comment(
    repo_root: &Path,
    owner: &str,
    repo_slug: &str,
    issue_number: u64,
    delivery_summary: &str,
) -> Result<(), Error> {
    let comment_body = format!(
        "Delivered and verified by `github-agent-roster` (3-seat `planner -> coder -> reviewer`).\n\n```text\n{}\n```",
        delivery_summary.trim()
    );
    let issue_s = issue_number.to_string();
    let mut comment_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        comment_cmd.env("GH_TOKEN", tok);
    }
    let _ = comment_cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "issue",
            "comment",
            &issue_s,
            "--repo",
            repo_slug,
            "--body",
            &comment_body,
        ])
        .output();
    Ok(())
}

pub(super) fn close_issue_and_mark_board_done(
    repo_root: &Path,
    owner: &str,
    repo_slug: &str,
    project_number: u64,
    issue_number: u64,
    delivery_summary: &str,
) -> Result<(), Error> {
    let _ =
        post_issue_delivery_comment(repo_root, owner, repo_slug, issue_number, delivery_summary);
    let issue_s = issue_number.to_string();
    let mut close_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        close_cmd.env("GH_TOKEN", tok);
    }
    let _ = close_cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args(["issue", "close", &issue_s, "--repo", repo_slug])
        .output();
    set_project_card_status(owner, project_number, issue_number, "Done")
}
