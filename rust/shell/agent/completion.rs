use super::checks::{ProjectCheck, test_files};
use super::input::TurnInput;
use super::tools::ToolActivity;
use crate::Error;
use crate::shell::ShellSession;
use std::path::{Path, PathBuf};

fn delivery_request(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "write ",
        "create ",
        "build ",
        "deliver ",
        "implement ",
        "finish writing",
    ]
    .iter()
    .any(|verb| text.contains(verb))
        && !["inspect ", "compare ", "what ", "which ", "based on "]
            .iter()
            .any(|prefix| text.starts_with(prefix))
}

fn verification_checks(root: &Path, written: &[PathBuf]) -> Result<Vec<ProjectCheck>, Error> {
    let mut checks = Vec::new();
    let files = written
        .iter()
        .map(|file| {
            file.strip_prefix(root)
                .unwrap_or(file)
                .display()
                .to_string()
        })
        .collect::<Vec<_>>();
    if crate::execution::policy::docs_only(&files)? {
        return Ok(checks);
    }
    if root.join("src").join("cli.mjs").is_file() && !root.join("dist").join("index.html").is_file()
    {
        checks.push(ProjectCheck::NodeBuild);
    }
    let wrote = |ext: &str| {
        written
            .iter()
            .any(|file| file.extension().is_some_and(|e| e == ext))
    };
    let node_tests = ProjectCheck::node_tests(root)?;
    if !node_tests.is_empty() {
        checks.push(ProjectCheck::NodeTest(node_tests));
    }
    if wrote("py") {
        let python_tests = test_files(root, &["tests"], |name| {
            name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
        })?;
        if !python_tests.is_empty() {
            checks.push(ProjectCheck::Pytest(python_tests));
        }
    }
    if wrote("rs")
        && root.join("Cargo.toml").is_file()
        && !root.join("rust").join("shell.rs").is_file()
    {
        checks.push(ProjectCheck::CargoTest);
    }
    Ok(checks)
}

impl ShellSession {
    pub(super) async fn completion_feedback(
        &mut self,
        input: &TurnInput<'_>,
        activity: &mut ToolActivity,
    ) -> Result<Option<String>, Error> {
        if input.planning_only {
            return Ok(None);
        }
        let written = &activity.files;
        if written.is_empty() && !delivery_request(input.user_text) {
            return Ok(None);
        }
        let root = written
            .first()
            .and_then(|file| {
                file.ancestors()
                    .find(|dir| dir.join(".git").exists())
                    .or_else(|| file.parent())
            })
            .or_else(|| {
                input
                    .matched_repos
                    .first()
                    .map(|repo| Path::new(&repo.path))
            })
            .unwrap_or(&self.cwd);
        let missing = input
            .deliverables
            .iter()
            .filter(|rel| !root.join(rel).is_file() && !self.cwd.join(rel).is_file())
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Ok(Some(format!(
                "Autonomous completion gate: The following requested files do not exist on disk yet: {}. Do not stop with a partial status report; call write_file (one file per turn) to create the next missing file now.",
                missing.join(", ")
            )));
        }
        if written.is_empty() {
            return Ok(None);
        }
        let root = root.to_path_buf();
        for check in verification_checks(&root, written)? {
            let result = self.run_project_check(&root, &check).await?;
            let name = check.name();
            if result.exit_code != 0 {
                return Ok(Some(format!(
                    "Verification failed for {name} (exit_code={}):\n{}\n\nFix the failure, then call run_check(command=\"{name}\") to verify the repair.",
                    result.exit_code, result.output
                )));
            }
            activity.trace.push(format!("auto:{name}(pass)"));
        }
        Ok(None)
    }
}
