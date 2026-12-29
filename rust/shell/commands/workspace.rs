use crate::Error;
use crate::json::Value;
use crate::shell::banner::run_banner_git;
use crate::shell::{ShellAction, ShellSession};

impl ShellSession {
    pub(super) fn command_map(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /map."));
        }
        let wt = self
            .last_worktree
            .clone()
            .unwrap_or_else(|| self.current_root());
        let api_key_env = self.api_key_env();
        let (_, lines) = crate::diagnostics::write_repo_map(
            &wt,
            Some(&self.environment),
            api_key_env.as_deref(),
        )?;
        Ok(ShellAction::Continue(format!(
            "Repo map: {lines} filename-only lines (cap 80).\n"
        )))
    }

    pub(super) fn command_diff(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /diff."));
        }
        let wt = self
            .last_worktree
            .clone()
            .unwrap_or_else(|| self.current_root());
        let raw = run_banner_git(
            &wt,
            &[
                "--no-pager",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-only",
                "-z",
                "HEAD",
                "--",
            ],
        )
        .unwrap_or_default();
        let names = crate::start::parse_diff_names(&raw);
        if names.is_empty() {
            Ok(ShellAction::Continue("No tracked diff.\n".to_owned()))
        } else {
            Ok(ShellAction::Continue(format!("{}\n", names.join("\n"))))
        }
    }

    pub(super) fn command_worktrees(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /worktrees."));
        }
        let root = self.session_repository_root();
        let raw =
            run_banner_git(&root, &["worktree", "list", "--porcelain", "-z"]).unwrap_or_default();
        let inv = crate::start::parse_inventory(raw.as_bytes()).unwrap_or_default();
        let issue_wts = inv
            .into_iter()
            .filter(|wt| {
                wt.branch
                    .as_deref()
                    .and_then(crate::start::parse_issue_branch)
                    .is_some()
            })
            .collect::<Vec<_>>();
        if issue_wts.is_empty() {
            return Ok(ShellAction::Continue(
                "No registered issue worktrees.\n".to_owned(),
            ));
        }
        let mut out = String::new();
        for wt in issue_wts {
            let br = wt.branch.as_deref().unwrap_or("-");
            out.push_str(&format!(
                "{} | {br} | coder | registered\n",
                wt.path.display()
            ));
        }
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_recap(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /recap."));
        }
        let wt = self
            .last_worktree
            .clone()
            .unwrap_or_else(|| self.current_root());
        let last_test = self
            .display
            .get("lastTestName")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.trim().is_empty());
        let recap = crate::start::format_run_recap(
            &wt,
            last_test.as_deref(),
            self.last_finish_reason.as_deref(),
            Some(&self.environment),
        )?;
        Ok(ShellAction::Continue(recap))
    }
}
