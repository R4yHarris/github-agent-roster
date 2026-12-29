use crate::json::Value;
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

pub(super) fn ask_command_starts_work(raw_args: &str) -> bool {
    !matches!(
        raw_args.split_whitespace().next(),
        Some("--last" | "--reuse")
    )
}

impl ShellSession {
    pub(in crate::shell) async fn reply_to_clarification(
        &mut self,
        text: &str,
    ) -> Result<ShellAction, Error> {
        let root = self.ask_target_root(text);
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
        if self.pending_clarification.is_some()
            && !self.pending_confirm
            && crate::domain::is_text(self.display.get("state"), "waiting")
        {
            return Ok(ShellAction::Continue(out));
        }
        self.clear_clarification()?;
        crate::ask::cancel_clarification(&crate::ask::ClarificationOptions {
            repo_root: root,
            env: Some(&self.environment),
            api_key_env: self.api_key_env().as_deref(),
            id: Some(id),
        })?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) async fn command_clarify(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let root = self.ask_target_root(raw_args);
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
            self.clear_clarification()?;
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
            return Err(Error::type_error(
                "Use /ask TEXT, /ask --last [--json], or /ask --reuse.",
            ));
        }
        if !ask_command_starts_work(raw_args) {
            let mut args = raw_args.split_whitespace();
            match (args.next(), args.next(), args.next()) {
                (Some("--last"), json, None) if json.is_none() || json == Some("--json") => {
                    let last = self
                        .last_ask_text
                        .as_deref()
                        .filter(|text| !text.trim().is_empty())
                        .map(|text| self.redact_text(text))
                        .transpose()?;
                    if json.is_some() {
                        let text = last.map_or(Value::Null, |text| Value::string(&text));
                        return Ok(ShellAction::Continue(format!(
                            "{}\n",
                            Value::object(vec![("text", text)]).json()
                        )));
                    }
                    return Ok(ShellAction::Continue(match last {
                        Some(text) => format!("Last Ask:\n{text}\n"),
                        None => "No previous Ask in this session.\n".to_owned(),
                    }));
                }
                (Some("--reuse"), None, None) => {
                    let last = self
                        .last_ask_text
                        .as_deref()
                        .filter(|text| !text.trim().is_empty())
                        .ok_or_else(|| {
                            Error::new("Error", "No previous Ask to reuse. Submit an Ask first.")
                        })?
                        .to_owned();
                    let queued = self.enqueue_ask(&last)?;
                    return Ok(ShellAction::Continue(format!("Reused last Ask.\n{queued}")));
                }
                _ => {
                    return Err(Error::type_error(
                        "Use /ask TEXT, /ask --last [--json], or /ask --reuse.",
                    ));
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;
    use std::path::PathBuf;

    fn fixture() -> Result<(PathBuf, ShellSession), Box<dyn std::error::Error>> {
        let root = std::env::current_dir()?
            .join("target")
            .join(format!("roster-last-ask-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        let env = Value::object(vec![
            (
                "ROSTER_MACHINE_HOME",
                Value::string(&root.to_string_lossy()),
            ),
            ("API_KEY", Value::string("private-example")),
        ]);
        let mut session = ShellSession::new(&root, &root, &env, false)?;
        session.config = crate::config::defaults()?.as_value().clone();
        Ok((root, session))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn last_ask_inspection_tracks_early_questions_and_redacts_without_changing_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        assert!(!ask_command_starts_work("--last"));
        assert!(!ask_command_starts_work("--last\t--json"));
        assert!(!ask_command_starts_work("--reuse"));
        assert!(!ask_command_starts_work("--last --invalid"));
        assert!(ask_command_starts_work("A regular Ask"));
        assert!(ask_command_starts_work("--lastly"));
        for line in ["/ask --last", "/ask --last --json", "/ask --reuse"] {
            assert!(!session.parse_line(line)?.starts_work(&session));
        }
        assert!(
            session
                .parse_line("/ask A regular Ask")?
                .starts_work(&session)
        );
        assert!(session.parse_line("/ask --lastly")?.starts_work(&session));
        assert!(matches!(
            session.dispatch_line("/ask --last").await?,
            ShellAction::Continue(out) if out == "No previous Ask in this session.\n"
        ));
        let empty = session.dispatch_line("/ask --last --json").await?;
        let ShellAction::Continue(empty) = empty else {
            return Err("JSON did not return text".into());
        };
        assert_eq!(
            crate::json::parse(&Text::from(empty.trim()))?.get("text"),
            Some(&Value::Null)
        );
        assert!(session.dispatch_line("/ask --last extra").await.is_err());
        assert!(session.dispatch_line("/ask --reuse extra").await.is_err());
        assert!(session.dispatch_line("/ask --reuse").await.is_err());
        let live_queue = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        for line in ["/ask --last", "/ask --reuse"] {
            let out = crate::shell::terminal::route_busy(
                line,
                &session.steering_inbox,
                &live_queue,
                &session.redaction_config()?,
                0,
            )
            .ok_or("live Ask control was not recognized")?;
            assert!(out.contains("when idle"));
        }
        let malformed = "/ask --last copy the repository from source to destination local only";
        assert!(!session.parse_line(malformed)?.starts_work(&session));
        assert!(session.dispatch_line(malformed).await.is_err());
        assert!(session.pending_permission.is_none());
        let question = "How does LAST_ASK_TEST.md work?\n\n## Files allowed\n- LAST_ASK_TEST.md";
        session.dispatch_line(&format!("/ask {question}")).await?;
        assert_eq!(session.last_ask_text.as_deref(), Some(question));
        assert!(session.last_ask_file.is_none());
        let shown = session.dispatch_line("/ask --last").await?;
        assert!(
            matches!(shown, ShellAction::Continue(out) if out == format!("Last Ask:\n{question}\n"))
        );
        let json = session.dispatch_line("/ask --last --json").await?;
        let ShellAction::Continue(json) = json else {
            return Err("JSON did not return text".into());
        };
        assert_eq!(
            crate::json::parse(&Text::from(json.trim()))?.get("text"),
            Some(&Value::string(question))
        );
        let separate =
            "How does SIDE_QUESTION_TEST.md work?\n\n## Files allowed\n- SIDE_QUESTION_TEST.md";
        session
            .dispatch_line(&format!("/question {separate}"))
            .await?;
        assert_eq!(session.last_ask_text.as_deref(), Some(question));
        let secret = "Inspect private-example\n\n## Files allowed\n- README.md";
        session.last_ask_text = Some(secret.to_owned());
        let shown = session.dispatch_line("/ask --last").await?;
        assert!(
            matches!(shown, ShellAction::Continue(out) if !out.contains("private-example") && out.contains("[redacted]"))
        );
        let json = session.dispatch_line("/ask --last --json").await?;
        let ShellAction::Continue(json) = json else {
            return Err("JSON did not return text".into());
        };
        assert!(!json.contains("private-example"));
        let parsed = crate::json::parse(&Text::from(json.trim()))?;
        let text = parsed
            .get("text")
            .and_then(Value::as_string)
            .ok_or("missing last Ask text")?
            .to_utf8()?;
        assert!(text.contains("[redacted]"));
        assert_eq!(session.last_ask_text.as_deref(), Some(secret));
        assert!(session.ask_queue.is_empty());
        assert!(session.pending_clarification.is_none());
        assert!(!session.pending_confirm);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn last_ask_reuse_queues_literal_bounded_text_without_running_or_replacing_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        session.ask_queue.push("Existing".to_owned());
        session.queue_paused = true;
        session.pending_confirm = true;
        session.last_ask_text = Some("clear".to_owned());
        let reused = session.dispatch_line("/ask --reuse").await?;
        assert!(
            matches!(reused, ShellAction::Continue(out) if out == "Reused last Ask.\nQueued Ask 2: clear\n")
        );
        assert_eq!(session.ask_queue, ["Existing", "clear"]);
        assert_eq!(session.last_ask_text.as_deref(), Some("clear"));
        assert!(session.queue_paused);
        assert!(session.pending_confirm);
        assert!(session.last_ask_file.is_none());
        session.last_ask_text = Some("private-example".to_owned());
        let secret_error = session
            .dispatch_line("/ask --reuse")
            .await
            .err()
            .ok_or("secret-bearing Ask was reused")?;
        assert!(secret_error.message.contains("secret material"));
        assert!(!secret_error.message.contains("private-example"));
        assert_eq!(session.ask_queue, ["Existing", "clear"]);
        session.last_ask_text = Some("x".repeat(4097));
        let length_error = session
            .dispatch_line("/ask --reuse")
            .await
            .err()
            .ok_or("overlong Ask was reused")?;
        assert!(length_error.message.contains("4096"));
        assert_eq!(session.ask_queue, ["Existing", "clear"]);
        let max = "x".repeat(4096);
        session.last_ask_text = Some(max.clone());
        session.dispatch_line("/ask --reuse").await?;
        assert_eq!(session.ask_queue.last(), Some(&max));
        for index in 4..=16 {
            session
                .dispatch_line(&format!("/queue Capacity {index}"))
                .await?;
        }
        assert!(session.dispatch_line("/ask --reuse").await.is_err());
        assert_eq!(session.ask_queue.len(), 16);
        assert_eq!(session.last_ask_text.as_deref(), Some(max.as_str()));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn last_ask_tracks_local_copy_prompts_but_not_explicit_copy_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        files::create_private_directories(&root.join("source").join(".git").join("objects"))?;
        fs::write(
            root.join("source").join(".git").join("HEAD"),
            "ref: refs/heads/main\n",
        )?;
        let copy = r#"copy the repository from "source" to "destination" local only"#;
        session.dispatch_line(copy).await?;
        assert_eq!(session.last_ask_text.as_deref(), Some(copy));
        assert!(session.pending_permission.is_some());
        session.pending_permission = None;
        session
            .dispatch_line(r#"/copyrepo "source" "other""#)
            .await?;
        assert_eq!(session.last_ask_text.as_deref(), Some(copy));
        session.pending_permission = None;
        session.dispatch_line(&format!("/ask {copy}")).await?;
        assert_eq!(session.last_ask_text.as_deref(), Some(copy));
        assert!(session.pending_permission.is_some());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
