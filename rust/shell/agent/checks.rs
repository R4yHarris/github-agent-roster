use crate::execution::policy::FULL_TEST_TIMEOUT_MS;
use crate::json::Value;
use crate::process::{self, FailureKind};
use crate::shell::environment::which_executable;
use crate::shell::{ShellSession, find_node20_executable};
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

pub(super) fn check_label(name: &str) -> &str {
    match name {
        "cargo" | "cargo_test" => "Cargo tests",
        "node_build" | "build" => "Node build",
        "node_test" => "Node tests",
        "pytest" | "python_test" => "Python tests",
        "git_status" | "status" => "Git status",
        _ => name,
    }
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

    fn command(&self, root: &Path, environment: &Value) -> Result<(Command, Vec<String>), Error> {
        let env = host::minimal_environment(environment)?;
        let program = |name: String| {
            let mut command = Command::new(name);
            command.current_dir(root).env_clear().envs(&env);
            command
        };
        let node = || program(find_node20_executable().unwrap_or_else(|| "node".to_owned()));
        let command = match self {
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
                let toolchain = crate::update::toolchain::resolve(environment).map_err(|error| {
                    let detail = error
                        .message
                        .replace(" The previous Roster binary is unchanged.", "");
                    Error::new(
                        "CheckError",
                        format!(
                            "Cannot run cargo_test: no usable installed Cargo/rustc toolchain was found. Install Rust with rustup or set ROSTER_CARGO and RUSTUP_HOME; /doctor can inspect readiness. {}",
                            detail
                        ),
                    )
                })?;
                let mut tests = Command::new(&toolchain.cargo);
                tests.current_dir(root).env_clear().envs(&env);
                toolchain.configure_project(tests.as_std_mut(), environment)?;
                tests.args(["test", "--offline"]);
                return Ok((tests, toolchain.warnings));
            }
        };
        Ok((command, Vec::new()))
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
            self.approve_project_check(name, root)?;
        }
        let (mut command, warnings) = check.command(root, &self.environment)?;
        for warning in &warnings {
            self.agent_progress(&format!("Cargo setup: {warning}"));
        }
        let executable = command
            .as_std()
            .get_program()
            .to_string_lossy()
            .into_owned();
        if matches!(check, ProjectCheck::CargoTest) {
            self.agent_progress(&format!("Using installed Cargo: {executable}"));
        }
        let limits = process::Limits {
            timeout: Some(Duration::from_millis(FULL_TEST_TIMEOUT_MS)),
            ..process::Limits::default()
        };
        let label = check_label(name);
        self.report_activity(
            None,
            &format!("Action: Running {label} in {}", root.display()),
        )?;
        let result = process::execute(&mut command, limits, Some(&token)).await;
        let (exit_code, captured) = match result {
            Ok(out) => (0, out.captured),
            Err(failure) => match failure.kind {
                FailureKind::Exit(Some(code)) => (code, failure.captured),
                _ => {
                    let detail = failure
                        .source
                        .as_ref()
                        .map(|error| format!(" ({error})"))
                        .unwrap_or_default();
                    let hint = if matches!(check, ProjectCheck::CargoTest)
                        && matches!(failure.kind, FailureKind::Spawn)
                    {
                        " Check the installed Cargo/rustc paths or use /doctor; no test was started."
                    } else {
                        ""
                    };
                    let warnings = if warnings.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", warnings.join(" "))
                    };
                    let error = Error::new(
                        "CheckError",
                        format!(
                            "Cannot run {name} using {executable}: {failure}{detail}.{hint}{warnings}"
                        ),
                    );
                    return Err(match failure.code() {
                        Some(code) => error.coded(code),
                        None => error,
                    });
                }
            },
        };
        token.check()?;
        let outcome = if exit_code == 0 { "passed" } else { "failed" };
        self.report_activity(
            None,
            &format!("Result: {label} {outcome} (exit {exit_code})."),
        )?;
        let combined = format!(
            "{}{}{}",
            if warnings.is_empty() {
                String::new()
            } else {
                format!("{}\n", warnings.join("\n"))
            },
            String::from_utf8_lossy(&captured.stdout),
            String::from_utf8_lossy(&captured.stderr)
        );
        let combined = if cfg!(windows)
            && matches!(check, ProjectCheck::CargoTest)
            && combined.contains("link.exe")
            && combined.contains("not found")
        {
            format!(
                "Cargo started, but the Windows MSVC linker is unavailable. Install Visual Studio Build Tools with C++ support or configure a valid linker; Roster did not change global PATH.\n{combined}"
            )
        } else {
            combined
        };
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
    assert!(crate::domain::is_text(
        session.display.get("agentPhase"),
        &format!("Result: Git status failed (exit {}).", status.exit_code),
    ));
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
    assert!(crate::domain::is_text(
        session.display.get("agentPhase"),
        "Result: Git status passed (exit 0).",
    ));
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

#[test]
fn cargo_project_check_selects_and_configures_the_installed_toolchain()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "roster-cargo-toolchain-{}",
        crate::state::files::nonce()?
    ));
    let bin = root.join("toolchains").join("stable").join("bin");
    crate::state::files::create_private_directories(&bin)?;
    let cargo = bin.join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
    let rustc = bin.join(if cfg!(windows) { "rustc.exe" } else { "rustc" });
    fs::write(&cargo, "fixture")?;
    fs::write(&rustc, "fixture")?;
    let environment = Value::object(vec![
        ("RUSTUP_HOME", Value::string(&root.display().to_string())),
        ("ROSTER_CARGO", Value::string(&cargo.display().to_string())),
    ]);
    let (command, _) = ProjectCheck::CargoTest.command(&root, &environment)?;
    assert_eq!(command.as_std().get_program(), cargo.as_os_str());
    assert!(command.as_std().get_args().any(|arg| arg == "test"));
    assert!(command.as_std().get_args().any(|arg| arg == "--offline"));
    assert!(
        command
            .as_std()
            .get_envs()
            .any(|(name, value)| { name == "RUSTC" && value == Some(rustc.as_os_str()) })
    );
    fs::remove_dir_all(root)?;
    Ok(())
}
