use super::context::{
    NLP_ORCHESTRATOR_SYSTEM_PROMPT, extract_referenced_project_number,
    extract_requested_deliverable_files,
};
use crate::json::Value;
use crate::shell::session::same_workspace_path;
use crate::shell::workspace::{
    direct_named_repositories, explicit_repository_hint, explicit_target_repositories,
    inspect_git_repo, mentions_name, mentions_path, wants_html_report,
};
use crate::shell::{
    ConversationTurn, DriveEntry, RepoEntry, ShellSession, deep_inspect_repositories,
    discover_drives, discover_repositories,
};
use std::path::Path;

#[derive(PartialEq, Eq)]
pub(in crate::shell) enum Report {
    None,
    Markdown,
    Html,
}

pub(in crate::shell) struct TurnInput<'a> {
    pub(in crate::shell) user_text: &'a str,
    pub(in crate::shell) repos: Vec<RepoEntry>,
    pub(in crate::shell) matched_repos: Vec<RepoEntry>,
    pub(in crate::shell) evidence: String,
    pub(in crate::shell) prompt: String,
    pub(in crate::shell) deliverables: Vec<String>,
    pub(in crate::shell) report: Report,
    pub(in crate::shell) planning_only: bool,
}

impl TurnInput<'_> {
    pub(super) fn turn_limit(&self) -> usize {
        if self.planning_only {
            16
        } else if self.report != Report::None
            && self.deliverables.is_empty()
            && extract_referenced_project_number(self.user_text).is_none()
        {
            1
        } else {
            48
        }
    }

    pub(in crate::shell) fn messages(&self, history: &[ConversationTurn]) -> Vec<Value> {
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
    fn session_repositories(&self) -> Vec<RepoEntry> {
        let Some(context) = &self.workspace_context else {
            return Vec::new();
        };
        let mut repos = Vec::new();
        if let Some(path) = context
            .worktree
            .as_deref()
            .filter(|path| path.join(".git").exists())
        {
            repos.push(inspect_git_repo(path, path.join(".git").is_file()));
        }
        if context.repository.join(".git").exists()
            && !repos
                .iter()
                .any(|repo| same_workspace_path(Path::new(&repo.path), &context.repository))
        {
            repos.push(inspect_git_repo(&context.repository, false));
        }
        repos
    }

    pub(in crate::shell) fn agent_input<'a>(
        &mut self,
        user_text: &'a str,
        planning_only: bool,
    ) -> TurnInput<'a> {
        if let Some(context) = self.workspace_context.clone() {
            self.agent_progress(&format!(
                "Using session workspace {} ({}); checking explicit repository references...",
                context.target().display(),
                context.branch.as_deref().unwrap_or("-")
            ));
        } else if self.current_root().join(".git").exists() {
            self.agent_progress(&format!(
                "Using current Git repository {}; checking explicit repository references...",
                self.current_root().display()
            ));
        } else {
            self.agent_progress(&format!(
                "Discovering repositories from {} (no saved workspace selected)...",
                self.cwd.display()
            ));
        }
        let current = self.current_root();
        let current_git = current.join(".git").exists();
        let direct = if self.workspace_context.is_some() || current_git {
            direct_named_repositories(
                user_text,
                &self.cwd,
                self.workspace_context
                    .as_ref()
                    .map(|context| context.repository.as_path())
                    .or_else(|| current_git.then_some(current.as_path())),
            )
        } else {
            Vec::new()
        };
        let discover = if self.workspace_context.is_none() && current_git {
            direct.is_empty() && explicit_repository_hint(user_text)
        } else {
            self.workspace_context.is_none()
                || (direct.is_empty()
                    && (explicit_repository_hint(user_text)
                        || self.workspace_context.as_ref().is_some_and(|context| {
                            context
                                .repository
                                .file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| mentions_name(user_text, name))
                        })))
        };
        let drives = if discover {
            discover_drives(&self.cwd, &self.environment)
        } else {
            Vec::new()
        };
        let mut repos = if discover {
            discover_repositories(&self.cwd, &self.environment)
        } else {
            direct
        };
        repos.sort_by_key(|r| std::cmp::Reverse(r.modified_epoch));
        let session_repos = self.session_repositories();
        for repo in session_repos.iter().rev() {
            repos.retain(|found| {
                !same_workspace_path(Path::new(&found.path), Path::new(&repo.path))
            });
            repos.insert(0, repo.clone());
        }
        if current_git
            && self.workspace_context.is_none()
            && !repos
                .iter()
                .any(|repo| same_workspace_path(Path::new(&repo.path), &current))
        {
            repos.insert(
                0,
                inspect_git_repo(&current, current.join(".git").is_file()),
            );
        }
        let mut matched_repos = if let Some(context) = &self.workspace_context {
            let explicit = explicit_target_repositories(user_text, &repos);
            let mentions_active = explicit.iter().any(|repo| {
                same_workspace_path(Path::new(&repo.path), &context.repository)
                    || context
                        .worktree
                        .as_deref()
                        .is_some_and(|path| same_workspace_path(Path::new(&repo.path), path))
            }) || mentions_path(user_text, &context.repository)
                || context
                    .worktree
                    .as_deref()
                    .is_some_and(|path| mentions_path(user_text, path))
                || context
                    .requested_worktree
                    .as_deref()
                    .is_some_and(|path| mentions_path(user_text, path));
            if explicit.is_empty() || mentions_active {
                let mut matched = session_repos.iter().take(1).cloned().collect::<Vec<_>>();
                for repo in explicit {
                    if !matched.iter().any(|found| {
                        same_workspace_path(Path::new(&found.path), Path::new(&repo.path))
                    }) {
                        matched.push(repo);
                    }
                }
                matched
            } else {
                explicit
            }
        } else if current_git {
            let explicit = explicit_target_repositories(user_text, &repos);
            if explicit.is_empty() {
                repos
                    .iter()
                    .find(|repo| same_workspace_path(Path::new(&repo.path), &current))
                    .cloned()
                    .into_iter()
                    .collect()
            } else {
                explicit
            }
        } else {
            self.targets_with_attachments(user_text, &mut repos)
        };
        if matched_repos.is_empty() && self.workspace_context.is_none() {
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
        if self.workspace_context.is_some() && matched_repos.is_empty() {
            matched_repos = self.targets_with_attachments(user_text, &mut repos);
        }
        let deep_initial_evidence = if !matched_repos.is_empty() {
            let names = matched_repos
                .iter()
                .take(4)
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            self.agent_progress(&format!(
                "Reading repository structure, documentation and governance evidence ({names})..."
            ));
            deep_inspect_repositories(
                &matched_repos,
                &self.environment,
                self.api_key_env().as_deref(),
            )
        } else {
            String::new()
        };
        let mut prompt = self.agent_prompt(user_text, &drives, &repos, &deep_initial_evidence);
        if planning_only {
            prompt.push_str("\n\nPlanning-only Ask: inspect repository evidence and return a bounded plan with a first executable slice, allowed files, acceptance checks, dependencies and blockers. Do not write project files, run implementation tests, start native delivery or publish. State explicitly when no implementation started.");
        }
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
            planning_only,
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

        let mut workspace_memory = String::new();
        if let Some(context) = &self.workspace_context {
            workspace_memory
                .push_str("\nActive Session Workspace (authoritative for follow-up Asks):\n");
            workspace_memory.push_str(&format!(
                "- Repository: {}\n- Selected worktree: {}\n- Branch: {}\n",
                context.repository.display(),
                context.target().display(),
                context.branch.as_deref().unwrap_or("-")
            ));
            if let Some(requested) = &context.requested_worktree
                && !same_workspace_path(requested, context.target())
            {
                workspace_memory.push_str(&format!(
                    "- Preserved requested path alias: {} (redirect to the selected worktree; never overwrite it)\n",
                    requested.display()
                ));
            }
            if !context.ready() {
                workspace_memory.push_str(
                    "- Selected worktree marker is missing; using the repository root until inspected.\n",
                );
            }
            if let Some(turn) = self.conversation_turns.last() {
                let preview: String = turn.assistant.chars().take(600).collect();
                workspace_memory.push_str(&format!(
                    "- Previous Ask: {}\n- Previous result: {}\n",
                    turn.user, preview
                ));
            }
        }

        format!(
            "Current working directory: `{}`\n{}\nDiscovered Drives / Mounts:\n{}\n\nDiscovered Git Repositories & Worktrees (sorted newest modified first):\n{}\n\n{}{}\nUser Request:\n{}",
            self.cwd.display(),
            workspace_memory,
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
