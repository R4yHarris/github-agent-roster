use crate::json::Value;
use crate::shell::ask::{AskMode, WorkspacePlan};
use crate::shell::board::resolve_board_owner_and_repo;
use crate::shell::{
    BoardDeliveryMode, ShellAction, ShellSession, inspect_repo_pr_compliance,
    open_verified_fork_pull_request,
};
use crate::text::Text;
use crate::{Error, arguments};
use std::fs;
use std::path::Path;

const ASK_USAGE: &str = "Use /ask TEXT, /ask --last [--json], /ask --turns [--json], /ask --turn N [--json], or /ask --reuse [N] [--steer].";

pub(super) fn ask_command_starts_work(raw_args: &str) -> bool {
    !matches!(
        raw_args
            .split_whitespace()
            .next()
            .and_then(|word| word.split('=').next()),
        Some("--last" | "--turns" | "--turn" | "--reuse" | "--steer")
    )
}

pub(super) fn plan_edit_requested(args: &str) -> bool {
    args.split_whitespace()
        .next()
        .is_some_and(|arg| arg == "--edit" || arg.starts_with("--edit="))
}

fn incomplete_ask(text: &str) -> bool {
    text.ends_with(" [truncated]")
        || text.contains("[redacted]")
        || text.contains("[REDACTED:")
        || text.contains("[REDACTED]")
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

    fn ask_turns(&self) -> impl Iterator<Item = (usize, &str)> {
        self.conversation_turns
            .iter()
            .enumerate()
            .filter(|(_, turn)| {
                !turn.user.trim().is_empty()
                    && !turn.user.starts_with('!')
                    && turn.tool_summary != "context_compacted"
            })
            .map(|(index, turn)| (index + 1, turn.user.as_str()))
    }

    fn ask_turn(&self, number: &str) -> Result<(usize, &str), Error> {
        let position = number.parse::<usize>().ok();
        self.ask_turns()
            .find(|(index, _)| Some(*index) == position)
            .ok_or_else(|| Error::type_error("Choose a retained Ask position from /ask --turns."))
    }

    fn list_ask_turns(&self, json: bool) -> Result<ShellAction, Error> {
        let mut out = String::new();
        let mut turns = Vec::new();
        for (position, text) in self.ask_turns() {
            if json {
                turns.push(Value::object(vec![
                    ("position", Value::Number(position as f64)),
                    ("text", Value::string(&self.redact_text(text)?)),
                ]));
            } else {
                out.push_str(&format!("{position}. {}\n", self.queue_preview(text, 120)?));
            }
        }
        if json {
            out = format!(
                "{}\n",
                Value::object(vec![("turns", Value::Array(turns))]).json()
            );
        } else if out.is_empty() {
            out.push_str("No retained Ask turns in this session.\n");
        }
        Ok(ShellAction::Continue(out))
    }

    fn reuse_ask(&mut self, number: Option<&str>, steer: bool) -> Result<ShellAction, Error> {
        let (source, text) = match number {
            Some(number) => {
                let (position, text) = self.ask_turn(number)?;
                (format!("Ask from turn {position}"), text)
            }
            None => (
                "last Ask".to_owned(),
                self.last_ask_text
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .ok_or_else(|| {
                        Error::new("Error", "No previous Ask to reuse. Submit an Ask first.")
                    })?,
            ),
        };
        if incomplete_ask(text) {
            return Err(Error::type_error(
                "Cannot reuse a truncated or redacted Ask. Submit the complete, safe text instead.",
            ));
        }
        let queued = if steer {
            self.enqueue_steering(text)?
        } else {
            let ask = text.to_owned();
            self.enqueue_ask(&ask)?
        };
        Ok(ShellAction::Continue(format!("Reused {source}.\n{queued}")))
    }

    pub(super) async fn command_ask(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.is_empty() {
            return Err(Error::type_error(ASK_USAGE));
        }
        if ask_command_starts_work(raw_args) {
            return self.run_ask_text(raw_args).await.map(ShellAction::Continue);
        }
        let args = raw_args.split_whitespace().take(4).collect::<Vec<_>>();
        let json = args.last() == Some(&"--json");
        match args.as_slice() {
            ["--last"] | ["--last", "--json"] => {
                let last = self
                    .last_ask_text
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| self.redact_text(text))
                    .transpose()?;
                if json {
                    let text = last.map_or(Value::Null, |text| Value::string(&text));
                    return Ok(ShellAction::Continue(format!(
                        "{}\n",
                        Value::object(vec![("text", text)]).json()
                    )));
                }
                Ok(ShellAction::Continue(match last {
                    Some(text) => format!("Last Ask:\n{text}\n"),
                    None => "No previous Ask in this session.\n".to_owned(),
                }))
            }
            ["--turns"] | ["--turns", "--json"] => self.list_ask_turns(json),
            ["--turn", number] | ["--turn", number, "--json"] => {
                let (position, text) = self.ask_turn(number)?;
                let text = self.redact_text(text)?;
                if json {
                    let turn = Value::object(vec![
                        ("position", Value::Number(position as f64)),
                        ("text", Value::string(&text)),
                    ]);
                    return Ok(ShellAction::Continue(format!("{}\n", turn.json())));
                }
                Ok(ShellAction::Continue(format!(
                    "Ask from turn {position}:\n{text}\n"
                )))
            }
            ["--reuse"] => self.reuse_ask(None, false),
            ["--reuse", "--steer"] => self.reuse_ask(None, true),
            ["--reuse", number] => self.reuse_ask(Some(number), false),
            ["--reuse", number, "--steer"] => self.reuse_ask(Some(number), true),
            _ => Err(Error::type_error(ASK_USAGE)),
        }
    }

    fn validate_plan_edit(&self, text: &str) -> Result<(), Error> {
        if text.len() > 4096
            || text.chars().any(|ch| ch.is_control() && ch != '\n')
            || incomplete_ask(text)
            || text.contains("[Pasted text #")
            || self.redact_text(text)? != text
            || !crate::shell::safe_history_line(
                &text.replace('\n', " "),
                Some(&self.environment),
                false,
            )
        {
            return Err(Error::type_error(
                "Plan editing cancelled. Use /plan with complete, nonsecret text of at most 4096 bytes.",
            ));
        }
        Ok(())
    }

    pub(super) async fn command_plan(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if self.editing_plan() {
            self.clear_confirmation();
            self.validate_plan_edit(raw_args)?;
        }
        if raw_args.is_empty() || (plan_edit_requested(raw_args) && raw_args != "--edit") {
            return Err(Error::type_error("Use /plan TEXT or /plan --edit."));
        }
        if raw_args == "--edit" {
            let text = match self.workspace_plan.take() {
                Some(
                    WorkspacePlan::File(text)
                    | WorkspacePlan::Inventory(text)
                    | WorkspacePlan::Delivery(text),
                ) if self.pending_confirm => text,
                _ => return Err(Error::type_error("No pending plan. Use /plan TEXT first.")),
            };
            if let Err(error) = self.validate_plan_edit(&text) {
                self.command_stop("")?;
                return Err(error);
            }
            self.workspace_plan = Some(WorkspacePlan::Editing);
            return Ok(ShellAction::EditPlan(text));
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
        let root = std::env::temp_dir().join(format!("roster-last-ask-{}", files::nonce()?));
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
    async fn plan_edit_repreviews_only_the_pending_ask_before_separate_acceptance()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let original = "Make me a markdown file called ORIGINAL.md in this directory";
        let revised = "Make me a markdown file called REVISED.md in this directory";
        for command in ["/plan --edit", "/plan --edit extra", "/plan --edit=1"] {
            assert!(!session.parse_line(command)?.starts_work(&session));
            assert!(session.dispatch_line(command).await.is_err());
        }
        session.dispatch_line(&format!("/plan {original}")).await?;
        session.dispatch_line("/queue Later").await?;
        session.note_session_ask("An unrelated later question");
        let (action, work) =
            crate::shell::repl::submit_line(&mut session, "/plan --edit", false).await?;
        assert!(!work);
        assert_eq!(action, ShellAction::EditPlan(original.to_owned()));
        assert!(!session.can_drain_queue());
        let (preview, _) = crate::shell::repl::submit_line(&mut session, revised, false).await?;
        assert!(matches!(preview, ShellAction::Continue(out) if out.contains("Plan ready.")));
        assert!(session.pending_confirm && !session.editing_plan());
        assert_eq!(session.last_ask_text.as_deref(), Some(revised));
        assert!(!root.join("ORIGINAL.md").exists() && !root.join("REVISED.md").exists());
        assert!(session.dispatch_line("/run").await.is_err());
        assert!(session.dispatch_line("/retry").await.is_err());
        assert!(session.dispatch_line("/queue run").await.is_err());
        let accepted = session.dispatch_line("").await?;
        assert!(matches!(accepted, ShellAction::Continue(out) if out.contains("Plan accepted.")));
        assert!(root.join("REVISED.md").is_file() && !root.join("ORIGINAL.md").exists());
        assert_eq!(session.ask_queue, ["Later"]);
        assert!(session.dispatch_line("/plan --edit").await.is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plan_edit_cancels_blanks_and_never_dispatches_revisions_as_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        let task = "Update GUIDE.md\n\n## Files allowed\n- GUIDE.md\n\n## Acceptance checks\n- Explain setup.";
        for revision in ["", "/stop", "/fs mkdir unexpected", "!echo not-a-command"] {
            session.dispatch_line(&format!("/plan {task}")).await?;
            assert_eq!(
                session.dispatch_line("/plan --edit").await?,
                ShellAction::EditPlan(task.to_owned())
            );
            let output = session.dispatch_line(revision).await?;
            if revision.is_empty() || revision == "/stop" {
                assert_eq!(output, ShellAction::Continue("Run cancelled.\n".to_owned()));
                assert!(!session.pending_confirm);
            } else {
                assert_eq!(session.last_ask_text.as_deref(), Some(revision));
                session.dispatch_line("/clarify cancel").await?;
                session.dispatch_line("/stop").await?;
            }
            assert!(session.pending_permission.is_none());
            assert!(!root.join("GUIDE.md").exists() && !root.join("unexpected").exists());
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plan_edit_rejects_partial_unsafe_and_newly_sensitive_text()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        for text in [
            "[redacted]",
            "Ask [truncated]",
            "\x1b[3J",
            "[Pasted text #1]",
            &"x".repeat(4097),
        ] {
            session.pending_confirm = true;
            session.workspace_plan = Some(WorkspacePlan::Delivery(text.to_owned()));
            assert!(session.dispatch_line("/plan --edit").await.is_err());
            assert!(!session.editing_plan());
            session.dispatch_line("/stop").await?;
        }
        let original = "Make me a markdown file called ORIGINAL.md in this directory";
        session.dispatch_line(&format!("/plan {original}")).await?;
        session.history.protect_credential("ORIGINAL.md")?;
        let Err(error) = session.dispatch_line("/plan --edit").await else {
            return Err("Newly protected Ask entered the editor".into());
        };
        assert!(!error.message.contains("ORIGINAL.md"));
        assert!(!session.pending_confirm);
        session.dispatch_line("").await?;
        assert!(!root.join("ORIGINAL.md").exists());
        session
            .dispatch_line("/plan Make me a markdown file called NEW.md in this directory")
            .await?;
        session.dispatch_line("/plan --edit").await?;
        let rejected = "/vault set EXAMPLE untrusted-fixture-value";
        assert!(
            crate::shell::repl::submit_line(&mut session, rejected, false)
                .await
                .is_err()
        );
        assert!(
            !session
                .history
                .lines()
                .iter()
                .any(|line| line.contains(rejected))
        );
        assert!(
            matches!(session.dispatch_line("/why").await?, ShellAction::Continue(out) if !out.contains("untrusted-fixture-value"))
        );
        assert!(!session.pending_confirm && !session.editing_plan());
        session.dispatch_line("").await?;
        assert!(!root.join("NEW.md").exists());
        fs::remove_dir_all(root)?;
        Ok(())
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
    async fn resumed_ask_turns_keep_session_positions_and_reuse_only_literal_user_text()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut first) = fixture()?;
        first.remember_turn("Oldest", "ask", "Old reply", None)?;
        first.compact_conversation_history(true);
        first.remember_turn("!echo test", "shell_escape (exit 0)", "test", None)?;
        let earlier = "clear\nKeep the user’s wording.";
        first.remember_turn(earlier, "ask", "Not part of the Ask", None)?;
        first.remember_turn("Review private-example", "ask", "Hidden", None)?;
        first.remember_turn("Latest", "ask", "Done", None)?;
        first.note_session_ask("Latest");
        first.session_persistence = true;
        assert!(first.persist_session()?);

        let mut session = ShellSession::new(&root, &root, &first.environment, false)?;
        session
            .dispatch_line(&format!("/session resume {}", first.session_id))
            .await?;
        let before = session.conversation_turns.clone();
        let ShellAction::Continue(shown) = session.dispatch_line("/ask --turns").await? else {
            return Err("Expected Ask previews".into());
        };
        assert!(shown.starts_with("3. clear Keep the user’s wording.\n"));
        assert!(!shown.contains("private-example"));
        assert!(!shown.contains("Not part of the Ask"));
        assert!(!shown.contains("echo test"));
        let ShellAction::Continue(json) = session.dispatch_line("/ask --turns --json").await?
        else {
            return Err("Expected retained Asks".into());
        };
        let list = crate::json::parse(&Text::from(json.trim()))?;
        let turns = list
            .get("turns")
            .and_then(crate::domain::items)
            .ok_or("No turns")?;
        assert_eq!(turns.len(), 3);
        assert!(!json.contains("private-example"));
        assert!(json.contains("[redacted]"));
        let ShellAction::Continue(json) = session.dispatch_line("/ask --turn 3 --json").await?
        else {
            return Err("Expected selected Ask".into());
        };
        let selected = crate::json::parse(&Text::from(json.trim()))?;
        assert_eq!(turns.first(), Some(&selected));
        assert_eq!(selected.get("position"), Some(&Value::Number(3.0)));
        assert_eq!(selected.get("text"), Some(&Value::string(earlier)));
        assert_eq!(
            session.dispatch_line("/ask --turn 3").await?,
            ShellAction::Continue(format!("Ask from turn 3:\n{earlier}\n"))
        );
        for line in [
            "/ask --turn 1",
            "/ask --reuse 2",
            "/ask --reuse 4",
            "/ask --reuse 4 --steer",
        ] {
            assert!(session.dispatch_line(line).await.is_err(), "{line}");
        }
        assert!(session.ask_queue.is_empty());
        session.pending_clarification = Some("Keep waiting".to_owned());
        session.queue_paused = true;
        for line in [
            "/ask --reuse 3",
            "/ask --reuse 3 --steer",
            "/ask --reuse --steer",
        ] {
            let (_, started) = crate::shell::repl::submit_line(&mut session, line, false).await?;
            assert!(!started);
        }
        assert_eq!(session.ask_queue, [earlier]);
        assert_eq!(
            *session.steering_inbox.lock().map_err(|_| "lock")?,
            [earlier, "Latest"]
        );
        assert_eq!(session.last_ask_text.as_deref(), Some("Latest"));
        assert_eq!(session.conversation_turns, before);
        assert_eq!(
            session.pending_clarification.as_deref(),
            Some("Keep waiting")
        );
        assert!(session.queue_paused);
        assert!(session.queue_outcome()?.is_none());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ask_turns_refuse_partial_or_newly_sensitive_text_and_invalid_selections()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture()?;
        session.remember_turn(&"x".repeat(4001), "ask", "", None)?;
        session.remember_turn(&"é".repeat(2049), "ask", "", None)?;
        session.remember_turn(&"é".repeat(1025), "ask", "", None)?;
        session.remember_turn("New credential", "ask", "", None)?;
        crate::domain::put(
            &mut session.environment,
            "API_KEY",
            Value::string("New credential"),
        )?;
        let ShellAction::Continue(shown) = session.dispatch_line("/ask --turn 4").await? else {
            return Err("Expected selected Ask".into());
        };
        assert!(shown.contains("[redacted]") && !shown.contains("New credential"));
        for line in [
            "/ask --turn",
            "/ask --turn 0",
            "/ask --turn 5",
            "/ask --turn=3",
            "/ask --turns extra",
            "/ask --steer",
            "/ask --reuse -1",
            "/ask --reuse 1",
            "/ask --reuse 2",
            "/ask --reuse 3 --steer",
            "/ask --reuse 4",
            "/ask --reuse 4 --steer",
            "/ask --reuse 3 --steer extra",
            "/ask --turn 3 copy the repository from source to destination local only",
        ] {
            assert!(!session.parse_line(line)?.starts_work(&session), "{line}");
            assert!(session.dispatch_line(line).await.is_err(), "{line}");
        }
        assert!(session.pending_permission.is_none());
        assert!(session.ask_queue.is_empty());
        assert!(
            session
                .steering_inbox
                .lock()
                .map_err(|_| "lock")?
                .is_empty()
        );
        session.dispatch_line("/ask --reuse 3").await?;
        assert_eq!(session.ask_queue, ["é".repeat(1025)]);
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
