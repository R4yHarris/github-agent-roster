use crate::Error;
use crate::shell::session::safe_session_text;
use crate::shell::{ShellAction, ShellSession, clean_display};
use std::time::Instant;

const WITHHELD_EVIDENCE: &str = "(withheld: redaction was unavailable)";
pub(super) const EVIDENCE_LIMIT: usize = 400;
pub(super) const ASK_LIMIT: usize = 160;
pub(super) const FAILURE_HINT: &str = "Run /why for the cause and next steps.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Category {
    Permission,
    Cancelled,
    Timeout,
    Model,
    Credential,
    Configuration,
    Tool,
    Workspace,
    Usage,
    Internal,
}

impl Category {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Model => "model",
            Self::Credential => "credential",
            Self::Configuration => "configuration",
            Self::Tool => "tool",
            Self::Workspace => "workspace",
            Self::Usage => "usage",
            Self::Internal => "internal",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Permission => "PERMISSION",
            Self::Cancelled => "CANCELLED",
            Self::Timeout => "TIMEOUT",
            Self::Model => "MODEL",
            Self::Credential => "CREDENTIAL",
            Self::Configuration => "CONFIGURATION",
            Self::Tool => "TOOL",
            Self::Workspace => "WORKSPACE",
            Self::Usage => "USAGE",
            Self::Internal => "INTERNAL",
        }
    }

    pub(super) fn cause(self) -> &'static str {
        match self {
            Self::Permission => {
                "The action was refused by a Roster permission decision (menu answer, rule or read-only mode) or by the operating system."
            }
            Self::Cancelled => {
                "The run was cancelled before it finished, so its work is unverified."
            }
            Self::Timeout => {
                "A time limit expired before the model, a tool or a check answered, so the work was cancelled and is unverified."
            }
            Self::Model => {
                "The model endpoint was unreachable, refused the request or returned a response Roster could not use."
            }
            Self::Credential => {
                "A credential, API key or passkey verification is missing, wrong or not yet approved."
            }
            Self::Configuration => {
                "Roster configuration, a private state root or a setting is missing, invalid or changed while an approval was pending."
            }
            Self::Tool => {
                "A command, tool, check or review could not start or did not finish successfully."
            }
            Self::Workspace => {
                "Roster could not safely create or use the requested worktree, branch or repository state; nothing was overwritten."
            }
            Self::Usage => "The command was not recognized or was used with the wrong arguments.",
            Self::Internal => {
                "Roster did not recognize this failure; the evidence below is the redacted error text."
            }
        }
    }

    pub(super) fn next(self) -> &'static [&'static str] {
        match self {
            Self::Permission => &[
                "Run /permissions list to see the mode, rules and grants that apply.",
                "Run /permissions test ACTION TARGET to see how a rule would decide without running anything.",
                "Repeat the request and approve it in the permission menu if you intend to allow it.",
            ],
            Self::Cancelled => &[
                "Run /status to see what state the run was left in.",
                "Run /retry to run the last Ask again, or /resume to inspect an earlier run.",
            ],
            Self::Timeout => &[
                "Run /status to check the configured model and endpoint.",
                "Run /doctor to check prerequisites before trying again.",
                "Run /retry once the endpoint responds.",
            ],
            Self::Model => &[
                "Run /status to see the configured model and endpoint.",
                "Run /model to review the model, or /provider to see the profile host.",
                "Run /doctor to check prerequisites, then /retry.",
            ],
            Self::Credential => &[
                "Run /auth status to see which credentials are available.",
                "Run /passkey status, then /passkey verify if verification is required.",
                "Run /vault status to review credential storage without printing values.",
            ],
            Self::Configuration => &[
                "Run /settings status to review the effective settings.",
                "Run /config to show the redacted private configuration and /config path to find it.",
                "Run /doctor to check prerequisites; use roster onboard for first-time setup.",
            ],
            Self::Tool => &[
                "Run /doctor to check that git, cargo and the other prerequisites are installed.",
                "Run /log with the issue number to read the last seat output.",
                "Run /retry after fixing the tool or check.",
            ],
            Self::Workspace => &[
                "Run /worktrees to list registered worktrees and their Git state.",
                "Run /git status to inspect the repository.",
                "Choose a new name or path, for example /git worktree add NAME --path PATH, or remove a stale worktree yourself after inspecting it.",
            ],
            Self::Usage => &[
                "Run /help to list commands.",
                "Run /help COMMAND for its usage and an example.",
            ],
            Self::Internal => &[
                "Run /doctor to check prerequisites and configuration.",
                "Run /status to see the current run state.",
                "Run /debug on, repeat the action, then /log debug for metadata-only diagnostics.",
            ],
        }
    }
}

const MESSAGE_RULES: &[(Category, &[&str])] = &[
    (
        Category::Configuration,
        &[
            "not a regular unlinked file",
            "unlinked state root",
            "invalid roster config",
            "no model configured",
            "changed during approval",
        ],
    ),
    (
        Category::Workspace,
        &[
            "worktree destination already exists",
            "worktree already registered",
            "is registered at",
        ],
    ),
    (
        Category::Credential,
        &[
            "passkey",
            "api key",
            "credential not found",
            "secret input is pending",
            "hidden value",
        ],
    ),
    (
        Category::Permission,
        &[
            "permission menu",
            "permission request",
            "cannot grant approval",
            "permission denied",
        ],
    ),
    (Category::Cancelled, &["run cancelled"]),
    (Category::Timeout, &["timed out", "timeout", "wall-clock"]),
    (
        Category::Model,
        &[
            "llm request",
            "llm response",
            "llm stream",
            "model request",
            "the model ",
            "completion gate",
        ],
    ),
    (
        Category::Tool,
        &[
            "could not start",
            "cannot run ",
            "verification failed",
            "toolchain",
            "shell command failed",
        ],
    ),
];

fn from_code(code: &str) -> Option<Category> {
    Some(match code {
        "ROSTER_CANCELLED" => Category::Cancelled,
        "ROSTER_TASK_TIMEOUT" | "ROSTER_LLM_TIMEOUT" | "ROSTER_LLM_STALL" | "ETIMEDOUT" => {
            Category::Timeout
        }
        "ROSTER_MODEL_REQUEST_LIMIT" | "ROSTER_LLM_BODY_LIMIT" => Category::Model,
        "authentication" | "E_CREDENTIAL_MISSING" | "ROSTER_SECRET_RESOLUTION" => {
            Category::Credential
        }
        "ROSTER_POLICY_DENIED" => Category::Permission,
        "ROSTER_STALE_CONFIG"
        | "E_STATE_ROOT"
        | "E_STATE_SIZE"
        | "E_SCOPE"
        | "ROSTER_ANALYTICS_CONFIG" => Category::Configuration,
        "ROSTER_TOOL_DENIED"
        | "ROSTER_PROCESS_INPUT"
        | "ROSTER_PROCESS_CLEANUP"
        | "ROSTER_NATIVE_UNSUPPORTED" => Category::Tool,
        "ROSTER_DIRTY_WORKTREE"
        | "E_WORKTREE_KEY"
        | "ROSTER_GIT_FAILED"
        | "ROSTER_LOCAL_IGNORE"
        | "E_REPO_ROOT"
        | "E_GIT_METADATA" => Category::Workspace,
        _ => return None,
    })
}

fn from_typed_name(name: &str) -> Option<Category> {
    Some(match name {
        "PermissionDenied" | "RunBlocked" => Category::Permission,
        "Cancelled" | "RunCancelled" => Category::Cancelled,
        "OwnedCheckTimeout" => Category::Timeout,
        "PasskeyDenied" | "PasskeyError" | "CredentialStoreError" => Category::Credential,
        "StateRootError" | "StateScopeError" => Category::Configuration,
        "UnknownCoderTool"
        | "MalformedCoderTools"
        | "ToolUsageError"
        | "ToolAccessError"
        | "OwnedCheckExit"
        | "OwnedInputError"
        | "OwnedProcessCleanupError"
        | "RunFailed" => Category::Tool,
        "WorkspaceError"
        | "CopyError"
        | "DirtyWorktree"
        | "WorktreeOwnershipError"
        | "OutsideWorktreeError"
        | "RepoStateError"
        | "RepoLockError" => Category::Workspace,
        "SessionNotFound" => Category::Usage,
        _ => return None,
    })
}

fn from_message(message: &str) -> Option<Category> {
    let lower = message.to_lowercase();
    let trimmed = lower.trim_start();
    if trimmed.starts_with("denied") {
        return Some(Category::Permission);
    }
    if let Some((category, _)) = MESSAGE_RULES
        .iter()
        .find(|(_, phrases)| phrases.iter().any(|phrase| lower.contains(phrase)))
    {
        return Some(*category);
    }
    (trimmed.starts_with("use /") || lower.contains("unknown command")).then_some(Category::Usage)
}

fn from_loose_name(name: &str) -> Option<Category> {
    Some(match name {
        "ModelError"
        | "ChatError"
        | "ModelProbeError"
        | "ModelRequestLimitError"
        | "SeatModelUnavailable" => Category::Model,
        "TypeError" => Category::Usage,
        _ => return None,
    })
}

pub(super) fn classify(error_name: &str, error_code: Option<&str>, message: &str) -> Category {
    error_code
        .and_then(from_code)
        .or_else(|| from_typed_name(error_name))
        .or_else(|| from_message(message))
        .or_else(|| from_loose_name(error_name))
        .unwrap_or(Category::Internal)
}

pub(super) fn single_line(text: &str, limit: usize) -> String {
    let clean = safe_session_text(text);
    let joined = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        return joined;
    }
    let mut bounded = joined
        .chars()
        .take(limit.saturating_sub(3))
        .collect::<String>();
    bounded.push_str("...");
    bounded
}

pub(super) struct FailureRecord {
    pub(super) category: Category,
    pub(super) error_name: &'static str,
    pub(super) error_code: Option<&'static str>,
    pub(super) message: String,
    pub(super) ask_summary: String,
    pub(super) recorded_at: Instant,
    pub(super) resolved: bool,
}

impl ShellSession {
    pub(super) fn track_submission(&mut self, line: &str) -> bool {
        let trimmed = line.trim();
        let command = super::commands::Command::parse(trimmed);
        if command
            .as_ref()
            .is_some_and(super::commands::Command::is_why)
        {
            return false;
        }
        let excluded = self.pending_secret.is_some()
            || self.pending_permission.is_some()
            || self.editing_plan()
            || command
                .as_ref()
                .is_some_and(|command| command.inline_secret() || command.settings_assistance());
        self.submitted_line = if excluded {
            String::new()
        } else {
            trimmed.to_owned()
        };
        true
    }

    pub(super) fn observe_submission(&mut self, result: &Result<(ShellAction, bool), Error>) {
        match result {
            Err(error) => self.note_failure(error),
            Ok((_, true)) => self.note_work_outcome(),
            Ok(_) => {}
        }
    }

    pub(super) fn note_failure(&mut self, error: &Error) {
        self.note_failure_parts(error.name, error.code, &error.message);
    }

    pub(super) fn note_failure_parts(
        &mut self,
        name: &'static str,
        code: Option<&'static str>,
        message: &str,
    ) {
        let category = classify(name, code, message);
        let record = FailureRecord {
            category,
            error_name: name,
            error_code: code,
            message: self
                .bounded_redaction(message, EVIDENCE_LIMIT)
                .unwrap_or_else(|| WITHHELD_EVIDENCE.to_owned()),
            ask_summary: self
                .bounded_redaction(&self.submitted_line, ASK_LIMIT)
                .unwrap_or_default(),
            recorded_at: Instant::now(),
            resolved: false,
        };
        self.failure_hint_pending = category != Category::Usage;
        self.last_failure = Some(record);
    }

    pub(super) fn bounded_redaction(&self, text: &str, limit: usize) -> Option<String> {
        let redacted = self.redact_text(text).ok()?;
        Some(single_line(&redacted, limit))
    }

    pub(super) fn note_work_outcome(&mut self) {
        if self.pending_permission.is_some()
            || self.pending_secret.is_some()
            || self.pending_clarification.is_some()
            || self.pending_confirm
        {
            return;
        }
        let state = clean_display(self.display.get("state"), "");
        match state.as_str() {
            "failed" => self.note_run_state("RunFailed", &state),
            "blocked" => self.note_run_state("RunBlocked", &state),
            "cancelled" => self.note_run_state("RunCancelled", &state),
            _ => self.note_work_success(),
        }
    }

    fn note_run_state(&mut self, name: &'static str, state: &str) {
        let message = format!(
            "The run ended in the {state} state without an error message; its output above has the details."
        );
        self.note_failure_parts(name, None, &message);
    }

    pub(super) fn note_work_success(&mut self) {
        if let Some(record) = &mut self.last_failure {
            record.resolved = true;
        }
    }

    pub(super) fn take_failure_hint(&mut self) -> Option<&'static str> {
        std::mem::take(&mut self.failure_hint_pending).then_some(FAILURE_HINT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::commands::commands;

    fn category(name: &str, code: Option<&str>, message: &str) -> Category {
        classify(name, code, message)
    }

    #[test]
    fn classification_table_covers_real_operator_strings() {
        let cases: &[(&str, Option<&str>, &str, Category)] = &[
            (
                "Error",
                None,
                "Worktree destination already exists: D:\\Barberlytics\\.worktrees\\rust-backend-migration. Choose a new --path; nothing was overwritten.",
                Category::Workspace,
            ),
            (
                "Error",
                None,
                "Action failed: Worktree destination already exists: D:\\Barberlytics\\.worktrees\\rust-backend-migration",
                Category::Workspace,
            ),
            (
                "Error",
                None,
                "State path D:\\Barberlytics\\.worktrees\\rust-backend-migration is not a regular unlinked file; preserve it and choose a private, unlinked state root.",
                Category::Configuration,
            ),
            (
                "Error",
                None,
                "Cannot run cargo_test: Child process could not start",
                Category::Tool,
            ),
            (
                "Error",
                None,
                "Cannot run cargo_test: no usable installed Cargo/rustc toolchain was found",
                Category::Tool,
            ),
            (
                "Error",
                None,
                "Branch feat/x is registered at //wsl.localhost/Ubuntu/home/ray/x but that worktree is missing, linked outside this repository or stale. Inspect it before retrying; nothing was overwritten.",
                Category::Workspace,
            ),
            (
                "Error",
                None,
                "Worktree already registered at D:\\w\\x",
                Category::Workspace,
            ),
            (
                "PermissionDenied",
                None,
                "Denied: protected path (managed policy)",
                Category::Permission,
            ),
            (
                "Error",
                None,
                "Denied. No action taken. Adjust the request and try again if needed.",
                Category::Permission,
            ),
            (
                "TypeError",
                None,
                "Use the terminal permission menu. Commands cannot grant approval.",
                Category::Permission,
            ),
            ("Error", None, "Run cancelled.", Category::Cancelled),
            (
                "Error",
                Some("ROSTER_CANCELLED"),
                "anything",
                Category::Cancelled,
            ),
            (
                "Error",
                Some("ROSTER_TASK_TIMEOUT"),
                "Task wall-clock budget exhausted after 5 ms; work was cancelled and remains unverified.",
                Category::Timeout,
            ),
            (
                "ModelError",
                None,
                "Model request timed out. Check /status and /doctor before retrying.",
                Category::Timeout,
            ),
            (
                "ModelError",
                None,
                "The LLM request failed. Check the endpoint and connection.",
                Category::Model,
            ),
            (
                "ModelError",
                None,
                "The LLM response was not valid JSON.",
                Category::Model,
            ),
            (
                "Incomplete",
                None,
                "The model declined a native workspace action.",
                Category::Model,
            ),
            (
                "ChatError",
                Some("authentication"),
                "An LLM API key is required.",
                Category::Credential,
            ),
            (
                "Error",
                None,
                "An LLM API key is required. Set the configured environment variable or vault entry.",
                Category::Credential,
            ),
            (
                "PasskeyDenied",
                None,
                "Passkey verifier timed out after 30 seconds.",
                Category::Credential,
            ),
            (
                "TypeError",
                None,
                "Passkey verification is required for this action; run /passkey verify first.",
                Category::Credential,
            ),
            (
                "TypeError",
                None,
                "Secret input is pending. Enter the hidden value or /cancel before using commands.",
                Category::Credential,
            ),
            (
                "Error",
                None,
                "No model configured. Use /settings assist for offline guidance or roster onboard.",
                Category::Configuration,
            ),
            (
                "Error",
                None,
                "Invalid roster config: llm.base_url must be https",
                Category::Configuration,
            ),
            (
                "Error",
                None,
                "Fleet or private settings changed during approval; nothing was written.",
                Category::Configuration,
            ),
            (
                "Incomplete",
                None,
                "Verification failed for cargo_test (exit_code=101)",
                Category::Tool,
            ),
            (
                "Error",
                None,
                "Unknown command. /help lists commands.",
                Category::Usage,
            ),
            ("TypeError", None, "Use /why [--json].", Category::Usage),
            (
                "Error",
                None,
                "Use /queue list before recalling.",
                Category::Usage,
            ),
            (
                "WorkspaceError",
                None,
                "State path D:\\x\\.worktrees\\timeout-fix moved",
                Category::Workspace,
            ),
            (
                "Error",
                None,
                "disk exploded in an unforeseen way",
                Category::Internal,
            ),
        ];
        for (name, code, message, expected) in cases {
            assert_eq!(
                category(name, *code, message),
                *expected,
                "{name} {message}"
            );
        }
    }

    #[test]
    fn worktree_paths_never_steer_classification() {
        assert_eq!(
            category(
                "Error",
                None,
                "State path D:\\r\\.worktrees\\timeout-model\\x is not a regular unlinked file"
            ),
            Category::Configuration
        );
        assert_eq!(
            category(
                "Error",
                None,
                "Worktree destination already exists: D:\\r\\.worktrees\\passkey-timeout"
            ),
            Category::Workspace
        );
    }

    #[test]
    fn code_and_typed_name_win_over_message_wording() {
        assert_eq!(
            category(
                "Error",
                Some("ROSTER_LLM_TIMEOUT"),
                "The LLM request failed."
            ),
            Category::Timeout
        );
        assert_eq!(
            category(
                "PermissionDenied",
                None,
                "Denied: model request timed out (rule)"
            ),
            Category::Permission
        );
    }

    #[test]
    fn every_category_has_cause_and_one_to_three_steps() {
        for category in [
            Category::Permission,
            Category::Cancelled,
            Category::Timeout,
            Category::Model,
            Category::Credential,
            Category::Configuration,
            Category::Tool,
            Category::Workspace,
            Category::Usage,
            Category::Internal,
        ] {
            assert!(!category.cause().is_empty());
            assert!((1..=3).contains(&category.next().len()), "{category:?}");
            assert_eq!(category.label().to_lowercase(), category.key());
        }
    }

    #[test]
    fn next_steps_mention_only_catalog_commands() {
        let known = |word: &str| {
            commands()
                .iter()
                .any(|page| page.name == word || page.aliases.contains(&word))
        };
        let mut seen = 0;
        for category in [
            Category::Permission,
            Category::Cancelled,
            Category::Timeout,
            Category::Model,
            Category::Credential,
            Category::Configuration,
            Category::Tool,
            Category::Workspace,
            Category::Usage,
            Category::Internal,
        ] {
            for step in category.next() {
                for word in slash_words(step) {
                    seen += 1;
                    assert!(known(&word), "/{word} in {category:?}: {step}");
                }
            }
        }
        assert!(seen >= 20);
        assert!(known("why"));
    }

    fn slash_words(text: &str) -> Vec<String> {
        let chars = text.chars().collect::<Vec<_>>();
        let mut words = Vec::new();
        for (index, ch) in chars.iter().enumerate() {
            let starts_word = index == 0 || !chars[index - 1].is_alphanumeric();
            if *ch == '/' && starts_word {
                let word = chars[index + 1..]
                    .iter()
                    .take_while(|next| next.is_ascii_lowercase())
                    .collect::<String>();
                if !word.is_empty() {
                    words.push(word);
                }
            }
        }
        words
    }

    #[test]
    fn single_line_collapses_strips_and_bounds() {
        assert_eq!(single_line("a\n  b\t\x1b[31mc\x1b[0m", 50), "a b c");
        let long = "x".repeat(1000);
        let bounded = single_line(&long, EVIDENCE_LIMIT);
        assert_eq!(bounded.chars().count(), EVIDENCE_LIMIT);
        assert!(bounded.ends_with("..."));
        assert_eq!(single_line("", 10), "");
    }
}
