use crate::state::secure;
use crate::{Error, paths};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command as StdCommand;

pub(in crate::shell) fn read_workspace_git(root: &Path, args: &[&str]) -> Result<String, Error> {
    let mut command = if let Some(rest) = root
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\wsl.localhost\Ubuntu\"))
    {
        let mut command = StdCommand::new("wsl.exe");
        command
            .args(["-d", "Ubuntu", "--", "git", "--no-optional-locks", "-C"])
            .arg(format!("/{}", rest.replace('\\', "/")));
        command
    } else {
        let mut command = StdCommand::new("git");
        command
            .args([
                "--no-optional-locks",
                "-c",
                "safe.directory=*",
                "-c",
                "core.autocrlf=false",
                "-C",
            ])
            .arg(root);
        command
    };
    let output = command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .map_err(|e| crate::state::secure::io_error("Inspect Git repository", root, e))?;
    if !output.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "Git inspection failed for {} ({})",
                root.display(),
                output.status
            ),
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| Error::new("Error", error.to_string()))
}

pub(super) fn tracked_files(root: &Path) -> Vec<String> {
    let Ok(list) = read_workspace_git(root, &["ls-files"]) else {
        return Vec::new();
    };
    list.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn add_missing_ignores(path: &Path, extra: &[&str]) -> Result<bool, Error> {
    let required = [
        ".roster/",
        ".roster/locks/run.lock",
        ".roster/runs/session.log",
        ".worktrees/",
        ".roster-state/",
        "/ASSIGNMENT.md",
        "/TASK.md",
        "/RECIPE.yml",
        "/ESTIMATE.md",
        "/CONTEXT.md",
        "/RESULT.md",
        "/REVIEW.md",
        "/PLAN.md",
        "/RESEARCH.md",
    ];
    let existing = match secure::read(path, 1024 * 1024)? {
        Some(snapshot) => {
            if paths::file_information(path)?.links != 1 {
                return Err(secure::path_error(path, "must be a single-link file"));
            }
            String::from_utf8(snapshot.bytes)
                .map_err(|_| secure::path_error(path, "must contain valid UTF-8"))?
        }
        None => String::new(),
    };
    let lines = existing
        .lines()
        .map(str::trim)
        .collect::<std::collections::BTreeSet<_>>();
    let mut suffix = String::new();
    for pattern in required.iter().chain(extra) {
        if !lines.contains(pattern) {
            suffix.push_str(pattern);
            suffix.push('\n');
        }
    }
    if suffix.is_empty() {
        return Ok(false);
    }
    if !existing.is_empty() && !existing.ends_with('\n') {
        suffix.insert(0, '\n');
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(suffix.as_bytes()))
        .map_err(|e| secure::io_error("Update ignore rules", path, e))?;
    Ok(true)
}

pub fn ensure_repo_git_exclude(repo_root: &Path) -> Result<bool, Error> {
    if !repo_root.join(".git").exists() {
        return Ok(false);
    }
    let info = paths::repository_paths(repo_root)?.common_dir.join("info");
    secure::check_components(&info)?;
    fs::create_dir_all(&info)
        .map_err(|e| secure::io_error("Create Git info directory", &info, e))?;
    add_missing_ignores(&info.join("exclude"), &["/target/", "/SELF_REVIEW.md"])
}

pub fn bootstrap_greenfield_repo(repo_root: &Path) -> Result<bool, Error> {
    if !repo_root.join(".git").exists() || repo_root.join("rust").join("shell.rs").is_file() {
        return Ok(false);
    }
    ensure_repo_git_exclude(repo_root)?;
    let has_head = StdCommand::new("git")
        .current_dir(repo_root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .map_err(|e| secure::io_error("Check Git HEAD", repo_root, e))?
        .status
        .success();
    if has_head {
        return Ok(false);
    }
    let mut changed = add_missing_ignores(
        &repo_root.join(".gitignore"),
        &[
            "ROSTER-POLICY-NOTE.md",
            "roster.config.example.yml",
            "node_modules/",
            ".env",
            ".env.*",
            "*.pem",
            "*.key",
        ],
    )?;
    let agents_path = repo_root.join("AGENTS.md");
    if !agents_path
        .try_exists()
        .map_err(|e| secure::io_error("Check guidance", &agents_path, e))?
    {
        let default_agents = "# AGENTS.md\n\n## Repository Guidelines\n\n- Keep all deliverables self-contained, accessible, and well-tested.\n- Never commit secrets, tokens, `.env` files, or private keys.\n- Verify changes with `node --test` when JavaScript tests are present.\n";
        secure::write_exclusive(&agents_path, default_agents.as_bytes())?;
        changed = true;
    }
    Ok(changed)
}
