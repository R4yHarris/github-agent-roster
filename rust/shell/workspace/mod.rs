mod discovery;
mod git;
mod inspect;
mod inventory;
mod report;
mod scope;
mod targets;
mod write;

use crate::shell::ShellSession;
use std::path::PathBuf;

pub(super) use discovery::{inspect_git_repo, matches_inventory};
pub(super) use git::read_workspace_git;
pub(super) use inspect::repository_overview;
pub(super) use report::{in_requested_directory, wants_html_report};
pub(super) use scope::{auto_discover_question_files, discover_and_rank_issue_code_files};

pub use discovery::{
    DriveEntry, RepoEntry, discover_drives, discover_repositories, is_workspace_inventory_ask,
    resolve_inventory_target_path,
};
pub use git::{bootstrap_greenfield_repo, ensure_repo_git_exclude};
pub use inspect::deep_inspect_repositories;
pub use inventory::{render_targeted_workspace_answer, render_workspace_inventory_markdown};
pub use report::render_markdown_as_html_report;
pub use scope::normalize_and_validate_allowed_files;
pub(in crate::shell) use targets::{
    direct_named_repositories, explicit_repository_hint, explicit_target_repositories,
    mentions_name, mentions_path,
};
pub use targets::{match_target_repositories, resolve_agent_path};

impl ShellSession {
    pub(super) fn attached_repository(&self) -> Option<PathBuf> {
        self.attachments.iter().rev().find_map(|attachment| {
            attachment
                .path
                .ancestors()
                .find(|path| path.join(".git").exists())
                .map(PathBuf::from)
        })
    }

    pub(super) fn ask_target_root(&self, text: &str) -> PathBuf {
        if self.workspace_context.is_some() {
            self.resolve_target_repo_root(text)
        } else {
            self.attached_repository()
                .unwrap_or_else(|| self.current_root())
        }
    }

    pub(super) fn resolve_target_repo_root(&self, text: &str) -> PathBuf {
        if let Some(root) =
            crate::attachments::match_referenced_attachments(text, &self.attachments)
                .into_iter()
                .rev()
                .find_map(|attachment| {
                    attachment
                        .path
                        .ancestors()
                        .find(|path| path.join(".git").exists())
                        .map(PathBuf::from)
                })
        {
            return root;
        }
        let hint = text.trim();
        let active = self.workspace_context.as_ref();
        let direct = if active.is_some() {
            direct_named_repositories(
                hint,
                &self.cwd,
                active.map(|context| context.repository.as_path()),
            )
        } else {
            Vec::new()
        };
        let mentions_active = active.is_some_and(|context| {
            context
                .repository
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| mentions_name(hint, name))
                || mentions_path(hint, &context.repository)
                || context
                    .worktree
                    .as_deref()
                    .is_some_and(|path| mentions_path(hint, path))
                || context
                    .requested_worktree
                    .as_deref()
                    .is_some_and(|path| mentions_path(hint, path))
        });
        if let Some(context) = active
            && (hint.is_empty()
                || (direct.is_empty() && !explicit_repository_hint(hint) && !mentions_active))
        {
            return context.target().to_path_buf();
        }
        let repos = if hint.is_empty() {
            Vec::new()
        } else if active.is_some() && !direct.is_empty() {
            direct
        } else {
            discover_repositories(&self.cwd, &self.environment)
        };
        let explicit = explicit_target_repositories(hint, &repos);
        if let Some(context) = &self.workspace_context {
            if hint.is_empty() || explicit.is_empty() || mentions_active {
                return context.target().to_path_buf();
            }
        }
        if let Some(repo) = explicit.first() {
            return PathBuf::from(&repo.path);
        }
        if !hint.is_empty() && !hint.starts_with('-') {
            let matched = match_target_repositories(hint, &repos, &self.cwd);
            if let Some(root) = matched
                .iter()
                .map(|repo| PathBuf::from(&repo.path))
                .find(|path| path.join(".git").exists())
            {
                return root;
            }
        }
        if let Some(root) = self.attached_repository() {
            return root;
        }
        if let Some(ask) = &self.last_ask_file {
            if let Some(root) = ask.ancestors().find(|path| path.join(".git").exists()) {
                return root.to_path_buf();
            }
        }
        self.current_root()
    }
}
