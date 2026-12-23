use super::discovery::{RepoEntry, inspect_git_repo};
use crate::config;
use crate::json::Value;
use crate::shell::ShellSession;
use std::fs;
use std::path::{Path, PathBuf};

impl ShellSession {
    pub(in crate::shell) fn targets_with_attachments(
        &self,
        text: &str,
        repos: &mut Vec<RepoEntry>,
    ) -> Vec<RepoEntry> {
        let mut matched = match_target_repositories(text, repos, &self.cwd);
        for attachment in &self.attachments {
            let directory = if attachment.path.is_dir() {
                attachment.path.as_path()
            } else if let Some(parent) = attachment.path.parent() {
                parent
            } else {
                continue;
            };
            let name = directory.display().to_string().to_lowercase();
            let found = repos
                .iter()
                .find(|r| name.starts_with(&r.path.to_lowercase()));
            let repo = if let Some(found) = found {
                found.clone()
            } else if directory.is_dir() {
                let inspected = inspect_git_repo(directory, false);
                if !repos
                    .iter()
                    .any(|r| r.path.eq_ignore_ascii_case(&inspected.path))
                {
                    repos.insert(0, inspected.clone());
                }
                inspected
            } else {
                continue;
            };
            if !matched
                .iter()
                .any(|r| r.path.eq_ignore_ascii_case(&repo.path))
            {
                matched.insert(0, repo);
            }
        }
        matched
    }
}

fn within_two_edits(token: &str, name: &str) -> bool {
    fn fits(a: &str, b: &str, remaining: usize) -> bool {
        if remaining == 0 {
            return a == b;
        }
        let mut left = a.chars();
        let mut right = b.chars();
        loop {
            let (a, b) = (left.as_str(), right.as_str());
            let (Some(x), Some(y)) = (left.next(), right.next()) else {
                return a.chars().nth(remaining).is_none() && b.chars().nth(remaining).is_none();
            };
            if x == y {
                continue;
            }
            let next = remaining - 1;
            return fits(left.as_str(), right.as_str(), next)
                || fits(left.as_str(), b, next)
                || fits(a, right.as_str(), next)
                || (left.next() == Some(y)
                    && right.next() == Some(x)
                    && fits(left.as_str(), right.as_str(), next));
        }
    }

    token.chars().count().abs_diff(name.chars().count()) <= 2 && fits(token, name, 2)
}

pub fn match_target_repositories(text: &str, repos: &[RepoEntry], cwd: &Path) -> Vec<RepoEntry> {
    let stop_words = [
        "what",
        "which",
        "where",
        "when",
        "can",
        "could",
        "please",
        "into",
        "from",
        "with",
        "that",
        "this",
        "these",
        "those",
        "have",
        "make",
        "write",
        "create",
        "generate",
        "place",
        "save",
        "nice",
        "markdown",
        "file",
        "report",
        "list",
        "state",
        "them",
        "directory",
        "folder",
        "repos",
        "repository",
        "repositories",
        "worktree",
        "worktrees",
        "windows",
        "linux",
        "drive",
        "drives",
        "high",
        "quality",
        "security",
        "sdlc",
        "standards",
        "compliant",
        "compliance",
        "analysis",
        "analyze",
        "areas",
        "improvement",
        "identified",
        "gaps",
        "across",
        "level",
        "current",
        "most",
        "recently",
        "modified",
        "descending",
        "order",
        "working",
        "trees",
        "rust",
        "cargo",
        "shell",
        "fleet",
        "design",
        "specification",
        "summary",
        "compact",
        "compaction",
        "repetition",
        "router",
        "routing",
        "slice",
        "issue",
        "inspect",
        "tool",
        "tools",
        "concise",
        "technical",
        "model",
        "models",
    ];
    let tokens = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .map(|w| w.trim_matches(['-', '_']).to_lowercase())
        .filter(|w| w.len() >= 4 && !stop_words.contains(&w.as_str()))
        .collect::<Vec<_>>();

    let mut matched = Vec::new();
    for r in repos {
        let repo_lower = r.name.to_lowercase();
        let raw_stem = repo_lower.split('-').next().unwrap_or(&repo_lower);
        let generic_stem = matches!(
            raw_stem,
            "rust"
                | "github"
                | "node"
                | "python"
                | "agent"
                | "project"
                | "test"
                | "worktree"
                | "installation"
                | "source"
                | "repos"
        );
        let repo_stem = if generic_stem {
            repo_lower.as_str()
        } else {
            raw_stem
        };
        let is_hit = tokens.iter().any(|tok| {
            tok == &repo_lower
                || tok == repo_stem
                || (tok.len() >= 5 && repo_lower.starts_with(tok))
                || (tok.len() >= 6
                    && repo_lower.len() >= 6
                    && ((repo_stem != repo_lower
                        && repo_stem.len() >= 6
                        && within_two_edits(tok, repo_stem))
                        || within_two_edits(tok, &repo_lower)))
        });
        if is_hit {
            matched.push(r.clone());
        }
    }

    if matched.len() > 1
        && regex_lite::Regex::new(r"(?i)\b(?:specific\s+to\b.*\bonly|repo\s+only\b|\bonly\b)")
            .is_ok_and(|re| re.is_match(text))
    {
        let exact = matched
            .iter()
            .filter(|r| {
                r.kind != "Worktree" && tokens.iter().any(|tok| r.name.eq_ignore_ascii_case(tok))
            })
            .cloned()
            .collect::<Vec<_>>();
        if !exact.is_empty() {
            matched = exact;
        }
    }

    if cwd.join(".git").exists() {
        let cwd_str = cwd.display().to_string();
        if let Some(current_repo) = repos
            .iter()
            .find(|r| r.path.eq_ignore_ascii_case(&cwd_str))
            .cloned()
        {
            if matched
                .iter()
                .any(|r| r.path.eq_ignore_ascii_case(&cwd_str))
            {
                let text_lower = text.to_lowercase();
                matched.retain(|r| {
                    r.path.eq_ignore_ascii_case(&cwd_str)
                        || text_lower.contains(&r.name.to_lowercase())
                });
            } else if matched.is_empty() {
                matched.push(current_repo);
            }
        }
    }
    matched
}

pub fn resolve_agent_path(raw_path: &str, cwd: &Path, repos: &[RepoEntry], env: &Value) -> PathBuf {
    let trimmed = raw_path.trim().trim_matches(['"', '\'', '`']);
    if trimmed.is_empty() || trimmed == "." {
        return cwd.to_path_buf();
    }
    let home = config::environment_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
        });
    if trimmed == "~" {
        if let Some(h) = home {
            return h;
        }
    }
    if let Some(sub) = trimmed.strip_prefix("~/") {
        if let Some(ref h) = home {
            let candidate = h.join(sub);
            if candidate.exists() || candidate.parent().is_some_and(Path::exists) {
                return candidate;
            }
        }
        if cfg!(windows) {
            let wsl_home = Path::new(r"\\wsl.localhost\Ubuntu\home");
            if let Ok(rd) = fs::read_dir(wsl_home) {
                for entry in rd.flatten() {
                    let cand = entry.path().join(sub.replace('/', "\\"));
                    if cand.exists() || cand.parent().is_some_and(Path::exists) {
                        return cand;
                    }
                }
            }
        }
    }
    let direct = Path::new(trimmed);
    if direct.is_absolute() && (direct.exists() || direct.parent().is_some_and(Path::exists)) {
        return direct.to_path_buf();
    }
    if let Some(ci) = crate::attachments::resolve_case_insensitive_path(direct) {
        return ci;
    }
    if let Some(translated) = crate::attachments::translate_cross_os_path(trimmed) {
        let tp = PathBuf::from(&translated);
        if tp.exists() || tp.parent().is_some_and(Path::exists) {
            return tp;
        }
        if let Some(ci) = crate::attachments::resolve_case_insensitive_path(&tp) {
            return ci;
        }
    }
    let norm = trimmed.replace('\\', "/");
    let (first_seg, rest_opt) = match norm.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (norm.as_str(), None),
    };
    if cwd
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(first_seg))
    {
        return match rest_opt {
            Some(rest) if !rest.is_empty() => cwd.join(rest),
            _ => cwd.to_path_buf(),
        };
    }
    if let Some(repo) = repos
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(first_seg))
        .or_else(|| {
            if first_seg.len() < 5 {
                return None;
            }
            let token = first_seg.to_lowercase();
            repos
                .iter()
                .find(|r| within_two_edits(&token, &r.name.to_lowercase()))
        })
    {
        let repo_root = PathBuf::from(&repo.path);
        return match rest_opt {
            Some(rest) if !rest.is_empty() => repo_root.join(rest),
            _ => repo_root,
        };
    }
    let cwd_candidate = cwd.join(trimmed);
    if cwd_candidate.exists() {
        return cwd_candidate;
    }
    if !cwd.join(".git").exists() && (trimmed.contains('/') || trimmed.contains('\\')) {
        for repo in repos.iter().filter(|r| r.name != "installation") {
            let repo_candidate = Path::new(&repo.path).join(trimmed);
            if repo_candidate.exists() {
                return repo_candidate;
            }
        }
    }
    cwd_candidate
}
