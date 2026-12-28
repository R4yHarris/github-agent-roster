use super::catalog::format_help;
use crate::Error;
use crate::json::Value;
use crate::shell::session::{Verbosity, safe_session_text};
use crate::shell::{ShellAction, ShellSession};

impl ShellSession {
    pub(super) fn command_quit(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /quit."));
        }
        Ok(ShellAction::Exit)
    }

    pub(super) fn command_help(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args.chars().any(char::is_whitespace) {
            return Err(Error::type_error("Use /help [GROUP|COMMAND]."));
        }
        format_help(raw_args)
            .map(ShellAction::Continue)
            .ok_or_else(super::unknown_command)
    }

    pub(super) fn command_clear(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /clear."));
        }
        self.loaded_context_hint_dirs.clear();
        Ok(ShellAction::ClearScreen)
    }

    pub(super) fn command_compact(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() && raw_args != "--aggressive" {
            return Err(Error::type_error("Use /compact [--aggressive]."));
        }
        let aggressive = raw_args == "--aggressive";
        let (before, after, freed_chars) = self.compact_conversation_history(aggressive);
        if aggressive {
            self.loaded_context_hint_dirs.clear();
        }
        let out = format!(
            "Compacted conversation history: {before} -> {after} turn(s) (~{freed_chars} chars freed). System prompt prefix cache remains byte-stable.\n"
        );
        Ok(ShellAction::Continue(out))
    }

    pub(super) fn command_redraw(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /redraw."));
        }
        Ok(ShellAction::Redraw)
    }

    pub(super) fn command_statusbar(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !matches!(raw_args, "on" | "off") {
            return Err(Error::type_error("Use /statusbar on or /statusbar off."));
        }
        self.statusbar = raw_args == "on";
        Ok(ShellAction::Continue(format!("Status bars {raw_args}.\n")))
    }

    pub(super) fn command_debug(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if !matches!(raw_args, "on" | "off" | "status") {
            return Err(Error::type_error(
                "Use /debug on, /debug off, or /debug status.",
            ));
        }
        if raw_args != "status" {
            self.debug.set_enabled(raw_args == "on")?;
        }
        let state = if self.debug.enabled() { "on" } else { "off" };
        Ok(ShellAction::Continue(format!("Debug logging {state}.\n")))
    }

    pub(super) fn command_history(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if let Some(query) = raw_args.strip_prefix("search ").map(str::trim) {
            if query.is_empty() || query.len() > 120 || query.chars().any(char::is_control) {
                return Err(Error::type_error(
                    "Use /history search QUERY with 1-120 bytes and no control characters.",
                ));
            }
            let matches = self
                .history
                .search(&self.environment, query, 21)
                .into_iter()
                .filter(|line| !line.eq_ignore_ascii_case(&format!("/history search {query}")))
                .take(20)
                .collect::<Vec<_>>();
            if matches.is_empty() {
                return Ok(ShellAction::Continue(
                    "No safe history matches.\n".to_owned(),
                ));
            }
            let mut out = String::from("History matches (newest first):\n");
            for (index, line) in matches.iter().enumerate() {
                out.push_str(&format!("{}. {line}\n", index + 1));
            }
            return Ok(ShellAction::Continue(out));
        }
        if !raw_args.is_empty() {
            return Err(Error::type_error("Use /history or /history search QUERY."));
        }
        let tail = self.history.recent(&self.environment, 20);
        if tail.is_empty() {
            Ok(ShellAction::Continue("No stored commands.\n".to_owned()))
        } else {
            Ok(ShellAction::Continue(format!("{}\n", tail.join("\n"))))
        }
    }

    pub(super) fn command_session(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let mut words = raw_args.split_whitespace();
        let mut status = false;
        let mut json = false;
        for word in words.by_ref() {
            match word {
                "status" if !status => status = true,
                "--json" if !json => json = true,
                _ => return Err(Error::type_error("Use /session [status] [--json].")),
            }
        }
        let workspace = self.workspace_context.as_ref().map(|context| {
            Value::object(vec![
                (
                    "repository",
                    Value::string(&context.repository.display().to_string()),
                ),
                (
                    "requestedWorktree",
                    context
                        .requested_worktree
                        .as_ref()
                        .map_or(Value::Null, |path| {
                            Value::string(&path.display().to_string())
                        }),
                ),
                (
                    "worktree",
                    context.worktree.as_ref().map_or(Value::Null, |path| {
                        Value::string(&path.display().to_string())
                    }),
                ),
                (
                    "branch",
                    context.branch.as_deref().map_or(Value::Null, Value::string),
                ),
                (
                    "target",
                    Value::string(&context.target().display().to_string()),
                ),
                ("ready", Value::Boolean(context.ready())),
            ])
        });
        let last_ask = self
            .last_ask_text
            .as_deref()
            .map(|text| self.redact_text(&safe_session_text(text)))
            .transpose()?;
        let last_result = self
            .conversation_turns
            .last()
            .map(|turn| self.redact_text(&turn.assistant))
            .transpose()?;
        if json {
            let turns = self
                .conversation_turns
                .iter()
                .map(|turn| {
                    Ok(Value::object(vec![
                        ("user", Value::string(&self.redact_text(&turn.user)?)),
                        (
                            "toolSummary",
                            Value::string(&self.redact_text(&turn.tool_summary)?),
                        ),
                        (
                            "assistant",
                            Value::string(&self.redact_text(&turn.assistant)?),
                        ),
                        (
                            "targetRepo",
                            turn.target_repo
                                .as_deref()
                                .map_or(Value::Null, Value::string),
                        ),
                    ]))
                })
                .collect::<Result<Vec<_>, Error>>()?;
            let output = Value::object(vec![
                ("id", Value::string(self.permission_store.session_id())),
                ("memory", Value::string("process-local")),
                ("cwd", Value::string(&self.cwd.display().to_string())),
                ("workspace", workspace.unwrap_or(Value::Null)),
                (
                    "lastAsk",
                    last_ask.map_or(Value::Null, |text| Value::string(&text)),
                ),
                (
                    "lastResult",
                    last_result.map_or(Value::Null, |text| Value::string(&text)),
                ),
                (
                    "turnCount",
                    Value::Number(self.conversation_turns.len() as f64),
                ),
                ("turns", Value::Array(turns)),
            ])
            .json();
            return Ok(ShellAction::Continue(format!(
                "{}\n",
                self.redact_text(&output)?
            )));
        }
        let preview = |value: &str| {
            let lines = value
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>();
            let text = lines.join(" ");
            if text.chars().count() > 240 {
                if lines.len() > 1 {
                    let head: String = text.chars().take(120).collect();
                    let tail: String = lines
                        .last()
                        .copied()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect();
                    format!("{head} ... {tail}")
                } else {
                    let head: String = text.chars().take(240).collect();
                    format!("{head} ...")
                }
            } else {
                text
            }
        };
        let mut out = format!(
            "Session: {} (process-local)\nCwd: {}\n",
            self.permission_store.session_id(),
            self.cwd.display()
        );
        if let Some(context) = &self.workspace_context {
            out.push_str(&format!(
                "Workspace: {}\nRepository: {}\nBranch: {}\n",
                context.target().display(),
                context.repository.display(),
                context.branch.as_deref().unwrap_or("-")
            ));
            if let Some(requested) = &context.requested_worktree
                && !crate::shell::session::same_workspace_path(requested, context.target())
            {
                out.push_str(&format!(
                    "Requested worktree alias: {} (preserved; redirects to selected worktree)\n",
                    requested.display()
                ));
            }
            if !context.ready() {
                out.push_str("Workspace warning: selected Git marker is missing; inspect before continuing.\n");
            }
        } else {
            out.push_str("Workspace: -\n");
        }
        out.push_str(&format!(
            "Memory: {} recent turn(s); /history is separate persisted command history.\n",
            self.conversation_turns.len()
        ));
        if let Some(ask) = last_ask {
            out.push_str(&format!("Last Ask: {}\n", preview(&ask)));
        }
        if let Some(result) = last_result {
            out.push_str(&format!("Last result: {}\n", preview(&result)));
        }
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_verbosity(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        self.verbosity = match raw_args {
            "" => self.verbosity,
            "quiet" => Verbosity::Quiet,
            "normal" => Verbosity::Normal,
            "verbose" => Verbosity::Verbose,
            _ => return Err(Error::type_error("Use /verbosity [quiet|normal|verbose].")),
        };
        Ok(ShellAction::Continue(format!(
            "Verbosity: {}\n",
            self.verbosity.label()
        )))
    }
}
