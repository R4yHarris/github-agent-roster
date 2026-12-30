use crate::Error;
use crate::attachments::{self, FileDropMatch};
use crate::shell::ask::AskMode;
use crate::shell::commands::{Command, unknown_command};
use crate::shell::permissions::PendingPermission;
use crate::shell::{ShellAction, ShellSession, format_help, local_copy, local_tasks, translation};
use std::borrow::Cow;
use std::path::Path;

enum Intent<'a> {
    Secret,
    Copy(local_copy::Request),
    Workspace(local_tasks::Request),
    Clarification,
    Empty,
    Exit,
    Help,
    Shell(&'a str),
    Attach(Vec<FileDropMatch>),
    Command(Command<'a>),
    UnknownCommand,
    Translated(String),
    Ask,
}

pub(super) struct ParsedLine<'a> {
    text: &'a str,
    intent: Intent<'a>,
}

fn submitted_ask(text: &str) -> Option<&str> {
    if text.starts_with('/') {
        Command::parse(text).and_then(|command| command.ask_text())
    } else if text.starts_with('!') {
        None
    } else {
        Some(text)
    }
}

pub(super) fn is_queue_run(text: &str) -> bool {
    let Some(body) = text.trim().strip_prefix('/') else {
        return false;
    };
    let (name, args) = body
        .split_once(|ch| matches!(ch, ' ' | '\t'..='\r'))
        .unwrap_or((body, ""));
    matches!(name, "queue" | "qs") && args.trim() == "run"
}

pub(super) fn compound_workspace_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("git init")
        || lower.contains("init the git")
        || lower.contains("initialize git")
        || lower.contains("initialize the git")
        || lower.contains("worktree")
}

fn is_queue_status(text: &str) -> bool {
    let Some(body) = text.trim().strip_prefix('/') else {
        return false;
    };
    let (name, args) = body
        .split_once(|ch| matches!(ch, ' ' | '\t'..='\r'))
        .unwrap_or((body, ""));
    match name {
        "status" => matches!(args.trim(), "" | "--offline"),
        "queue" | "qs" => matches!(args.trim(), "" | "list" | "list --json" | "list --brief"),
        _ => false,
    }
}

impl ParsedLine<'_> {
    pub(super) fn settings_assistance(&self) -> bool {
        matches!(&self.intent, Intent::Command(command) if command.settings_assistance())
    }

    pub(super) fn is_queue_run(&self) -> bool {
        is_queue_run(self.text)
    }

    pub(super) fn starts_work(&self, session: &ShellSession) -> bool {
        match &self.intent {
            Intent::Empty => {
                session.pending_confirm
                    || (!session.ask_queue.is_empty() && session.can_drain_queue())
            }
            Intent::Command(command) => {
                if is_queue_run(self.text) {
                    !session.ask_queue.is_empty()
                } else {
                    command.starts_work()
                }
            }
            Intent::Copy(_) => !self.text.starts_with("/copyrepo"),
            Intent::Workspace(request) => !request.read_only(),
            Intent::Attach(_) => !self.text.starts_with('/'),
            Intent::Clarification | Intent::Ask => true,
            Intent::Secret
            | Intent::Exit
            | Intent::Help
            | Intent::Shell(_)
            | Intent::UnknownCommand
            | Intent::Translated(_) => false,
        }
    }
}

impl ShellSession {
    pub(super) fn input_text<'a>(&self, raw: &'a str) -> Cow<'a, str> {
        if self.pending_permission.is_some() || self.pending_secret.is_some() {
            return Cow::Borrowed(raw);
        }
        let mut text = Cow::Borrowed(raw);
        if raw.contains(['[', '<']) {
            let clean = attachments::strip_leaked_terminal_sequences(raw);
            text = Cow::Owned(if clean.contains("[Pasted text #") {
                attachments::expand_paste_references(&clean)
            } else {
                clean
            });
        }
        if self.editing_plan() {
            return match text.trim() {
                "" | "/stop" => Cow::Borrowed("/stop"),
                ask => Cow::Owned(format!("/plan {ask}")),
            };
        }
        text
    }

    pub(super) fn parse_line<'a>(&self, line: &'a str) -> Result<ParsedLine<'a>, Error> {
        if self.pending_permission.is_some() && !is_queue_status(line) {
            return Err(Error::type_error(
                "Use the terminal permission menu. Commands cannot grant approval.",
            ));
        }
        if self.pending_secret.is_some() {
            if is_queue_run(line) {
                self.check_queue_run()?;
            }
            if !is_queue_status(line) {
                if line.trim() != "/cancel" && Command::parse(line.trim()).is_some() {
                    return Err(Error::type_error(
                        "Secret input is pending. Enter the hidden value or /cancel before using commands.",
                    ));
                }
                return Ok(ParsedLine {
                    text: line,
                    intent: Intent::Secret,
                });
            }
        }
        let text = line.trim();
        let command = match Command::parse(text) {
            Some(command) if command.is_plan() || command.settings_assistance() => {
                return Ok(ParsedLine {
                    text,
                    intent: Intent::Command(command),
                });
            }
            command => command,
        };
        let copy_text = command.as_ref().and_then(Command::ask_text).unwrap_or(text);
        let lower = text.to_ascii_lowercase();
        let compound = compound_workspace_text(text);
        let copy = if compound {
            None
        } else {
            local_copy::Request::parse(&self.cwd, copy_text)?
        };
        let mut local = if lower.starts_with("/git ")
            || lower == "/git"
            || lower.starts_with("/fs ")
            || lower == "/fs"
            || lower.starts_with("/sudo ")
            || lower == "/sudo"
            || lower.starts_with("/elevate ")
            || lower.starts_with("!sudo ")
            || lower.starts_with("git ")
            || lower.starts_with("sudo ")
            || compound
            || lower.starts_with("move ")
            || lower.starts_with("init ")
            || lower.starts_with("initialize ")
            || (lower.starts_with("copy ") && lower.contains(" to ") && copy.is_none())
        {
            local_tasks::Request::parse(&self.cwd, copy_text)?
        } else {
            None
        };
        let intent = if text.is_empty() {
            Intent::Empty
        } else if compound && let Some(request) = local.take() {
            Intent::Workspace(request)
        } else if let Some(request) = copy {
            Intent::Copy(request)
        } else if let Some(request) = local {
            Intent::Workspace(request)
        } else if self.pending_clarification.is_some()
            && !text.starts_with(['/', '!'])
            && !matches!(text.to_lowercase().as_str(), "exit" | "cancel" | "quit")
        {
            Intent::Clarification
        } else if let Some(request) = local_tasks::Request::parse(&self.cwd, copy_text)? {
            Intent::Workspace(request)
        } else if text == "exit" {
            Intent::Exit
        } else if text == "/" {
            Intent::Help
        } else if let Some(cmd) = text.strip_prefix('!') {
            Intent::Shell(cmd.trim())
        } else if let Some(command) = command {
            Intent::Command(command)
        } else {
            let drops = attachments::detect_file_drops(text, &self.cwd, &self.environment);
            if !drops.is_empty() {
                Intent::Attach(drops)
            } else if text.starts_with('/') {
                Intent::UnknownCommand
            } else if let Some(command) = translation::recognize(text)? {
                Intent::Translated(command)
            } else {
                Intent::Ask
            }
        };
        Ok(ParsedLine { text, intent })
    }

    pub async fn dispatch_line(&mut self, raw: &str) -> Result<ShellAction, Error> {
        let line = self.input_text(raw);
        self.dispatch_parsed(self.parse_line(&line)?).await
    }

    pub(super) async fn dispatch_parsed(
        &mut self,
        line: ParsedLine<'_>,
    ) -> Result<ShellAction, Error> {
        let ParsedLine { text, intent } = line;
        let recorded = match &intent {
            Intent::Secret | Intent::Copy(_) | Intent::Clarification | Intent::Empty => Ok(()),
            Intent::Translated(cmd)
                if crate::shell::commands::Command::parse(cmd)
                    .is_some_and(|command| command.inline_secret()) =>
            {
                Ok(())
            }
            Intent::Translated(cmd) => self.history.record_entries(&[text, cmd]),
            Intent::Command(command)
                if self.editing_plan()
                    || command.inline_secret()
                    || command.settings_assistance() =>
            {
                Ok(())
            }
            _ => self.history.record(text, false),
        };
        if let Err(error) = recorded {
            eprintln!(
                "Could not save shell history: {}",
                self.redact_text(&error.message)?
            );
        }
        match intent {
            Intent::Secret => self.store_secret(text).await,
            Intent::Copy(request) => {
                if let Some(ask) = submitted_ask(text) {
                    self.note_session_ask(ask);
                    self.pending_permission_ask = Some(ask.to_owned());
                }
                self.request_permission(PendingPermission::Copy(request))
                    .map(ShellAction::Continue)
            }
            Intent::Workspace(request) => {
                if let Some(ask) = submitted_ask(text)
                    && (!request.read_only()
                        || Command::parse(text).is_some_and(|command| command.ask_text().is_some()))
                {
                    self.note_session_ask(ask);
                    self.pending_permission_ask = Some(ask.to_owned());
                }
                if request.read_only() && !request.outside_read(&self.cwd)? {
                    let decision = self.evaluate_actions(&request.permission_actions())?;
                    if decision.effect == crate::shell::permissions::policy::Effect::Deny {
                        self.remember_permission_outcome(
                            "Permission denied; no workspace action executed.",
                            self.active_workspace_name(),
                        )?;
                        Err(Error::new(
                            "PermissionDenied",
                            format!("Denied: {} ({})", decision.reason, decision.source),
                        ))
                    } else if decision.effect == crate::shell::permissions::policy::Effect::Ask {
                        self.request_permission(PendingPermission::Workspace(request))
                            .map(ShellAction::Continue)
                    } else {
                        let result = match request.execute_with_context(&self.cancellation.token())
                        {
                            Ok(result) => result,
                            Err(error) => {
                                self.remember_permission_outcome(
                                    &format!("Action failed: {}", error.message),
                                    self.active_workspace_name(),
                                )?;
                                return Err(error);
                            }
                        };
                        if let Some(context) = result.context {
                            self.workspace_context = Some(context);
                            self.persist_session_warning();
                        }
                        if let Some(ask) = self.pending_permission_ask.take() {
                            self.remember_turn(
                                &ask,
                                "workspace_action",
                                &result.output,
                                self.active_workspace_name(),
                            )?;
                        }
                        Ok(ShellAction::Continue(result.output))
                    }
                } else {
                    self.request_permission(PendingPermission::Workspace(request))
                        .map(ShellAction::Continue)
                }
            }
            Intent::Clarification => {
                let result = self.reply_to_clarification(text).await;
                self.finish_queue_clarification(result.as_ref().map(|_| ()))?;
                result
            }
            Intent::Empty => self.submit_empty_line().await,
            Intent::Exit => Ok(ShellAction::Exit),
            Intent::Help => Ok(ShellAction::Continue(format_help("").unwrap_or_default())),
            Intent::Shell(cmd) => self.request_shell_command(cmd),
            Intent::Attach(drops) => self.attach_drops(drops).await,
            Intent::Command(command) => {
                let result = self.dispatch_command(command).await;
                if let Some(args) = text.trim().strip_prefix("/clarify ") {
                    let args = args.trim();
                    if args == "cancel" && result.is_ok() {
                        self.cancel_queue_clarification()?;
                    } else if args != "show" && args != "cancel" {
                        self.finish_queue_clarification(result.as_ref().map(|_| ()))?;
                    }
                }
                result
            }
            Intent::UnknownCommand => Err(unknown_command()),
            Intent::Translated(cmd) => {
                self.attach_mentions(text)?;
                let command = Command::parse(&cmd).ok_or_else(unknown_command)?;
                match self.dispatch_command(command).await? {
                    ShellAction::Continue(out) => Ok(ShellAction::Continue(format!(
                        "Translated natural language -> {cmd}\n{out}"
                    ))),
                    other => Ok(other),
                }
            }
            Intent::Ask => {
                self.attach_mentions(text)?;
                self.run_ask_text_mode(text, AskMode::Bare)
                    .await
                    .map(ShellAction::Continue)
            }
        }
    }

    async fn store_secret(&mut self, line: &str) -> Result<ShellAction, Error> {
        let secret_name = self
            .pending_secret
            .take()
            .ok_or_else(|| Error::type_error("No pending secret."))?;
        if line.trim() == "/cancel" {
            self.pending_retry_command = None;
            return Ok(ShellAction::Continue(
                "Secret entry cancelled. Nothing stored.\n".to_owned(),
            ));
        }
        let value = line.strip_suffix('\r').unwrap_or(line);
        self.require_passkey()?;
        self.save_session_secret(&secret_name, value)?;
        if let Some(retry_cmd) = self.pending_retry_command.take() {
            let act = Box::pin(self.dispatch_line(&retry_cmd)).await?;
            return match act {
                ShellAction::Continue(out) => Ok(ShellAction::Continue(format!(
                    "Stored secret {secret_name}. Retrying `{retry_cmd}`...\n{out}"
                ))),
                other => Ok(other),
            };
        }
        Ok(ShellAction::Continue(format!(
            "Stored secret {secret_name}.\n"
        )))
    }

    async fn submit_empty_line(&mut self) -> Result<ShellAction, Error> {
        if self.pending_confirm {
            let out = self.accept_plan().await?;
            return Ok(ShellAction::Continue(format!("Plan accepted.\n{out}")));
        }
        if !self.ask_queue.is_empty() && self.can_drain_queue() {
            if let Some(out) = self.start_next_queued_ask().await? {
                return Ok(ShellAction::Continue(out));
            }
        }
        Ok(ShellAction::Continue(String::new()))
    }

    pub(super) fn request_shell_command(&mut self, cmd: &str) -> Result<ShellAction, Error> {
        if cmd.is_empty() {
            return Err(Error::type_error("Use !<command> to run a shell command."));
        }
        if cmd.contains(['\r', '\n']) {
            return Err(Error::type_error("Enter one shell command at a time."));
        }
        self.request_permission(PendingPermission::Shell(cmd.to_owned()))
            .map(ShellAction::Continue)
    }

    pub(super) fn next_attachment_id(&self) -> Result<usize, Error> {
        self.attachments
            .last()
            .map_or(0, |att| att.id)
            .checked_add(1)
            .ok_or_else(|| Error::type_error("Too many attachments. Use /paste clear."))
    }

    pub(super) fn attach_file(
        &mut self,
        path: &Path,
        range: Option<(usize, usize)>,
    ) -> Result<&attachments::SessionAttachment, Error> {
        let mut att = attachments::build_session_attachment_with_range(
            self.next_attachment_id()?,
            path,
            range,
        )?;
        if let Some(excerpt) = &att.text_excerpt {
            att.text_excerpt = Some(self.redact_text(excerpt)?);
        }
        self.attachments.push(att);
        self.attachments
            .last()
            .ok_or_else(|| Error::type_error("Attachment was not retained."))
    }

    async fn attach_drops(&mut self, dropped: Vec<FileDropMatch>) -> Result<ShellAction, Error> {
        let mut badges = Vec::new();
        let mut summary_lines = Vec::new();
        let trailing_prompt = dropped
            .last()
            .map(|m| m.remainder.clone())
            .unwrap_or_default();
        for drop_match in dropped {
            let att = self.attach_file(&drop_match.path, None)?;
            let badge = attachments::format_attachment_badge(att);
            summary_lines.push(format!(
                "Attached #{}: {} ({}). Reference it as #{} or by filename in any subsequent prompt.",
                att.id, att.name, att.path.display(), att.id
            ));
            if self.live_output && !trailing_prompt.is_empty() {
                use std::io::Write;
                let _ = writeln!(std::io::stdout(), "{badge}");
                let _ = std::io::stdout().flush();
            }
            badges.push(badge);
        }
        if trailing_prompt.is_empty() {
            let mut out = badges.join("\n");
            out.push('\n');
            out.push_str(&summary_lines.join("\n"));
            out.push('\n');
            return Ok(ShellAction::Continue(out));
        }
        let follow = Box::pin(self.dispatch_line(&trailing_prompt)).await?;
        match follow {
            ShellAction::Continue(out) => {
                if self.live_output {
                    Ok(ShellAction::Continue(out))
                } else {
                    Ok(ShellAction::Continue(format!(
                        "{}\n{out}",
                        badges.join("\n")
                    )))
                }
            }
            other => Ok(other),
        }
    }

    fn attach_mentions(&mut self, text: &str) -> Result<(), Error> {
        if !text.contains('@') {
            return Ok(());
        }
        let inline_mentions =
            crate::attachments::extract_inline_at_mentions(text, &self.cwd, &self.environment);
        for mention in inline_mentions {
            let already_attached = self.attachments.iter().any(|a| a.path == mention.path);
            if !already_attached {
                self.attach_file(&mention.path, mention.line_range)?;
            }
        }
        Ok(())
    }
}
