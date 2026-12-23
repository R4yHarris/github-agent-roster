use super::context::{
    NLP_ORCHESTRATOR_SYSTEM_PROMPT, extract_referenced_project_number,
    extract_requested_deliverable_files,
};
use crate::json::Value;
use crate::shell::workspace::wants_html_report;
use crate::shell::{
    ConversationTurn, DriveEntry, RepoEntry, ShellSession, deep_inspect_repositories,
    discover_drives, discover_repositories,
};

#[derive(PartialEq, Eq)]
pub(super) enum Report {
    None,
    Markdown,
    Html,
}

pub(super) struct TurnInput<'a> {
    pub(super) user_text: &'a str,
    pub(super) repos: Vec<RepoEntry>,
    pub(super) matched_repos: Vec<RepoEntry>,
    pub(super) evidence: String,
    pub(super) prompt: String,
    pub(super) deliverables: Vec<String>,
    pub(super) report: Report,
}

impl TurnInput<'_> {
    pub(super) fn turn_limit(&self) -> usize {
        if self.report != Report::None
            && self.deliverables.is_empty()
            && extract_referenced_project_number(self.user_text).is_none()
        {
            1
        } else {
            48
        }
    }

    pub(super) fn messages(&self, history: &[ConversationTurn]) -> Vec<Value> {
        let mut messages = vec![Value::object(vec![
            ("role", Value::string("system")),
            ("content", Value::string(NLP_ORCHESTRATOR_SYSTEM_PROMPT)),
        ])];

        let history_start = history.len().saturating_sub(6);
        for turn in &history[history_start..] {
            messages.push(Value::object(vec![
                ("role", Value::string("user")),
                ("content", Value::string(&turn.user)),
            ]));
            messages.push(Value::object(vec![
                ("role", Value::string("assistant")),
                ("content", Value::string(&turn.assistant)),
            ]));
        }
        messages.push(Value::object(vec![
            ("role", Value::string("user")),
            ("content", Value::string(&self.prompt)),
        ]));
        messages
    }
}

impl ShellSession {
    pub(super) fn agent_input<'a>(&self, user_text: &'a str) -> TurnInput<'a> {
        self.agent_progress(&format!(
            "Inspecting workspace & discovering repositories ({})...",
            self.cwd.display()
        ));
        let drives = discover_drives(&self.cwd, &self.environment);
        let mut repos = discover_repositories(&self.cwd, &self.environment);
        repos.sort_by_key(|r| std::cmp::Reverse(r.modified_epoch));
        let mut matched_repos = self.targets_with_attachments(user_text, &mut repos);
        if matched_repos.is_empty() {
            if let Some(prev_repo_name) = self
                .conversation_turns
                .iter()
                .rev()
                .find_map(|t| t.target_repo.as_deref())
            {
                if let Some(found) = repos
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(prev_repo_name))
                {
                    matched_repos.push(found.clone());
                }
            }
        }
        let deep_initial_evidence = if !matched_repos.is_empty() {
            let names = matched_repos
                .iter()
                .take(4)
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.agent_progress(&format!(
                "Auditing repository structure, docs & governance ({names})..."
            ));
            deep_inspect_repositories(
                &matched_repos,
                &self.environment,
                self.api_key_env().as_deref(),
            )
        } else {
            String::new()
        };
        let prompt = self.agent_prompt(user_text, &drives, &repos, &deep_initial_evidence);
        let requested_deliverables = extract_requested_deliverable_files(user_text);
        let report = if wants_html_report(user_text) {
            Report::Html
        } else if regex_lite::Regex::new(
            r"(?i)\b(?:generat(?:e|ing)\s+a\s+.*report|place\s+it\s+into\s+a\s+.*report|make\s+me\s+a\s+.*(?:markdown|file|report)|save\s+.*report|create\s+a\s+.*report)\b",
        ).is_ok_and(|re| re.is_match(user_text)) {
            Report::Markdown
        } else {
            Report::None
        };
        TurnInput {
            user_text,
            repos,
            matched_repos,
            evidence: deep_initial_evidence,
            prompt,
            deliverables: requested_deliverables,
            report,
        }
    }

    fn agent_prompt(
        &self,
        user_text: &str,
        drives: &[DriveEntry],
        repos: &[RepoEntry],
        deep_initial_evidence: &str,
    ) -> String {
        let drive_summary = drives
            .iter()
            .map(|d| {
                format!(
                    "- {} ({}) | total={} | free={} | used={} | dev_roots=[{}]",
                    d.mount,
                    d.kind,
                    d.total_gib,
                    d.free_gib,
                    d.used_pct,
                    d.dev_roots.join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let repo_summary = repos
            .iter()
            .take(28)
            .enumerate()
            .map(|(idx, r)| {
                let wts = if r.linked_worktrees.is_empty() {
                    "none".to_owned()
                } else {
                    r.linked_worktrees.join(", ")
                };
                format!(
                    "{}. {} | kind={} | path={} | branch={} | state={} | modified_utc={} | last_commit={} | linked_worktrees=[{}] | remote={}",
                    idx + 1,
                    r.name,
                    r.kind,
                    r.path,
                    r.branch,
                    r.state,
                    r.modified_utc,
                    r.last_commit,
                    wts,
                    r.remote
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let referenced_atts =
            crate::attachments::match_referenced_attachments(user_text, &self.attachments);
        let mut attachment_evidence = String::new();
        if !referenced_atts.is_empty() {
            attachment_evidence.push_str("\nSession Attachments Referenced:\n");
            for att in &referenced_atts {
                attachment_evidence.push_str(&format!(
                    "- Attachment #{} ({}): `{}` ({} bytes, {})\n",
                    att.id,
                    att.kind.as_str(),
                    att.path.display(),
                    att.size_bytes,
                    att.mime_type
                ));
                if let Some(ref excerpt) = att.text_excerpt {
                    let snip: String = excerpt.chars().take(6000).collect();
                    attachment_evidence.push_str(&format!("```text\n{}\n```\n", snip.trim()));
                }
            }
        } else if !self.attachments.is_empty() {
            attachment_evidence
                .push_str("\nActive Session Attachments (available via #N or filename):\n");
            attachment_evidence.push_str(&crate::attachments::format_attachment_list(
                &self.attachments,
            ));
        }

        format!(
            "Current working directory: `{}`\n\nDiscovered Drives / Mounts:\n{}\n\nDiscovered Git Repositories & Worktrees (sorted newest modified first):\n{}\n\n{}{}\nUser Request:\n{}",
            self.cwd.display(),
            drive_summary,
            repo_summary,
            if deep_initial_evidence.is_empty() {
                String::new()
            } else {
                format!(
                    "Pre-Collected Target Repository Deep Inspection Evidence:\n{deep_initial_evidence}\n"
                )
            },
            attachment_evidence,
            user_text
        )
    }
}
