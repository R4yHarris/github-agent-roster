use super::github::{resolve_gh_token_for_owner, run_gh_json};
use crate::shell::clean_display;
use crate::{Error, domain};
use std::path::Path;
use std::process::Command as StdCommand;

#[derive(Debug, Clone)]
pub struct ProjectBoardCard {
    pub item_id: String,
    pub issue_number: u64,
    pub title: String,
    pub status: String,
    pub url: String,
    pub repo_slug: String,
}

pub(super) fn list_github_projects(owner: &str) -> Result<String, Error> {
    let val = run_gh_json(
        &["project", "list", "--owner", owner, "--format", "json"],
        None,
    )?;
    let items = val.get("projects").and_then(domain::items).unwrap_or(&[]);
    if items.is_empty() {
        return Ok(format!("No GitHub Projects found for {owner}.\n"));
    }
    let mut out = format!("GitHub Projects ({owner}):\n");
    for p in items {
        let num = domain::safe_integer(p.get("number")).unwrap_or(0);
        let title = clean_display(p.get("title"), "-");
        let url = clean_display(p.get("url"), "-");
        let total = p
            .get("items")
            .and_then(|i| domain::safe_integer(i.get("totalCount")))
            .unwrap_or(0);
        out.push_str(&format!("  #{num} | {title} ({total} items) | {url}\n"));
    }
    Ok(out)
}

pub fn list_project_board_cards(
    owner: &str,
    project_number: u64,
) -> Result<Vec<ProjectBoardCard>, Error> {
    let num_s = project_number.to_string();
    let val = run_gh_json(
        &[
            "project",
            "item-list",
            &num_s,
            "--owner",
            owner,
            "--limit",
            "500",
            "--format",
            "json",
        ],
        None,
    )?;
    let items = val.get("items").and_then(domain::items).unwrap_or(&[]);
    let mut cards = Vec::new();
    for item in items {
        let item_id = clean_display(item.get("id"), "");
        let status = clean_display(item.get("status"), "Todo");
        let content = item.get("content");
        let issue_number = content
            .and_then(|c| domain::safe_integer(c.get("number")))
            .unwrap_or(0);
        if issue_number == 0 {
            continue;
        }
        let title = clean_display(content.and_then(|c| c.get("title")), "-");
        let url = clean_display(content.and_then(|c| c.get("url")), "-");
        let repo_slug = clean_display(content.and_then(|c| c.get("repository")), "");
        cards.push(ProjectBoardCard {
            item_id,
            issue_number,
            title,
            status,
            url,
            repo_slug,
        });
    }
    cards.sort_by_key(|c| c.issue_number);
    Ok(cards)
}

pub fn format_project_board_view(owner: &str, project_number: u64) -> Result<String, Error> {
    let num_s = project_number.to_string();
    let proj = run_gh_json(
        &[
            "project", "view", &num_s, "--owner", owner, "--format", "json",
        ],
        None,
    )?;
    let title = clean_display(proj.get("title"), "-");
    let url = clean_display(proj.get("url"), "-");
    let cards = list_project_board_cards(owner, project_number)?;
    let mut out = format!(
        "GitHub Project #{project_number}: {title}\nURL: {url}\nTotal issue cards: {}\n",
        cards.len()
    );
    let mut columns = vec![
        "Todo".to_owned(),
        "Ready".to_owned(),
        "Backlog".to_owned(),
        "In Progress".to_owned(),
        "In Review".to_owned(),
        "Done".to_owned(),
    ];
    for c in &cards {
        if !columns
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&c.status))
        {
            columns.push(c.status.clone());
        }
    }
    for col in &columns {
        let matching = cards
            .iter()
            .filter(|c| c.status.eq_ignore_ascii_case(col))
            .collect::<Vec<_>>();
        if matching.is_empty() && !matches!(col.as_str(), "Todo" | "In Progress" | "Done") {
            continue;
        }
        out.push_str(&format!("\n[{}] ({}):\n", col, matching.len()));
        if matching.is_empty() {
            out.push_str("  (empty)\n");
        } else {
            for c in matching {
                out.push_str(&format!(
                    "  - #{}: {} ({})\n",
                    c.issue_number, c.title, c.url
                ));
            }
        }
    }
    Ok(out)
}

pub fn set_project_card_status(
    owner: &str,
    project_number: u64,
    issue_number: u64,
    target_status: &str,
) -> Result<(), Error> {
    let num_s = project_number.to_string();
    let proj = run_gh_json(
        &[
            "project", "view", &num_s, "--owner", owner, "--format", "json",
        ],
        None,
    )?;
    let proj_id = clean_display(proj.get("id"), "");
    let fields_val = run_gh_json(
        &[
            "project",
            "field-list",
            &num_s,
            "--owner",
            owner,
            "--format",
            "json",
        ],
        None,
    )?;
    let fields = fields_val
        .get("fields")
        .and_then(domain::items)
        .unwrap_or(&[]);
    let status_field = fields
        .iter()
        .find(|f| clean_display(f.get("name"), "").eq_ignore_ascii_case("Status"))
        .ok_or_else(|| Error::new("Error", "Status field not found on GitHub Project"))?;
    let field_id = clean_display(status_field.get("id"), "");
    let options = status_field
        .get("options")
        .and_then(domain::items)
        .unwrap_or(&[]);
    let norm_target = target_status.replace('_', " ").to_lowercase();
    let opt = options
        .iter()
        .find(|o| clean_display(o.get("name"), "").to_lowercase() == norm_target)
        .or_else(|| {
            options.iter().find(|o| {
                let name = clean_display(o.get("name"), "").to_lowercase();
                (norm_target.contains("progress") && name.contains("progress"))
                    || (norm_target.contains("review") && name.contains("review"))
                    || (norm_target.contains("done") && name.contains("done"))
                    || ((norm_target.contains("todo") || norm_target.contains("ready"))
                        && (name == "todo" || name == "ready"))
                    || ((norm_target.contains("todo") || norm_target.contains("backlog"))
                        && name == "backlog")
            })
        })
        .ok_or_else(|| {
            Error::new(
                "Error",
                format!("Status option '{target_status}' not found on Project #{project_number}"),
            )
        })?;
    let opt_id = clean_display(opt.get("id"), "");
    let cards = list_project_board_cards(owner, project_number)?;
    let card = cards
        .iter()
        .find(|c| c.issue_number == issue_number)
        .ok_or_else(|| {
            Error::new(
                "Error",
                format!("Issue #{issue_number} not found on Project #{project_number}"),
            )
        })?;
    let mut cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        cmd.env("GH_TOKEN", tok);
    }
    let out = cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "project",
            "item-edit",
            "--id",
            &card.item_id,
            "--project-id",
            &proj_id,
            "--field-id",
            &field_id,
            "--single-select-option-id",
            &opt_id,
        ])
        .output()
        .map_err(|e| Error::new("Error", format!("gh project item-edit failed: {e}")))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "gh project item-edit failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(())
}

pub fn create_github_project_board(
    owner: &str,
    title: &str,
    repo_slug: Option<&str>,
) -> Result<(u64, String), Error> {
    let val = run_gh_json(
        &[
            "project", "create", "--owner", owner, "--title", title, "--format", "json",
        ],
        None,
    )?;
    let num = domain::safe_integer(val.get("number"))
        .ok_or_else(|| Error::new("Error", "Could not read created GitHub Project number"))?;
    let url = clean_display(val.get("url"), "-");
    if let Some(slug) = repo_slug.filter(|s| !s.is_empty()) {
        let num_s = num.to_string();
        let mut link_cmd = StdCommand::new("gh");
        if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
            link_cmd.env("GH_TOKEN", tok);
        }
        let _ = link_cmd
            .env("GH_PROMPT_DISABLED", "1")
            .args(["project", "link", &num_s, "--owner", owner, "--repo", slug])
            .output();
    }
    Ok((num, url))
}

pub fn delete_or_close_github_project_board(
    owner: &str,
    project_number: u64,
    delete: bool,
) -> Result<String, Error> {
    let num_s = project_number.to_string();
    let mut cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        cmd.env("GH_TOKEN", tok);
    }
    let sub = if delete { "delete" } else { "close" };
    let out = cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args(["project", sub, &num_s, "--owner", owner])
        .output()
        .map_err(|e| Error::new("Error", format!("gh project {sub} failed: {e}")))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "gh project {sub} #{project_number} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(if delete {
        format!("Deleted GitHub Project #{project_number}.\n")
    } else {
        format!("Closed GitHub Project #{project_number}.\n")
    })
}

pub fn resolve_project_board_linked_repo(owner: &str, project_number: u64) -> Option<String> {
    if let Ok(existing_cards) = list_project_board_cards(owner, project_number) {
        if let Some(c) = existing_cards.iter().find(|c| !c.repo_slug.is_empty()) {
            return Some(c.repo_slug.clone());
        }
    }
    let query = format!(
        "query {{ user(login: \"{owner}\") {{ projectV2(number: {project_number}) {{ title repositories(first: 5) {{ nodes {{ nameWithOwner }} }} }} }} }}"
    );
    if let Ok(val) = run_gh_json(&["api", "graphql", "-f", &format!("query={query}")], None) {
        if let Some(proj) = val
            .get("data")
            .and_then(|d| d.get("user"))
            .and_then(|u| u.get("projectV2"))
        {
            if let Some(nodes) = proj
                .get("repositories")
                .and_then(|r| r.get("nodes"))
                .and_then(domain::items)
            {
                for node in nodes {
                    let slug = clean_display(node.get("nameWithOwner"), "");
                    if !slug.is_empty() {
                        return Some(slug);
                    }
                }
            }
            let title = clean_display(proj.get("title"), "").to_lowercase();
            if title.contains("flare") || title.contains("spark-local-inference") {
                return Some("R4yHarris/spark-local-inference".to_owned());
            }
        }
    }
    None
}

pub fn create_project_board_card(
    repo_root: &Path,
    owner: &str,
    repo_slug: &str,
    project_number: u64,
    title: &str,
    body: &str,
    initial_status: &str,
) -> Result<(u64, String), Error> {
    let mut enable_issues_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        enable_issues_cmd.env("GH_TOKEN", tok);
    }
    let _ = enable_issues_cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "api",
            "-X",
            "PATCH",
            &format!("repos/{repo_slug}"),
            "-f",
            "has_issues=true",
        ])
        .output();
    let mut cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        cmd.env("GH_TOKEN", tok);
    }
    let out = cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "issue", "create", "--repo", repo_slug, "--title", title, "--body", body,
        ])
        .output()
        .map_err(|e| Error::new("Error", format!("gh issue create failed: {e}")))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "gh issue create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let issue_url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let issue_num = issue_url
        .rsplit('/')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| {
            Error::new(
                "Error",
                format!("Could not parse issue number from URL: {issue_url}"),
            )
        })?;
    let num_s = project_number.to_string();
    let mut add_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        add_cmd.env("GH_TOKEN", tok);
    }
    let _ = add_cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "project", "item-add", &num_s, "--owner", owner, "--url", &issue_url,
        ])
        .output();
    let _ = set_project_card_status(owner, project_number, issue_num, initial_status);
    Ok((issue_num, issue_url))
}
