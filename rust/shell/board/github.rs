use crate::Error;
use crate::json::Value;
use crate::shell::banner::run_banner_git;
use crate::text::Text;
use std::path::Path;
use std::process::Command as StdCommand;

pub(in crate::shell) fn resolve_gh_token() -> Option<String> {
    resolve_gh_token_for_owner(None)
}

pub(in crate::shell) fn resolve_gh_token_for_owner(owner: Option<&str>) -> Option<String> {
    for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return Some(val.trim().to_owned());
            }
        }
    }
    let mut candidate_users = Vec::new();
    if let Some(u) = owner.filter(|s| !s.trim().is_empty()) {
        candidate_users.push(u.trim());
    }
    if !candidate_users.contains(&"R4yHarris") {
        candidate_users.push("R4yHarris");
    }
    let gh_bins: &[&str] = if cfg!(windows) {
        &["gh"]
    } else {
        &["gh", "/mnt/c/Program Files/GitHub CLI/gh.exe"]
    };
    for user in candidate_users {
        for gh_bin in gh_bins {
            if let Some(tok) = StdCommand::new(gh_bin)
                .args(["auth", "token", "--user", user])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                return Some(tok);
            }
        }
    }
    for gh_bin in gh_bins {
        if let Some(tok) = StdCommand::new(gh_bin)
            .args(["auth", "token"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            return Some(tok);
        }
    }
    None
}

pub(super) fn run_gh_json(args: &[&str], cwd: Option<&Path>) -> Result<Value, Error> {
    let owner_hint = args
        .windows(2)
        .find_map(|pair| (pair[0] == "--owner").then_some(pair[1]));
    let mut cmd = StdCommand::new("gh");
    cmd.env("GH_PROMPT_DISABLED", "1").args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(tok) = resolve_gh_token_for_owner(owner_hint) {
        cmd.env("GH_TOKEN", tok);
    }
    let out = cmd
        .output()
        .map_err(|e| Error::new("Error", format!("gh command failed: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Error::new(
            "Error",
            format!(
                "gh {} failed: {}",
                args.first().unwrap_or(&""),
                stderr.trim()
            ),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    crate::json::parse(&Text::from(stdout.as_ref()))
}

pub(in crate::shell) fn resolve_board_owner_and_repo(root: &Path) -> (String, String) {
    if let Ok(origin) = run_banner_git(root, &["remote", "get-url", "origin"]) {
        if let Ok(slug) = crate::ask::github_repository(&origin) {
            if let Some((owner, _)) = slug.split_once('/') {
                return (owner.to_owned(), slug);
            }
        }
    }
    (
        "R4yHarris".to_owned(),
        "R4yHarris/github-agent-roster".to_owned(),
    )
}
