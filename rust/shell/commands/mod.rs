mod agents;
mod ask;
mod board;
mod catalog;
mod feedback;
mod identity;
mod media;
mod model;
mod notify;
mod queue;
mod recovery;
mod session;
mod settings;
mod status;
mod todos;
mod tools;
mod why;
mod workspace;

use crate::Error;
use crate::shell::{ShellAction, ShellSession};
use recovery::Checkpoint;

pub(super) use notify::NotifyMode;
pub(super) use todos::{clear_todos, format_todos, observe_todos};

pub use catalog::{
    COMMAND_GROUPS, CommandPage, canonical_command, commands, complete_command, format_help,
};
pub use feedback::{SHELL_EVALUATION_USAGE, ShellEvaluation, parse_shell_evaluation_args};

pub(super) fn unknown_command() -> Error {
    Error::new("Error", "Unknown command. /help lists commands.")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verb {
    Quit,
    Help,
    Clear,
    Compact,
    Route,
    Paste,
    Copy,
    Export,
    Voice,
    Update,
    Redraw,
    Statusbar,
    Notify,
    Debug,
    History,
    Session,
    Sessions,
    Context,
    Usage,
    Status,
    Todos,
    Agents,
    Model,
    Effort,
    Provider,
    Fleet,
    Config,
    Settings,
    Vault,
    Doctor,
    Stats,
    Learn,
    Recommend,
    Eval,
    Log,
    Queue,
    Clarify,
    Question,
    Btw,
    Ask,
    Plan,
    Map,
    Diff,
    Worktrees,
    Recap,
    Board,
    Issues,
    Issue,
    Remediate,
    Publish,
    Stop,
    Batch,
    Steer,
    Checkpoint(Checkpoint),
    Resume,
    Waves,
    Run,
    Review,
    Retry,
    Auth,
    Identity,
    Passkey,
    Verbosity,
    Permissions,
    Directory,
    Exec,
    Why,
    Tools,
}

pub(super) struct Command<'a> {
    verb: Verb,
    args: &'a str,
}

impl<'a> Command<'a> {
    pub(super) fn parse(line: &'a str) -> Option<Self> {
        let body = line.strip_prefix('/')?;
        let (name, args) = body
            .split_once(|ch| matches!(ch, ' ' | '\t'..='\r'))
            .unwrap_or((body, ""));
        let verb = match if name == "sessions" {
            "sessions"
        } else {
            canonical_command(name)
        } {
            "quit" => Verb::Quit,
            "help" => Verb::Help,
            "clear" => Verb::Clear,
            "compact" => Verb::Compact,
            "route" => Verb::Route,
            "paste" => Verb::Paste,
            "copy" => Verb::Copy,
            "export" => Verb::Export,
            "voice" => Verb::Voice,
            "update" => Verb::Update,
            "redraw" => Verb::Redraw,
            "statusbar" => Verb::Statusbar,
            "notify" => Verb::Notify,
            "debug" => Verb::Debug,
            "history" => Verb::History,
            "session" => Verb::Session,
            "sessions" => Verb::Sessions,
            "context" => Verb::Context,
            "usage" => Verb::Usage,
            "status" => Verb::Status,
            "todos" => Verb::Todos,
            "agents" => Verb::Agents,
            "model" => Verb::Model,
            "effort" => Verb::Effort,
            "provider" => Verb::Provider,
            "fleet" => Verb::Fleet,
            "config" => Verb::Config,
            "settings" => Verb::Settings,
            "vault" => Verb::Vault,
            "doctor" => Verb::Doctor,
            "stats" => Verb::Stats,
            "learn" => Verb::Learn,
            "recommend" => Verb::Recommend,
            "eval" => Verb::Eval,
            "log" => Verb::Log,
            "queue" => Verb::Queue,
            "clarify" => Verb::Clarify,
            "question" => Verb::Question,
            "btw" => Verb::Btw,
            "ask" => Verb::Ask,
            "plan" => Verb::Plan,
            "map" => Verb::Map,
            "diff" => Verb::Diff,
            "worktrees" => Verb::Worktrees,
            "recap" => Verb::Recap,
            "board" => Verb::Board,
            "issues" => Verb::Issues,
            "issue" => Verb::Issue,
            "remediate" => Verb::Remediate,
            "publish" => Verb::Publish,
            "stop" => Verb::Stop,
            "batch" => Verb::Batch,
            "steer" => Verb::Steer,
            "checkpoints" => Verb::Checkpoint(Checkpoint::List),
            "rewind" if name == "undo" => Verb::Checkpoint(Checkpoint::Undo),
            "rewind" => Verb::Checkpoint(Checkpoint::Rewind),
            "resume" => Verb::Resume,
            "waves" => Verb::Waves,
            "run" => Verb::Run,
            "review" => Verb::Review,
            "retry" => Verb::Retry,
            "auth" => Verb::Auth,
            "identity" => Verb::Identity,
            "passkey" => Verb::Passkey,
            "verbosity" => Verb::Verbosity,
            "permissions" => Verb::Permissions,
            "directory" => Verb::Directory,
            "exec" => Verb::Exec,
            "why" => Verb::Why,
            "tools" => Verb::Tools,
            _ => return None,
        };
        Some(Self {
            verb,
            args: args.trim(),
        })
    }

    pub(super) fn starts_work(&self) -> bool {
        matches!(self.verb, Verb::Run | Verb::Retry | Verb::Question)
            || (self.is_plan() && !ask::plan_edit_requested(self.args))
            || self.settings_assistance()
            || (self.verb == Verb::Ask && ask::ask_command_starts_work(self.args))
            || (self.verb == Verb::Queue && self.args == "run")
            || (self.verb == Verb::Clarify && !matches!(self.args, "" | "show" | "cancel"))
    }

    pub(super) fn settings_assistance(&self) -> bool {
        self.verb == Verb::Settings && self.args.starts_with("assist ")
    }

    pub(super) fn is_plan(&self) -> bool {
        self.verb == Verb::Plan
    }

    pub(super) fn is_why(&self) -> bool {
        self.verb == Verb::Why
    }

    pub(super) fn ask_text(&self) -> Option<&'a str> {
        (self.verb == Verb::Ask && ask::ask_command_starts_work(self.args)).then_some(self.args)
    }

    pub(super) fn inline_secret(&self) -> bool {
        self.verb == Verb::Auth
            && self
                .args
                .split_whitespace()
                .next()
                .is_some_and(|verb| matches!(verb.to_ascii_lowercase().as_str(), "token" | "set"))
            && self.args.split_whitespace().nth(2).is_some()
    }
}

impl ShellSession {
    pub(super) async fn dispatch_command(
        &mut self,
        command: Command<'_>,
    ) -> Result<ShellAction, Error> {
        let Command { verb, args } = command;
        match verb {
            Verb::Quit => self.command_quit(args),
            Verb::Help => self.command_help(args),
            Verb::Clear => self.command_clear(args),
            Verb::Compact => self.command_compact(args),
            Verb::Route => self.command_route(args),
            Verb::Paste => self.command_paste(args),
            Verb::Copy => self.command_copy(args),
            Verb::Export => self.command_export(args),
            Verb::Voice => self.command_voice(args).await,
            Verb::Update => self.command_update(args),
            Verb::Redraw => self.command_redraw(args),
            Verb::Statusbar => self.command_statusbar(args),
            Verb::Notify => self.command_notify(args),
            Verb::Debug => self.command_debug(args),
            Verb::History => self.command_history(args),
            Verb::Session => self.command_session(args),
            Verb::Sessions => self.command_sessions(args),
            Verb::Context => self.command_context(args),
            Verb::Usage => self.command_usage(args),
            Verb::Status => self.command_status(args).await,
            Verb::Todos => Ok(ShellAction::Continue(format_todos(
                &self.display,
                args,
                &self.redaction_config()?,
            )?)),
            Verb::Agents => self.command_agents(args),
            Verb::Model => self.command_model(args).await,
            Verb::Effort => self.command_effort(args),
            Verb::Provider => self.command_provider(args),
            Verb::Fleet => self.command_fleet(args).await,
            Verb::Config => self.command_config(args).await,
            Verb::Settings => self.command_settings(args).await,
            Verb::Vault => self.command_vault(args),
            Verb::Doctor => self.command_doctor(args).await,
            Verb::Stats => self.command_stats(args).await,
            Verb::Learn => self.command_learn(args),
            Verb::Recommend => self.command_recommend(args).await,
            Verb::Eval => self.command_eval(args).await,
            Verb::Log => self.command_log(args),
            Verb::Queue => self.command_queue(args).await,
            Verb::Clarify => self.command_clarify(args).await,
            Verb::Question => self.command_question(args).await,
            Verb::Btw => self.command_btw(args).await,
            Verb::Ask => self.command_ask(args).await,
            Verb::Plan => self.command_plan(args).await,
            Verb::Map => self.command_map(args),
            Verb::Diff => self.command_diff(args),
            Verb::Worktrees => self.command_worktrees(args),
            Verb::Recap => self.command_recap(args),
            Verb::Board => self.command_board(args).await,
            Verb::Issues => self.command_issues(args),
            Verb::Issue => self.command_issue(args),
            Verb::Remediate => self.command_remediate(args).await,
            Verb::Publish => self.command_publish(args),
            Verb::Stop => self.command_stop(args),
            Verb::Batch => Err(Error::new(
                "Error",
                "One seat at a time. Worktrees are isolated.",
            )),
            Verb::Steer => self.command_steer(args),
            Verb::Checkpoint(action) => self.command_checkpoints(action, args),
            Verb::Resume => self.command_resume(args),
            Verb::Waves => self.command_waves(args),
            Verb::Run => self.command_run(args).await,
            Verb::Review => self.command_review(args),
            Verb::Retry => self.command_retry(args).await,
            Verb::Auth => self.command_auth(args),
            Verb::Identity => self.command_identity(args),
            Verb::Passkey => self.command_passkey(args),
            Verb::Verbosity => self.command_verbosity(args),
            Verb::Permissions => self.command_permissions(args),
            Verb::Directory => self.command_directory(args),
            Verb::Exec => self.request_shell_command(args),
            Verb::Why => self.command_why(args),
            Verb::Tools => self.command_tools(args),
        }
    }
}
