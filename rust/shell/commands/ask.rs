use crate::shell::ask::AskMode;
use crate::shell::board::resolve_board_owner_and_repo;
use crate::shell::{
    BoardDeliveryMode, ShellAction, ShellSession, inspect_repo_pr_compliance,
    open_verified_fork_pull_request,
};
use crate::text::Text;
use crate::{Error, arguments};
use std::fs;
use std::path::Path;

impl ShellSession {
    pub(in crate::shell) async fn reply_to_clarification(
        &mut self,
        text: &str,
    ) -> Result<ShellAction, Error> {
        let root = self
            .attached_repository()
            .unwrap_or_else(|| self.current_root());
        let record = crate::ask::read_clarification(&crate::ask::ClarificationOptions {
            repo_root: &root,
            env: Some(&self.environment),
            api_key_env: self.api_key_env().as_deref(),
            id: None,
        })?
        .filter(|cp| self.pending_clarification.as_ref() == Some(&cp.original_ask))
        .ok_or_else(|| {
            Error::type_error(
                "The pending clarification changed. Check /clarify before continuing.",
            )
        })?;
        let ask = format!("{}\n\nUser clarification: {text}", record.original_ask);
        self.finish_clarification(&root, &record.id, &ask).await
    }

    async fn finish_clarification(
        &mut self,
        root: &Path,
        id: &str,
        ask: &str,
    ) -> Result<ShellAction, Error> {
        let out = self.run_ask_text_mode(ask, self.clarification_mode).await?;
        self.clear_clarification();
        crate::ask::cancel_clarification(&crate::ask::ClarificationOptions {
            repo_root: root,
            env: Some(&self.environment),
            api_key_env: self.api_key_env().as_deref(),
            id: Some(id),
        })?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) async fn command_clarify(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let root = self
            .attached_repository()
            .unwrap_or_else(|| self.current_root());
        let api_key_env = self.api_key_env();
        let opts = crate::ask::ClarificationOptions {
            repo_root: &root,
            env: Some(&self.environment),
            api_key_env: api_key_env.as_deref(),
            id: None,
        };
        if raw_args.is_empty() || raw_args == "show" {
            let record = crate::ask::read_clarification(&opts)?;
            let out = crate::ask::format_clarification_checkpoint(record.as_ref(), true)?;
            return Ok(ShellAction::Continue(self.redact_text(&out)?));
        }
        if raw_args == "cancel" {
            let cancelled = crate::ask::cancel_clarification(&opts)?;
            self.clear_clarification();
            return Ok(ShellAction::Continue(if cancelled {
                "Clarification cancelled. No new execution or publication started.\n".to_owned()
            } else {
                "No pending clarification.\n".to_owned()
            }));
        }
        let answer = if raw_args == "continue" {
            None
        } else {
            Some(raw_args)
        };
        let resumed = crate::ask::resume_clarification(answer, &opts)?;
        self.finish_clarification(&root, &resumed.record.id, &resumed.ask)
            .await
    }

    pub(super) async fn command_question(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            return Err(Error::type_error(
                "Use /question TEXT with an explicit Files allowed section.",
            ));
        }
        let q_text = if raw_args.starts_with("--files") {
            let words = arguments::split(
                &Text::from(raw_args),
                "Use /question [--files PATH,PATH --] TEXT.",
            )?
            .into_iter()
            .map(|w| w.to_utf8())
            .collect::<Result<Vec<_>, _>>()?;
            crate::ask::repository_question_text(&words)?
        } else {
            raw_args.to_owned()
        };
        let out = self.run_question_text(&q_text).await?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) async fn command_btw(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            return Err(Error::type_error("Use /btw QUESTION."));
        }
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let source = crate::cancel::CancellationSource::default();
        let token = source.token();
        let mut side_opts = crate::ask::SideQuestionOptions {
            worktree_path: self.last_worktree.as_deref(),
            run_ask: self.last_ask_text.as_deref(),
            config: &self.config,
            env: Some(&self.environment),
            vault: None,
            transport: &mut transport,
            signal: Some(&token),
        };
        let ans = crate::ask::ask_side_question(raw_args, &mut side_opts).await?;
        Ok(ShellAction::Continue(format!(
            "{}\n",
            self.redact_text(&ans)?
        )))
    }

    pub(super) async fn command_ask(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            return Err(Error::type_error("Use /ask TEXT."));
        }
        let out = self.run_ask_text(raw_args).await?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) async fn command_plan(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            return Err(Error::type_error("Use /plan TEXT."));
        }
        let out = self.run_ask_text_mode(raw_args, AskMode::Plan).await?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) async fn command_retry(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /retry."));
        }
        if self.pending_confirm {
            return Err(Error::type_error(
                "Press Enter to accept the plan or use /stop first.",
            ));
        }
        if self.last_ask_file.is_some() {
            return self
                .execute_local_ask_delivery()
                .await
                .map(ShellAction::Continue);
        }
        if let Some(ask_text) = self.last_ask_text.clone() {
            return self
                .run_ask_text(&ask_text)
                .await
                .map(ShellAction::Continue);
        }
        Err(Error::new("Error", "No previous command to retry."))
    }

    pub(super) fn command_review(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_review_command(raw_args)?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) async fn command_run(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if self.pending_confirm {
            return Err(Error::type_error(
                "Press Enter to accept the plan or use /stop first.",
            ));
        }
        if raw_args.is_empty() && self.last_ask_file.is_some() {
            let out = self.execute_local_ask_delivery().await?;
            return Ok(ShellAction::Continue(out));
        }
        let mut args = raw_args.split_whitespace();
        if let Some(first_tok) = args.next() {
            if let Ok(issue_num) = crate::start::parse_issue_number(first_tok) {
                let mode = BoardDeliveryMode::parse_flags(args)?;
                let delivery = self
                    .execute_issue_delivery_in_repo_with_mode(issue_num, None, None, mode)
                    .await?;
                return Ok(ShellAction::Continue(delivery.output));
            }
        }
        Err(Error::new(
            "Error",
            "Use `roster run` from the CLI or supply an Ask directly at `roster> ` (/run).",
        ))
    }

    pub fn handle_review_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        let root = self.resolve_target_repo_root(trimmed);
        let wt = self.last_worktree.clone().unwrap_or_else(|| root.clone());
        if trimmed == "--again" && !wt.join("TASK.md").is_file() {
            return Err(Error::new(
                "Error",
                "Use `roster run` from the CLI or supply an Ask directly at `roster> ` (/review).",
            ));
        }
        if let BoardDeliveryMode::ForkPullRequest { draft, auto_merge } =
            BoardDeliveryMode::from_args(trimmed)
        {
            let (_, slug) = resolve_board_owner_and_repo(&root);
            let title = fs::read_to_string(wt.join("TASK.md"))
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("# Task:"))
                        .map(|l| l.trim_start_matches("# Task:").trim().to_owned())
                })
                .unwrap_or_else(|| "Verified issue remediation".to_owned());
            return open_verified_fork_pull_request(
                &root,
                &wt,
                &slug,
                self.last_issue,
                &title,
                draft,
                auto_merge,
            );
        }
        let mut out = inspect_repo_pr_compliance(&root, &wt);
        if let Ok(review_raw) = fs::read_to_string(wt.join("REVIEW.md")) {
            out.push_str("\n### REVIEW.md\n");
            out.push_str(review_raw.trim());
            out.push('\n');
        }
        Ok(out)
    }
}
