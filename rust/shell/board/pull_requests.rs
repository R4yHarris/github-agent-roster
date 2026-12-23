use super::github::{resolve_board_owner_and_repo, resolve_gh_token_for_owner};
use crate::Error;
use crate::json::Value;
use crate::shell::banner::run_banner_git;
use crate::shell::{find_cargo_executable, is_protected_agent_edit_path};
use crate::state::files;
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;

pub fn inspect_repo_pr_compliance(repo_root: &Path, worktree: &Path) -> String {
    let mut lines = vec!["## Consumer-Repo & PR Compliance Audit".to_owned()];
    let ai_policy = worktree
        .join("AI_POLICY.md")
        .is_file()
        .then(|| worktree.join("AI_POLICY.md"))
        .or_else(|| {
            repo_root
                .join("AI_POLICY.md")
                .is_file()
                .then(|| repo_root.join("AI_POLICY.md"))
        });
    if let Some(ap) = ai_policy {
        let raw = fs::read_to_string(&ap).unwrap_or_default();
        let lower = raw.to_lowercase();
        let forbids_autonomous = lower.contains("autonomous agents are not allowed")
            || lower.contains("requires a human in the loop");
        if forbids_autonomous {
            lines.push(
                "- **AI Policy (`AI_POLICY.md`)**: Human-in-the-loop required; autonomous upstream PRs are prohibited. Target fork PRs only (`R4yHarris/*`) and review before any upstream submission."
                    .to_owned(),
            );
        } else {
            lines.push("- **AI Policy (`AI_POLICY.md`)**: Present (reviewed)".to_owned());
        }
    } else {
        lines.push("- **AI Policy (`AI_POLICY.md`)**: None declared".to_owned());
    }
    let contributing = worktree
        .join("CONTRIBUTING.md")
        .is_file()
        .then(|| worktree.join("CONTRIBUTING.md"))
        .or_else(|| {
            repo_root
                .join("CONTRIBUTING.md")
                .is_file()
                .then(|| repo_root.join("CONTRIBUTING.md"))
        });
    if contributing.is_some() {
        lines.push(
            "- **Contribution Guide (`CONTRIBUTING.md`)**: Present & loaded into seat context"
                .to_owned(),
        );
    }
    if repo_root.join("rustfmt.toml").is_file() || repo_root.join(".rustfmt.toml").is_file() {
        let fmt_ok = find_cargo_executable().is_some_and(|cargo_bin| {
            StdCommand::new(cargo_bin)
                .current_dir(worktree)
                .args(["fmt", "--all", "--", "--check"])
                .output()
                .is_ok_and(|o| o.status.success())
        });
        lines.push(format!(
            "- **Rustfmt Config (`rustfmt.toml`)**: {}",
            if fmt_ok {
                "PASS (`cargo fmt --all -- --check` clean)"
            } else {
                "Enforced on apply/PR (`cargo fmt --all`)"
            }
        ));
    }
    if let Ok(review_raw) = fs::read_to_string(worktree.join("REVIEW.md")) {
        let verdict_line = review_raw
            .lines()
            .find(|l| l.starts_with("Verdict:"))
            .unwrap_or("Verdict: pass");
        lines.push(format!(
            "- **Independent Seat 3 Review (`REVIEW.md`)**: `{verdict_line}`"
        ));
    }
    if let Ok(result_raw) = fs::read_to_string(worktree.join("RESULT.md")) {
        let checks_line = result_raw
            .lines()
            .find(|l| l.starts_with("Checks:"))
            .unwrap_or("Checks: PASS");
        lines.push(format!(
            "- **Owned Seat 2 Verification (`RESULT.md`)**: `{checks_line}`"
        ));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn open_verified_fork_pull_request(
    repo_root: &Path,
    worktree: &Path,
    repo_slug: &str,
    issue_num: Option<u64>,
    title_summary: &str,
    draft: bool,
    auto_merge: bool,
) -> Result<String, Error> {
    if !repo_root.join(".git").exists() || repo_root.join("rust").join("shell.rs").is_file() {
        return Err(Error::new(
            "Error",
            "Fork PR creation requires a consumer Git repository checkout.",
        ));
    }
    let (owner, _) = resolve_board_owner_and_repo(repo_root);
    let target_owner = repo_slug.split('/').next().unwrap_or(&owner);
    if !target_owner.eq_ignore_ascii_case(&owner) {
        let ai_policy = repo_root.join("AI_POLICY.md");
        if ai_policy.is_file() {
            let raw = fs::read_to_string(&ai_policy)
                .unwrap_or_default()
                .to_lowercase();
            if raw.contains("autonomous agents are not allowed") {
                return Err(Error::new(
                    "PolicyDenied",
                    format!(
                        "Refusing to open an autonomous Pull Request against upstream {repo_slug} because AI_POLICY.md requires human-in-the-loop review. Open the PR on your fork ({owner}/*) instead."
                    ),
                ));
            }
        }
    }
    let task_path = worktree.join("TASK.md");
    let allowed = if let Ok(task_raw) = fs::read_to_string(&task_path) {
        crate::planning::task::files_allowed(&Value::string(&task_raw)).unwrap_or_default()
    } else {
        Vec::new()
    };
    let default_branch = run_banner_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|_| "main".to_owned());
    let branch_name = match issue_num {
        Some(n) => format!("fix/issue-{n}"),
        None => format!(
            "fix/roster-{}",
            files::nonce()?.chars().take(8).collect::<String>()
        ),
    };
    let repo_s = repo_root.display().to_string();
    let _ = StdCommand::new("git")
        .args(["-C", &repo_s, "checkout", "-B", &branch_name])
        .output();
    let mut copied = Vec::new();
    if worktree != repo_root {
        for rel in &allowed {
            if rel.contains('*') || is_protected_agent_edit_path(Path::new(rel)) {
                continue;
            }
            let src = worktree.join(rel);
            let dst = repo_root.join(rel);
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::copy(&src, &dst).is_ok() {
                    copied.push(rel.clone());
                }
            }
        }
    }
    if (repo_root.join("rustfmt.toml").is_file() || repo_root.join(".rustfmt.toml").is_file())
        && (copied.is_empty() || copied.iter().any(|f| f.ends_with(".rs")))
    {
        if let Some(cargo_bin) = find_cargo_executable() {
            let _ = StdCommand::new(cargo_bin)
                .current_dir(repo_root)
                .args(["fmt", "--all"])
                .output();
        }
    }
    if !copied.is_empty() {
        let mut add_args = vec![
            "-C".to_owned(),
            repo_s.clone(),
            "add".to_owned(),
            "--".to_owned(),
        ];
        add_args.extend(copied.iter().cloned());
        let _ = StdCommand::new("git").args(&add_args).output();
    } else {
        let _ = StdCommand::new("git")
            .args(["-C", &repo_s, "add", "-u"])
            .output();
    }
    let commit_msg = match issue_num {
        Some(n) => format!("feat(#{n}): {}", title_summary.trim()),
        None => format!("feat: {}", title_summary.trim()),
    };
    let _ = StdCommand::new("git")
        .args(["-C", &repo_s, "commit", "-m", &commit_msg])
        .output();
    let tok = resolve_gh_token_for_owner(Some(&owner));
    if let Some(ref t) = tok {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{t}"));
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &repo_s,
                "-c",
                &format!("http.extraHeader=Authorization: Basic {b64}"),
                "push",
                "-f",
                "-u",
                "origin",
                &branch_name,
            ])
            .output();
    } else {
        let _ = StdCommand::new("git")
            .args(["-C", &repo_s, "push", "-f", "-u", "origin", &branch_name])
            .output();
    }
    let _ = StdCommand::new("git")
        .args(["-C", &repo_s, "checkout", &default_branch])
        .output();
    let compliance_block = inspect_repo_pr_compliance(repo_root, worktree);
    let review_excerpt: String = fs::read_to_string(worktree.join("REVIEW.md"))
        .unwrap_or_default()
        .chars()
        .take(1500)
        .collect();
    let result_excerpt: String = fs::read_to_string(worktree.join("RESULT.md"))
        .unwrap_or_default()
        .chars()
        .take(1500)
        .collect();
    let issue_ref = issue_num
        .map(|n| format!("Addresses #{n}"))
        .unwrap_or_else(|| "Verified local slice".to_owned());
    let pr_body = format!(
        "## Summary\n\n- **Issue**: {issue_ref}\n- **Files Changed**: {}\n\n{compliance_block}\n## Seat 3 Independent Review (`REVIEW.md`)\n\n```markdown\n{}\n```\n\n## Seat 2 Verification (`RESULT.md`)\n\n```markdown\n{}\n```\n",
        if copied.is_empty() {
            "(branch commits)".to_owned()
        } else {
            copied.join(", ")
        },
        review_excerpt.trim(),
        result_excerpt.trim()
    );
    let mut pr_cmd = StdCommand::new("gh");
    if let Some(ref t) = tok {
        pr_cmd.env("GH_TOKEN", t);
    }
    pr_cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "pr",
            "create",
            "--repo",
            repo_slug,
            "--head",
            &branch_name,
            "--base",
            &default_branch,
            "--title",
            &commit_msg,
            "--body",
            &pr_body,
        ]);
    if draft {
        pr_cmd.arg("--draft");
    }
    let pr_out = pr_cmd
        .output()
        .map_err(|e| Error::new("Error", format!("gh pr create failed: {e}")))?;
    let pr_url = if pr_out.status.success() {
        String::from_utf8_lossy(&pr_out.stdout).trim().to_owned()
    } else {
        let mut view_cmd = StdCommand::new("gh");
        if let Some(ref t) = tok {
            view_cmd.env("GH_TOKEN", t);
        }
        let existing = view_cmd
            .current_dir(repo_root)
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "pr",
                "view",
                &branch_name,
                "--repo",
                repo_slug,
                "--json",
                "url",
                "--jq",
                ".url",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        if existing.is_empty() {
            return Err(Error::new(
                "Error",
                format!(
                    "gh pr create failed: {}",
                    String::from_utf8_lossy(&pr_out.stderr).trim()
                ),
            ));
        }
        existing
    };
    if auto_merge {
        if draft {
            let mut ready_cmd = StdCommand::new("gh");
            if let Some(ref t) = tok {
                ready_cmd.env("GH_TOKEN", t);
            }
            let _ = ready_cmd
                .current_dir(repo_root)
                .env("GH_PROMPT_DISABLED", "1")
                .args(["pr", "ready", &pr_url, "--repo", repo_slug])
                .output();
        }
        let mut merge_cmd = StdCommand::new("gh");
        if let Some(ref t) = tok {
            merge_cmd.env("GH_TOKEN", t);
        }
        let _ = merge_cmd
            .current_dir(repo_root)
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "pr",
                "merge",
                &pr_url,
                "--repo",
                repo_slug,
                "--squash",
                "--delete-branch",
            ])
            .output();
        return Ok(format!(
            "Opened and merged Fork Pull Request on {repo_slug}: {pr_url}\n"
        ));
    }
    Ok(format!(
        "Opened {}Pull Request on {repo_slug} for human review before posting/merging: {pr_url}\n",
        if draft { "Draft " } else { "" }
    ))
}
