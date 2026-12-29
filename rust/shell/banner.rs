use crate::json::Value;
use crate::shell::clean_display;
use crate::shell::configuration::endpoint_host;
use crate::shell::render::ansi_paint;
use crate::{Error, config, domain, paths};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

pub const PRODUCT: &str = "github-agent-roster";

pub fn shell_name(env: Option<&Value>) -> String {
    let env_str = |key: &str| -> Option<String> {
        if let Some(env) = env {
            env.get(key)
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.trim().is_empty())
        } else {
            std::env::var(key).ok().filter(|s| !s.trim().is_empty())
        }
    };
    let base_lower = |path_str: &str| -> String {
        let name = path_str
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(path_str)
            .to_lowercase();
        name.strip_suffix(".exe").unwrap_or(&name).to_owned()
    };
    if let Some(shell) = env_str("SHELL") {
        return base_lower(&shell);
    }
    if env_str("PSModulePath").is_some() {
        return "powershell".to_owned();
    }
    if let Some(comspec) = env_str("ComSpec") {
        return base_lower(&comspec);
    }
    "-".to_owned()
}

pub fn format_banner(facts: &Value, color: bool) -> String {
    let field = |name: &str| ansi_paint(&clean_display(facts.get(name), "-"), "white", color);
    let warnings = facts
        .get("warnings")
        .and_then(domain::items)
        .map(|items| {
            items
                .iter()
                .map(|item| clean_display(Some(item), "-"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let warn_summary = if warnings.is_empty() {
        ansi_paint("none", "white", color)
    } else {
        ansi_paint(&warnings.len().to_string(), "warn", color)
    };
    let mut lines = vec![
        format!(
            "{}  {}",
            ansi_paint(PRODUCT, "label", color),
            field("version")
        ),
        format!(
            "{} {} \u{00b7} {} \u{00b7} {} \u{00b7} {}",
            ansi_paint("native", "label", color),
            field("platform"),
            field("shell"),
            field("cwd"),
            field("branch")
        ),
        format!(
            "{} {} \u{00b7} {} \u{00b7} {}",
            ansi_paint("endpoint", "label", color),
            field("endpoint"),
            field("model"),
            field("host")
        ),
        format!(
            "{} {} \u{00b7} {} {} \u{00b7} {} {warn_summary}",
            ansi_paint("contracts", "label", color),
            field("contracts"),
            ansi_paint("update", "label", color),
            field("update"),
            ansi_paint("warnings", "label", color),
        ),
    ];
    for warning in warnings {
        lines.push(ansi_paint(&warning, "warn", color));
    }
    format!("{}\n", lines.join("\n"))
}

pub(super) fn run_banner_git(cwd: &Path, args: &[&str]) -> Result<String, Error> {
    let git_exe = std::env::var_os("ROSTER_GIT")
        .or_else(|| std::env::var_os("ROSTER_TEST_GIT"))
        .map_or_else(|| PathBuf::from("git"), PathBuf::from);
    let mut cmd = StdCommand::new(git_exe);
    cmd.current_dir(cwd).env_clear().args(args);
    if let Some(git_dir) = paths::wsl_worktree_git_dir(cwd) {
        cmd.env("GIT_DIR", git_dir).env("GIT_WORK_TREE", cwd);
    }
    for key in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let out = cmd
        .output()
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    let text =
        String::from_utf8(out.stdout).map_err(|error| Error::new("Error", error.to_string()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Error::new("Error", "git returned empty output"));
    }
    Ok(trimmed.to_owned())
}

pub(super) fn current_branch(cwd: &Path) -> Result<String, Error> {
    let root = paths::resolve_project_root(cwd)?;
    if !root.join(".git").exists() && !root.join("HEAD").is_file() {
        return Ok("-".to_owned());
    }

    Ok(
        run_banner_git(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "-".to_owned()),
    )
}

fn revision_path(environment: &Value) -> Result<Option<PathBuf>, Error> {
    Ok(config::machine_config_root(Some(environment))?
        .map(|root| root.join(".roster").join("installed-revision")))
}

pub(crate) fn installed_revision(environment: &Value) -> Result<Option<String>, Error> {
    let Some(path) = revision_path(environment)? else {
        return Ok(None);
    };
    let parent = path
        .parent()
        .ok_or_else(|| Error::type_error("Installed revision requires a parent."))?;
    if !crate::state::secure::private_directory_if_present(parent)? {
        return Ok(None);
    }
    let Some(snapshot) = crate::state::secure::read(&path, 128)? else {
        return Ok(None);
    };
    if paths::file_information(&path)?.links != 1 {
        return Err(crate::state::secure::path_error(
            &path,
            "has multiple links",
        ));
    }
    let revision = std::str::from_utf8(&snapshot.bytes)
        .map_err(|_| Error::type_error("Installed revision must be UTF-8."))?
        .trim();
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::type_error(
            "Installed revision is malformed; run roster update to refresh it.",
        ));
    }
    Ok(Some(revision.to_owned()))
}

pub fn record_installed_revision(environment: &Value, installation: &Path) -> Result<(), Error> {
    let Some(path) = revision_path(environment)? else {
        return Ok(());
    };
    let revision = run_banner_git(installation, &["rev-parse", "HEAD"])?;
    if !matches!(revision.len(), 40 | 64) || !revision.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::type_error(
            "Installed revision is not a Git object ID.",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::type_error("Installed revision requires a parent."))?;
    crate::state::secure::private_directory(parent, true)?;
    crate::state::files::atomic_write_bytes(&path, format!("{revision}\n").as_bytes(), 128)?;
    crate::state::secure::sync_directory(parent)
}

pub fn installed_version(environment: &Value, installation: &Path) -> String {
    let revision = installed_revision(environment).ok().flatten();
    let args = if let Some(revision) = revision.as_deref() {
        vec!["describe", "--tags", "--always", revision]
    } else {
        vec!["describe", "--tags", "--always"]
    };
    run_banner_git(installation, &args).unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned())
}

fn cached_update_status(installation: &Path, environment: &Value) -> (String, Option<String>) {
    if run_banner_git(
        installation,
        &["rev-parse", "--verify", "refs/remotes/origin/main"],
    )
    .is_err()
    {
        return ("no cache (/update --check)".to_owned(), None);
    }
    let revision = match installed_revision(environment) {
        Ok(revision) => revision.unwrap_or_else(|| "HEAD".to_owned()),
        Err(error) => {
            return (
                "unknown".to_owned(),
                Some(format!(
                    "Installed revision check failed: {}.",
                    error.message
                )),
            );
        }
    };
    let counts = match run_banner_git(
        installation,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{revision}...refs/remotes/origin/main"),
        ],
    ) {
        Ok(counts) => counts,
        Err(error) => {
            return (
                "unknown".to_owned(),
                Some(format!(
                    "Update check failed: {}. Run /update --check to refresh.",
                    error.message
                )),
            );
        }
    };
    let mut parts = counts.split_whitespace();
    let (Some(local), Some(remote)) = (
        parts.next().and_then(|value| value.parse::<usize>().ok()),
        parts.next().and_then(|value| value.parse::<usize>().ok()),
    ) else {
        return (
            "unknown".to_owned(),
            Some(
                "Update check returned invalid cached Git counts. Run /update --check.".to_owned(),
            ),
        );
    };
    if remote > 0 && local == 0 {
        (
            "available".to_owned(),
            Some(format!(
                "Update available: cached origin/main is {remote} commit(s) ahead. Run /update or roster update."
            )),
        )
    } else if remote > 0 && local > 0 {
        (
            "diverged".to_owned(),
            Some("Update checkout diverged from cached origin/main. Preserve work and run /update --check.".to_owned()),
        )
    } else {
        ("current (cached)".to_owned(), None)
    }
}

pub fn collect_banner_facts(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    config_val: &Value,
) -> Value {
    let branch = current_branch(cwd).unwrap_or_else(|_| "-".to_owned());
    banner_for_branch(cwd, installation, environment, config_val, &branch)
}

pub(super) fn banner_for_branch(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    config_val: &Value,
    branch: &str,
) -> Value {
    let mut warnings = Vec::new();
    let revision = match installed_revision(environment) {
        Ok(revision) => revision,
        Err(error) => {
            warnings.push(Value::string(&format!(
                "Installed revision check failed: {}.",
                error.message
            )));
            None
        }
    };
    let version_args = if let Some(revision) = revision.as_deref() {
        vec!["describe", "--tags", "--always", revision]
    } else {
        vec!["describe", "--tags", "--always"]
    };
    let version = match run_banner_git(installation, &version_args) {
        Ok(v) => v,
        Err(_) => env!("CARGO_PKG_VERSION").to_owned(),
    };
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let sh = shell_name(Some(environment));
    let cwd_str = cwd.display().to_string();
    let llm = config_val.get("llm");
    let base_url = llm
        .and_then(|l| l.get("base_url"))
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.trim().is_empty());
    let model = llm
        .and_then(|l| l.get("model"))
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "-".to_owned());
    let host = base_url
        .as_deref()
        .and_then(endpoint_host)
        .unwrap_or_else(|| "-".to_owned());
    let endpoint = if base_url.is_some() {
        "configured"
    } else {
        "-"
    };
    let configured_contracts = environment
        .get("GITHUB_AGENT_CONTRACTS")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from);
    let contracts =
        match paths::resolve_contracts_path(installation, cwd, configured_contracts.as_deref()) {
            Ok(contracts_dir) => {
                match run_banner_git(&contracts_dir, &["describe", "--tags", "--always"]) {
                    Ok(desc) => desc,
                    Err(err) => {
                        warnings.push(Value::string(&format!(
                            "contracts check failed: {}",
                            err.message
                        )));
                        "-".to_owned()
                    }
                }
            }
            Err(err) => {
                warnings.push(Value::string(&format!(
                    "contracts check failed: {}",
                    err.message
                )));
                "-".to_owned()
            }
        };
    let (update, update_warning) = cached_update_status(installation, environment);
    if let Some(warning) = update_warning {
        let warning = Value::string(&warning);
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    Value::object(vec![
        ("version", Value::string(&version)),
        ("platform", Value::string(&platform)),
        ("shell", Value::string(&sh)),
        ("cwd", Value::string(&cwd_str)),
        ("branch", Value::string(branch)),
        ("endpoint", Value::string(endpoint)),
        ("model", Value::string(&model)),
        ("host", Value::string(&host)),
        ("contracts", Value::string(&contracts)),
        ("update", Value::string(&update)),
        ("warnings", Value::Array(warnings)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;
    use std::fs;

    fn git(root: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
        let executable = std::env::var_os("ROSTER_TEST_GIT")
            .or_else(|| std::env::var_os("ROSTER_GIT"))
            .unwrap_or_else(|| "git".into());
        let output = StdCommand::new(executable)
            .current_dir(root)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        Ok(())
    }

    #[test]
    fn cached_update_warning_is_offline_and_visible() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-banner-update-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        git(&root, &["init", "-b", "main", "--quiet"])?;
        git(
            &root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@local",
                "commit",
                "--allow-empty",
                "-m",
                "base",
                "--quiet",
            ],
        )?;
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        let environment = Value::object(Vec::new());
        assert_eq!(
            cached_update_status(&root, &environment).0,
            "current (cached)"
        );
        git(&root, &["checkout", "--quiet", "-b", "remote"])?;
        git(
            &root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@local",
                "commit",
                "--allow-empty",
                "-m",
                "remote",
                "--quiet",
            ],
        )?;
        git(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        git(&root, &["checkout", "--quiet", "main"])?;
        let (status, warning) = cached_update_status(&root, &environment);
        assert_eq!(status, "available");
        assert!(
            warning
                .as_deref()
                .is_some_and(|text| text.contains("1 commit(s) ahead"))
        );
        let facts = banner_for_branch(
            &root,
            &root,
            &Value::object(Vec::new()),
            &Value::object(Vec::new()),
            "main",
        );
        let banner = format_banner(&facts, false);
        assert!(banner.contains("update available"));
        assert!(banner.contains("Run /update or roster update"));
        let machine = root.join("machine");
        files::create_private_directories(&machine)?;
        let environment = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&machine.to_string_lossy()),
        )]);
        record_installed_revision(&environment, &root)?;
        let installed = run_banner_git(&root, &["rev-parse", "--short", "HEAD"])?;
        git(&root, &["checkout", "--quiet", "remote"])?;
        assert_eq!(cached_update_status(&root, &environment).0, "available");
        let facts = banner_for_branch(
            &root,
            &root,
            &environment,
            &Value::object(Vec::new()),
            "remote",
        );
        assert_eq!(
            facts
                .get("version")
                .and_then(Value::as_string)
                .and_then(|value| value.to_utf8().ok()),
            Some(installed)
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
