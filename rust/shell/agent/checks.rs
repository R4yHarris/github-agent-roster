use crate::execution::policy::FULL_TEST_TIMEOUT_MS;
use crate::json::Value;
use crate::process::{self, FailureKind};
use crate::shell::environment::which_executable;
use crate::shell::{ShellSession, find_cargo_executable, find_node20_executable};
use crate::state::secure;
use crate::{Error, host};
use std::fs;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

pub(super) enum ProjectCheck {
    GitStatus,
    NodeBuild,
    NodeTest(Vec<String>),
    Pytest(Vec<String>),
    CargoTest,
}

pub(super) struct CheckResult {
    pub(super) exit_code: i32,
    pub(super) output: String,
}

pub(super) fn test_files(
    root: &Path,
    directories: &[&str],
    matches: fn(&str) -> bool,
) -> Result<Vec<String>, Error> {
    let mut files = Vec::new();
    for dir in directories {
        let path = root.join(dir);
        secure::check_components(&path)?;
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(secure::io_error("Find project tests", &path, error)),
        };
        for (index, entry) in entries.enumerate() {
            if index >= 1500 {
                return Err(secure::path_error(
                    &path,
                    "exceeds 1500 entries for automatic test discovery",
                ));
            }
            let entry = entry.map_err(|e| secure::io_error("Inspect project test", &path, e))?;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|name| matches(name)) else {
                continue;
            };
            let kind = entry
                .file_type()
                .map_err(|e| secure::io_error("Inspect project test", &entry.path(), e))?;
            if !kind.is_file() {
                return Err(secure::path_error(
                    &entry.path(),
                    "must be a regular test file",
                ));
            }
            files.push(format!("{dir}/{name}"));
        }
    }
    files.sort_unstable();
    Ok(files)
}

impl ProjectCheck {
    pub(super) fn node_tests(root: &Path) -> Result<Vec<String>, Error> {
        test_files(root, &["tests", "test"], |name| {
            name.ends_with(".test.mjs") || name.ends_with(".test.js")
        })
    }

    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::GitStatus => "git_status",
            Self::NodeBuild => "node_build",
            Self::NodeTest(_) => "node_test",
            Self::Pytest(_) => "pytest",
            Self::CargoTest => "cargo_test",
        }
    }

    fn command(&self, root: &Path, environment: &Value) -> Result<Command, Error> {
        let env = host::minimal_environment(environment)?;
        let program = |name: String| {
            let mut command = Command::new(name);
            command.current_dir(root).env_clear().envs(&env);
            command
        };
        let node = || program(find_node20_executable().unwrap_or_else(|| "node".to_owned()));
        Ok(match self {
            Self::GitStatus => {
                let mut git = program("git".to_owned());
                git.args([
                    "--no-optional-locks",
                    "-c",
                    "core.fsmonitor=false",
                    "status",
                    "-sb",
                ]);
                git
            }
            Self::NodeBuild => {
                let script = ["src/cli.mjs", "build.mjs"]
                    .into_iter()
                    .find(|name| root.join(name).is_file())
                    .unwrap_or("src/index.mjs");
                let mut build = node();
                build.arg(script);
                build
            }
            Self::NodeTest(files) => {
                let mut tests = node();
                tests.arg("--test").args(files);
                tests
            }
            Self::Pytest(files) => {
                let python = which_executable(if cfg!(windows) {
                    "python.exe"
                } else {
                    "python3"
                })
                .or_else(|| which_executable("python"))
                .unwrap_or_else(|| "python3".to_owned());
                let mut tests = program(python);
                tests
                    .env("PYTHONDONTWRITEBYTECODE", "1")
                    .env("PYTHONPATH", ".")
                    .args(["-B", "-m", "pytest", "-p", "no:cacheprovider"])
                    .args(files);
                tests
            }
            Self::CargoTest => {
                let mut tests =
                    program(find_cargo_executable().unwrap_or_else(|| "cargo".to_owned()));
                for name in ["CARGO_HOME", "RUSTUP_HOME"] {
                    if let Some(path) = host::selected_path(environment, name)? {
                        tests.env(name, path);
                    }
                }
                tests.args(["test", "--offline"]);
                tests
            }
        })
    }
}

impl ShellSession {
    pub(super) async fn run_project_check(
        &mut self,
        root: &Path,
        check: &ProjectCheck,
    ) -> Result<CheckResult, Error> {
        let token = self.cancellation.token();
        token.check()?;
        let name = check.name();
        if !matches!(check, ProjectCheck::GitStatus) {
            if self
                .config
                .get("tools")
                .and_then(|tools| tools.get("run_test"))
                == Some(&Value::Boolean(false))
            {
                return Err(Error::new(
                    "PermissionDenied",
                    "Project checks are disabled by tools.run_test.",
                ));
            }
            self.approve_action(
                crate::shell::permissions::policy::Action::new(
                    crate::shell::permissions::policy::Kind::Tool,
                    format!("check:{name}"),
                ),
                &format!("Execute project code: {name} in {}", root.display()),
            )?;
        }
        let mut command = check.command(root, &self.environment)?;
        let limits = process::Limits {
            timeout: Some(Duration::from_millis(FULL_TEST_TIMEOUT_MS)),
            ..process::Limits::default()
        };
        let result = process::execute(&mut command, limits, Some(&token)).await;
        let (exit_code, captured) = match result {
            Ok(out) => (0, out.captured),
            Err(failure) => match failure.kind {
                FailureKind::Exit(Some(code)) => (code, failure.captured),
                _ => {
                    let error = Error::new("CheckError", format!("Cannot run {name}: {failure}"));
                    return Err(match failure.code() {
                        Some(code) => error.coded(code),
                        None => error,
                    });
                }
            },
        };
        token.check()?;
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&captured.stdout),
            String::from_utf8_lossy(&captured.stderr)
        );
        let output = self.redact_text(&combined)?.chars().take(8000).collect();
        Ok(CheckResult { exit_code, output })
    }
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn project_checks_preserve_exit_status_and_respect_run_test_permissions()
-> Result<(), Box<dyn std::error::Error>> {
    let root =
        std::env::temp_dir().join(format!("roster-checks-{}", crate::state::files::nonce()?));
    crate::state::files::create_private_directories(&root)?;
    let env = Value::object(vec![("API_KEY", Value::string("private-example"))]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    let status = session
        .run_project_check(&root, &ProjectCheck::GitStatus)
        .await?;
    assert_ne!(status.exit_code, 0);
    assert!(!status.output.is_empty());
    assert!(
        std::process::Command::new("git")
            .current_dir(&root)
            .args(["init", "-q"])
            .status()?
            .success()
    );
    fs::write(root.join("private-example.txt"), "test")?;
    let status = session
        .run_project_check(&root, &ProjectCheck::GitStatus)
        .await?;
    assert_eq!(status.exit_code, 0);
    assert!(status.output.contains(".txt"));
    assert!(!status.output.contains("private-example"));
    crate::domain::put(
        &mut session.config,
        "tools",
        Value::object(vec![("run_test", Value::Boolean(false))]),
    )?;
    let denied = session
        .run_project_check(&root, &ProjectCheck::CargoTest)
        .await
        .err()
        .ok_or("Disabled project check executed")?;
    assert_eq!(denied.name, "PermissionDenied");
    assert!(denied.message.contains("tools.run_test"));
    session
        .cancellation
        .cancel(crate::cancel::Reason::Cancelled)?;
    let cancelled = session
        .run_project_check(&root, &ProjectCheck::GitStatus)
        .await
        .err()
        .ok_or("Cancelled check executed")?;
    assert_eq!(cancelled.code, Some("ROSTER_CANCELLED"));
    fs::remove_dir_all(root)?;
    Ok(())
}
