use crate::json::Value;
use crate::shell::banner::run_banner_git;
use crate::shell::configuration::ProposalSource;
use crate::shell::{ShellAction, ShellSession, clean_display};
use crate::text::Text;
use crate::{Error, config, domain};
use std::process::Command as StdCommand;

impl ShellSession {
    pub(super) async fn command_board(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_board_command(raw_args).await?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_issues(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /issues."));
        }
        let root = self.current_root();
        let origin = run_banner_git(&root, &["remote", "get-url", "origin"])?;
        let repo = crate::ask::github_repository(&origin)?;
        let out = StdCommand::new("gh")
            .current_dir(&root)
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "issue",
                "list",
                "--repo",
                &repo,
                "--state",
                "open",
                "--limit",
                "100",
                "--json",
                "number,title",
            ])
            .output()
            .map_err(|e| Error::new("Error", e.to_string()))?;
        if !out.status.success() {
            return Err(Error::new(
                "Error",
                "Could not read board metadata with gh; check repository access and connectivity.",
            ));
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        let issues = crate::start::parse_open_issues_json(&raw)?;
        if issues.is_empty() {
            return Ok(ShellAction::Continue("No open issues.\n".to_owned()));
        }
        let mut text = String::new();
        for item in &issues {
            let num = domain::safe_integer(item.get("number")).unwrap_or(0);
            let title = clean_display(item.get("title"), "-");
            text.push_str(&format!("#{num} {title}\n"));
        }
        if issues.len() == 100 {
            text.push_str(
                "Showing the first 100 open issues; use GitHub for the remaining board.\n",
            );
        }
        Ok(ShellAction::Continue(self.redact_text(&text)?))
    }

    pub(super) fn command_issue(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let number = crate::start::parse_issue_number(raw_args)
            .map_err(|_| Error::type_error("Use /issue N."))?;
        if let Some(cached) = self.issue_cache.get(&number) {
            let summary = crate::start::format_issue_summary(cached, Some(&self.environment))?;
            return Ok(ShellAction::Continue(summary));
        }
        let root = self.current_root();
        let origin = run_banner_git(&root, &["remote", "get-url", "origin"])?;
        let repo = crate::ask::github_repository(&origin)?;
        let out = StdCommand::new("gh")
            .current_dir(&root)
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "issue",
                "view",
                &number.to_string(),
                "--repo",
                &repo,
                "--json",
                "number,title,state",
            ])
            .output()
            .map_err(|e| Error::new("Error", e.to_string()))?;
        if !out.status.success() {
            return Err(Error::new(
                "Error",
                format!("Could not read issue #{number} metadata with gh."),
            ));
        }
        let issue_json =
            crate::json::parse(&Text::from(String::from_utf8_lossy(&out.stdout).as_ref()))?;
        let cached = Value::object(vec![
            ("issue", issue_json),
            ("branch", Value::string(&format!("agents/{number}"))),
            ("openPr", Value::Null),
        ]);
        self.issue_cache.insert(number, cached.clone());
        let summary = crate::start::format_issue_summary(&cached, Some(&self.environment))?;
        Ok(ShellAction::Continue(summary))
    }

    pub(super) async fn command_remediate(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let files = raw_args
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let root = self.current_root();
        let task = crate::fleet::remediation_task(&files, &root.display().to_string())?;
        let loaded_fleet =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))?;
        let prof_vals = loaded_fleet
            .profiles()
            .iter()
            .map(|p| p.as_value().clone())
            .collect::<Vec<_>>();
        let selected =
            crate::fleet::select_remediation_profile(&prof_vals, self.fleet_profile_id.as_deref());
        let prof_label = if let Some(ref p) = selected {
            let id = clean_display(p.get("id"), "current");
            self.propose_setting(&format!("propose profile {id}"), ProposalSource::Operator)
                .await?;
            id
        } else {
            self.fleet_profile_id
                .clone()
                .unwrap_or_else(|| "current".to_owned())
        };
        let task_files = task
            .get("files")
            .and_then(domain::items)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|i| i.as_string()?.to_utf8().ok())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let header = format!(
            "Remediation agent for {}\nFiles: {task_files}\nProfile: {prof_label}\n",
            root.display()
        );
        Ok(ShellAction::Continue(self.redact_text(&header)?))
    }

    pub(super) fn command_publish(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        config::require_publication_enabled(&self.config)?;
        let parsed = crate::run::parse_publish_args(raw_args)?;
        let subject = parsed
            .subject
            .unwrap_or_else(|| "<conventional subject>".to_owned());
        let root = self
            .last_worktree
            .clone()
            .unwrap_or_else(|| self.current_root());
        let task_slug = crate::run::publication_task(
            &root,
            Some(&self.environment),
            self.last_task.as_deref(),
        )?;
        let publish_env = crate::run::build_publish_env(
            &self.config,
            &self.environment,
            None,
            parsed.model.as_deref(),
            None,
            Some(&task_slug),
        )?;
        let model = publish_env
            .get("AI_MODEL")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "GPT-6.1-Sol".to_owned());
        let msg = crate::run::build_publish_message(&crate::run::PublishMessageOptions {
            subject: &subject,
            model: &model,
            summary: &subject,
            tests_skipped: false,
            issue_number: self.last_issue,
            seats: None,
            ghcp: true,
            scope_files: &[],
        })?;
        let env_block = crate::run::format_publish_environment(&publish_env);
        let cmd_line = crate::run::format_publish_command(&msg, &model, None, cfg!(windows))?;
        let out = format!(
            "From {}, publish reviewed changes:\nSet these metadata values (empty values clear inherited fields):\n{env_block}{cmd_line}\n",
            root.display()
        );
        Ok(ShellAction::Continue(out))
    }

    pub(super) fn command_waves(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() && raw_args != "open" {
            return Err(Error::type_error("Use /waves or /waves open."));
        }
        if raw_args == "open"
            && domain::truthy(self.environment.get("ROSTER_SEAT").unwrap_or(&Value::Null))
        {
            return Err(Error::new(
                "Error",
                "Opening wave drafts requires an explicit human command, not an agent seat.",
            ));
        }
        let Some(wt) = &self.last_worktree else {
            return Err(Error::new(
                "Error",
                "Run or resume a plan worktree before /waves.",
            ));
        };
        let wave_plan = crate::start::read_wave_plan(wt)?;
        let rows = crate::start::compute_wave_board_rows(
            &wave_plan.plan,
            &[],
            self.last_issue,
            self.display
                .get("state")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .as_deref(),
        )?;
        let mut out = String::new();
        for row in rows {
            let w = domain::safe_integer(row.get("wave")).unwrap_or(1);
            let title = clean_display(row.get("title"), "-");
            let state = clean_display(row.get("state"), "todo");
            let issue_suffix = domain::safe_integer(row.get("issue"))
                .map_or_else(String::new, |n| format!(" | #{n}"));
            out.push_str(&format!("wave:{w} | {title} | {state}{issue_suffix}\n"));
        }
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }
}
