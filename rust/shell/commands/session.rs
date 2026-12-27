use super::catalog::format_help;
use crate::Error;
use crate::shell::session::Verbosity;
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
