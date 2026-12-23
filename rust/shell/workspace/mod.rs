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

    pub(super) fn resolve_target_repo_root(&self, text: &str) -> PathBuf {
        if let Some(root) = self.attached_repository() {
            return root;
        }
        let hint = text.trim();
        if !hint.is_empty() && !hint.starts_with('-') {
            let repos = discover_repositories(&self.cwd, &self.environment);
            let matched = match_target_repositories(hint, &repos, &self.cwd);
            if let Some(root) = matched
                .iter()
                .map(|repo| PathBuf::from(&repo.path))
                .find(|path| path.join(".git").exists())
            {
                return root;
            }
        }
        if let Some(ask) = &self.last_ask_file {
            if let Some(root) = ask.ancestors().find(|path| path.join(".git").exists()) {
                return root.to_path_buf();
            }
        }
        self.current_root()
    }
}
