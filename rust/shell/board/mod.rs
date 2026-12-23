mod github;
mod issues;
mod projects;
mod pull_requests;

use crate::Error;
use crate::shell::ShellSession;
use crate::shell::banner::run_banner_git;
use crate::shell::permissions::PendingPermission;
use issues::{close_issue_and_mark_board_done, post_issue_delivery_comment};
use projects::list_github_projects;
use std::process::Command as StdCommand;

pub(super) use github::{resolve_board_owner_and_repo, resolve_gh_token_for_owner};

pub use projects::{
    ProjectBoardCard, create_github_project_board, create_project_board_card,
    delete_or_close_github_project_board, format_project_board_view, list_project_board_cards,
    resolve_project_board_linked_repo, set_project_card_status,
};
pub use pull_requests::{inspect_repo_pr_compliance, open_verified_fork_pull_request};

impl ShellSession {
    pub async fn handle_board_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let root = self.resolve_target_repo_root("");
        let trimmed = raw_args.trim();
        let tokens = trimmed.split_whitespace().collect::<Vec<_>>();
        let (owner, mut repo_slug) = resolve_board_owner_and_repo(&root);
        if tokens.is_empty() {
            return list_github_projects(&owner);
        }
        if tokens.len() == 1 {
            if let Ok(proj_num) = tokens[0].trim_start_matches('#').parse::<u64>() {
                return format_project_board_view(&owner, proj_num);
            }
        }
        match tokens[0].to_lowercase().as_str() {
            "list" | "view" | "status" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board list <PROJECT_NUMBER>."))?;
                format_project_board_view(&owner, proj_num)
            }
            "move" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /board move <PROJECT_NUMBER> <ISSUE_NUMBER> <Todo|In Progress|Done>.",
                        )
                    })?;
                let issue_num = tokens
                    .get(2)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /board move <PROJECT_NUMBER> <ISSUE_NUMBER> <Todo|In Progress|Done>.",
                        )
                    })?;
                let status = tokens.get(3..).map(|s| s.join(" ")).unwrap_or_default();
                if status.trim().is_empty() {
                    return Err(Error::type_error(
                        "Use /board move <PROJECT_NUMBER> <ISSUE_NUMBER> <Todo|In Progress|Done>.",
                    ));
                }
                set_project_card_status(&owner, proj_num, issue_num, status.trim())?;
                Ok(format!(
                    "Moved issue #{issue_num} on Project #{proj_num} to '{}'.\n",
                    status.trim()
                ))
            }
            "create" => {
                let after_create = trimmed
                    .split_once(char::is_whitespace)
                    .map(|x| x.1)
                    .unwrap_or("")
                    .trim();
                let (title_part, explicit_repo) = match after_create.split_once("--repo") {
                    Some((t, r)) => (t.trim(), Some(r.trim())),
                    None => (after_create, None),
                };
                if title_part.is_empty() {
                    return Err(Error::type_error(
                        "Use /board create <TITLE> [--repo <OWNER/REPO>].",
                    ));
                }
                let link_slug = explicit_repo.unwrap_or(&repo_slug);
                let (proj_num, proj_url) =
                    create_github_project_board(&owner, title_part, Some(link_slug))?;
                Ok(format!(
                    "Created GitHub Project #{proj_num}: {title_part} ({proj_url}) [linked: {link_slug}].\n"
                ))
            }
            "delete" | "remove" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board delete <PROJECT_NUMBER>."))?;
                self.request_permission(PendingPermission::DeleteProject {
                    owner,
                    number: proj_num,
                })
            }
            "close" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board close <PROJECT_NUMBER>."))?;
                delete_or_close_github_project_board(&owner, proj_num, false)
            }
            "reset" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board reset <PROJECT_NUMBER>."))?;
                self.reset_project_board(&owner, &repo_slug, proj_num)
            }
            "add" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /board add <PROJECT_NUMBER> <TITLE> [--body <BODY>].",
                        )
                    })?;
                let after_num = trimmed
                    .splitn(3, char::is_whitespace)
                    .nth(2)
                    .unwrap_or("")
                    .trim();
                let (title, body) = match after_num.split_once("--body") {
                    Some((t, b)) => (t.trim(), b.trim()),
                    None => (after_num, ""),
                };
                if title.is_empty() {
                    return Err(Error::type_error(
                        "Use /board add <PROJECT_NUMBER> <TITLE> [--body <BODY>].",
                    ));
                }
                if repo_slug == "R4yHarris/github-agent-roster"
                    && !root.join("rust").join("shell.rs").is_file()
                {
                    if let Some(linked) = resolve_project_board_linked_repo(&owner, proj_num) {
                        repo_slug = linked;
                    }
                }
                let card_root = if let Some(rname) = repo_slug.rsplit('/').next() {
                    self.resolve_target_repo_root(rname)
                } else {
                    root.clone()
                };
                let (issue_num, issue_url) = create_project_board_card(
                    &card_root, &owner, &repo_slug, proj_num, title, body, "Todo",
                )?;
                Ok(format!(
                    "Created issue #{issue_num} ({issue_url}) and added to Project #{proj_num} [Todo].\n"
                ))
            }
            "run" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board run <PROJECT_NUMBER>."))?;
                let mode = BoardDeliveryMode::parse_flags(tokens.iter().copied().skip(2))?;
                self.execute_project_board_run_with_mode(&owner, &repo_slug, proj_num, mode)
                    .await
            }
            _ => Err(Error::type_error(
                "Use /board [N|list N|create TITLE|delete N|close N|reset N|add N TITLE --body BODY|move N ISSUE STATUS|run N].",
            )),
        }
    }

    fn reset_project_board(
        &mut self,
        owner: &str,
        repo_slug: &str,
        proj_num: u64,
    ) -> Result<String, Error> {
        let cards = list_project_board_cards(owner, proj_num)?;
        let tok = resolve_gh_token_for_owner(Some(owner));
        let mut reset_count = 0usize;
        for card in &cards {
            let effective_slug = if !card.repo_slug.is_empty() {
                card.repo_slug.as_str()
            } else {
                repo_slug
            };
            let mut reopen_cmd = StdCommand::new("gh");
            if let Some(ref t) = tok {
                reopen_cmd.env("GH_TOKEN", t);
            }
            let _ = reopen_cmd
                .env("GH_PROMPT_DISABLED", "1")
                .args([
                    "issue",
                    "reopen",
                    &card.issue_number.to_string(),
                    "--repo",
                    effective_slug,
                ])
                .output();
            let _ = set_project_card_status(owner, proj_num, card.issue_number, "Todo");
            reset_count += 1;
        }
        Ok(format!(
            "Reset {reset_count} card(s) on GitHub Project #{proj_num} to [Todo] and reopened closed issues.\n"
        ))
    }

    async fn execute_project_board_run_with_mode(
        &mut self,
        owner: &str,
        repo_slug: &str,
        proj_num: u64,
        mode: BoardDeliveryMode,
    ) -> Result<String, Error> {
        let cards = list_project_board_cards(owner, proj_num)?;
        let pending = cards
            .iter()
            .filter(|c| !c.status.eq_ignore_ascii_case("Done"))
            .cloned()
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(format!(
                "All {} card(s) on GitHub Project #{proj_num} are already Done.\n",
                cards.len()
            ));
        }
        let mut summary = format!(
            "Executing GitHub Project #{proj_num} Kanban board ({} pending issue card(s) of {} total):\n",
            pending.len(),
            cards.len()
        );
        for card in pending {
            let effective_slug = if !card.repo_slug.is_empty() {
                card.repo_slug.as_str()
            } else {
                repo_slug
            };
            let repo_name_hint = effective_slug.rsplit('/').next().unwrap_or("");
            let card_root = self.resolve_target_repo_root(repo_name_hint);
            self.cancellation.token().check()?;
            let origin = run_banner_git(&card_root, &["remote", "get-url", "origin"])?;
            if !crate::ask::github_repository(&origin)?.eq_ignore_ascii_case(effective_slug) {
                return Err(Error::type_error(format!(
                    "Open the local checkout of {effective_slug} before running its board cards."
                )));
            }
            set_project_card_status(owner, proj_num, card.issue_number, "In Progress")?;
            summary.push_str(&format!(
                "\n--- Issue #{}: {} [Todo -> In Progress] ---\n",
                card.issue_number, card.title
            ));
            match self
                .execute_issue_delivery_in_repo_with_mode(
                    card.issue_number,
                    Some(&card_root),
                    Some(effective_slug),
                    mode,
                )
                .await
            {
                Ok(delivery) => {
                    let out = delivery.output;
                    summary.push_str(&out);
                    if delivery.status == crate::delivery::Status::Verified {
                        self.cancellation.token().check()?;
                        match mode {
                            BoardDeliveryMode::DirectTrunk => {
                                summary.push_str(&format!(
                                    "Issue #{}: verified locally; no publication or issue closure. Kept in [In Progress] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                            BoardDeliveryMode::StageForReview => {
                                summary.push_str(&format!(
                                    "Issue #{}: verified and staged in worktree for human pre-posting review; kept in [In Progress] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                            BoardDeliveryMode::ForkPullRequest {
                                auto_merge: false, ..
                            } => {
                                let _ = post_issue_delivery_comment(
                                    &card_root,
                                    owner,
                                    effective_slug,
                                    card.issue_number,
                                    &out,
                                );
                                summary.push_str(&format!(
                                    "Issue #{}: verified and Pull Request opened on {effective_slug} for human review before merging; kept in [In Progress] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                            BoardDeliveryMode::ForkPullRequest {
                                auto_merge: true, ..
                            } => {
                                let _ = close_issue_and_mark_board_done(
                                    &card_root,
                                    owner,
                                    effective_slug,
                                    proj_num,
                                    card.issue_number,
                                    &out,
                                );
                                summary.push_str(&format!(
                                    "Issue #{}: verified, committed to main, closed, and moved to [Done] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                        }
                    } else {
                        summary.push_str(&format!(
                            "Issue #{}: remained unverified; kept in [In Progress] on Project #{proj_num}.\n",
                            card.issue_number
                        ));
                        break;
                    }
                }
                Err(err) => {
                    summary.push_str(&format!(
                        "Issue #{} failed: {}\n",
                        card.issue_number, err.message
                    ));
                    break;
                }
            }
        }
        Ok(summary)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardDeliveryMode {
    DirectTrunk,
    StageForReview,
    ForkPullRequest { draft: bool, auto_merge: bool },
}

#[derive(Default)]
struct DeliveryFlags {
    stage: bool,
    draft: bool,
    pr: bool,
    auto_merge: bool,
    invalid: Option<&'static str>,
}

impl DeliveryFlags {
    fn read<'a>(flags: impl Iterator<Item = &'a str>) -> Self {
        let mut options = Self::default();
        for flag in flags {
            match flag {
                "--review-before-post" | "--stage" | "--review-only" => options.stage = true,
                "--draft-pr" | "--draft" => options.draft = true,
                "--pr" | "--open-pr" => options.pr = true,
                "--merge" | "--auto-merge" => options.auto_merge = true,
                "--plan" | "--confirm" => {
                    options.invalid = Some(
                        "Issue runs do not support a preview flag. Use /plan TEXT to preview a local Ask. Nothing started.",
                    )
                }
                _ => options.invalid = Some("Unknown run option. Use /help run."),
            }
        }
        options
    }

    fn mode(&self) -> BoardDeliveryMode {
        if self.stage {
            BoardDeliveryMode::StageForReview
        } else if self.pr || self.draft {
            BoardDeliveryMode::ForkPullRequest {
                draft: self.draft,
                auto_merge: self.auto_merge,
            }
        } else {
            BoardDeliveryMode::DirectTrunk
        }
    }
}

impl BoardDeliveryMode {
    pub(super) fn parse_flags<'a>(flags: impl Iterator<Item = &'a str>) -> Result<Self, Error> {
        let options = DeliveryFlags::read(flags);
        if let Some(error) = options.invalid {
            return Err(Error::type_error(error));
        }
        let pr = options.draft || options.pr;
        if (options.stage && pr) || (options.auto_merge && !pr) {
            return Err(Error::type_error(
                "Choose review staging or a pull request. Merge requires a pull request.",
            ));
        }
        Ok(options.mode())
    }

    pub fn from_args(raw_args: &str) -> Self {
        DeliveryFlags::read(raw_args.split_whitespace()).mode()
    }
}
