use super::discovery::{RepoEntry, inspect_git_repo};
use crate::config;
use crate::json::Value;
use crate::shell::ShellSession;
use crate::shell::session::same_workspace_path;
use std::fs;
use std::path::{Path, PathBuf};

impl ShellSession {
    pub(in crate::shell) fn resolve_session_report_path(&self, text: &str) -> PathBuf {
        let target =
            crate::shell::resolve_inventory_target_path(text, &self.cwd, &self.environment);
        if let Some(context) = &self.workspace_context
            && target
                .parent()
                .is_some_and(|parent| same_workspace_path(parent, &self.cwd))
            && let Some(name) = target.file_name()
        {
            return context.target().join(name);
        }
        target
    }

    pub(in crate::shell) fn resolve_agent_target(
        &self,
        raw_path: &str,
        repos: &[RepoEntry],
    ) -> PathBuf {
        let trimmed = raw_path.trim().trim_matches(['"', '\'', '`']);
        let Some(context) = &self.workspace_context else {
            return resolve_agent_path(trimmed, &self.cwd, repos, &self.environment);
        };
        let target = context.target();
        if trimmed.is_empty() || trimmed == "." {
            return target.to_path_buf();
        }
        let direct = Path::new(trimmed);
        if direct.is_absolute() {
            if let Some(selected) = context.requested_alias(direct) {
                return selected;
            }
            return resolve_agent_path(trimmed, &self.cwd, repos, &self.environment);
        }
        let normalized = trimmed.replace('\\', "/");
        let (first, rest) = normalized
            .split_once('/')
            .map_or((normalized.as_str(), None), |(first, rest)| {
                (first, Some(rest))
            });
        if context
            .repository
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(first))
        {
            if let Some(rest) = rest
                && let Some(selected) = context.requested_alias(&context.repository.join(rest))
            {
                return selected;
            }
            return rest.map_or_else(|| target.to_path_buf(), |rest| target.join(rest));
        }
        if context
            .requested_worktree
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(first))
            || context
                .worktree
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(first))
        {
            return rest.map_or_else(|| target.to_path_buf(), |rest| target.join(rest));
        }
        if let Some(repo) = repos
            .iter()
            .find(|repo| repo.name.eq_ignore_ascii_case(first))
        {
            let root = Path::new(&repo.path);
            return rest.map_or_else(|| root.to_path_buf(), |rest| root.join(rest));
        }
        let mut candidates = vec![
            self.cwd.join(first),
            self.cwd.join("oss").join(first),
            self.cwd.join("repos").join(first),
            self.cwd.join("dev").join(first),
        ];
        if let Some(parent) = context.repository.parent() {
            candidates.push(parent.join(first));
        }
        if let Some(parent) = self.cwd.parent() {
            candidates.push(parent.join(first));
        }
        if let Some(root) = candidates
            .iter()
            .find(|candidate| candidate.join(".git").exists())
        {
            return rest.map_or_else(|| root.clone(), |rest| root.join(rest));
        }
        if first.contains(['-', '_']) || first.chars().next().is_some_and(char::is_uppercase) {
            if let Some(repo) =
                super::discovery::discover_repositories(&self.cwd, &self.environment)
                    .into_iter()
                    .find(|repo| repo.name.eq_ignore_ascii_case(first))
            {
                let root = PathBuf::from(repo.path);
                return rest.map_or_else(|| root.clone(), |rest| root.join(rest));
            }
        }
        target.join(trimmed)
    }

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

fn token_boundary(ch: char) -> bool {
    !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-'
}

pub(in crate::shell) fn mentions_name(text: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let name = name.to_ascii_lowercase();
    let text = text.to_ascii_lowercase();
    text.match_indices(&name).any(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + name.len()..].chars().next();
        before.is_none_or(token_boundary) && after.is_none_or(token_boundary)
    })
}

pub(in crate::shell) fn explicit_repository_hint(text: &str) -> bool {
    if text.split(['"', '\'', '`', '\n', '\r']).any(|part| {
        let part = part.trim();
        Path::new(part).is_absolute()
            || part
                .split_whitespace()
                .any(|token| Path::new(token.trim_matches([',', ';', ')', ']', '}'])).is_absolute())
    }) {
        return true;
    }
    let generic = [
        "actions",
        "api",
        "azure",
        "build",
        "cargo",
        "cli",
        "complete",
        "convert",
        "create",
        "deploy",
        "finish",
        "ghid",
        "github",
        "http",
        "implement",
        "inspect",
        "linux",
        "macos",
        "maintain",
        "plan",
        "please",
        "powershell",
        "readme",
        "rust",
        "setup",
        "task",
        "tdd",
        "update",
        "windows",
        "work",
    ];
    let mut previous = None;
    for (index, token) in text
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
        .filter(|token| !token.is_empty())
        .enumerate()
    {
        let lower = token.to_ascii_lowercase();
        if previous
            .as_deref()
            .is_some_and(|word| matches!(word, "repo" | "repository" | "project"))
            && !matches!(
                lower.as_str(),
                "named" | "the" | "this" | "that" | "current"
            )
            && !generic.contains(&lower.as_str())
        {
            return true;
        }
        if token.len() >= 4
            && (token.contains(['-', '_']) && !token.starts_with("--"))
            && !generic.contains(&lower.as_str())
        {
            return true;
        }
        if index > 0
            && token.len() >= 4
            && token.chars().next().is_some_and(char::is_uppercase)
            && !token.chars().all(char::is_uppercase)
            && !generic.contains(&lower.as_str())
        {
            return true;
        }
        previous = Some(lower);
    }
    false
}

pub(in crate::shell) fn direct_named_repositories(
    text: &str,
    cwd: &Path,
    repository: Option<&Path>,
) -> Vec<RepoEntry> {
    let generic = [
        "actions",
        "api",
        "azure",
        "backend",
        "cargo",
        "cli",
        "code",
        "complete",
        "deploy",
        "entire",
        "except",
        "github",
        "local",
        "maintain",
        "migration",
        "monorepo",
        "project",
        "quality",
        "repo",
        "repository",
        "rust",
        "security",
        "services",
        "stack",
        "task",
        "test",
        "tests",
        "work",
        "worktree",
    ];
    let mut roots = vec![
        cwd.to_path_buf(),
        cwd.join("oss"),
        cwd.join("repos"),
        cwd.join("dev"),
    ];
    if let Some(parent) = repository.and_then(Path::parent) {
        roots.push(parent.to_path_buf());
    }
    if let Some(parent) = cwd.parent() {
        roots.push(parent.to_path_buf());
    }
    let mut unique = Vec::new();
    for root in roots {
        if !unique
            .iter()
            .any(|found: &PathBuf| same_workspace_path(found, &root))
        {
            unique.push(root);
        }
    }
    let mut indexed = Vec::new();
    for root in unique {
        let entries = fs::read_dir(&root)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .take(256)
                    .filter_map(|entry| {
                        let name = entry.file_name().to_str()?.to_owned();
                        let path = entry.path();
                        path.join(".git").exists().then_some((name, path))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        indexed.push((root, entries));
    }
    let mut found = Vec::new();
    for token in text
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-' && ch != '_')
        .filter(|token| {
            token.len() >= 3 && !generic.iter().any(|name| name.eq_ignore_ascii_case(token))
        })
        .take(64)
    {
        for (root, entries) in &indexed {
            let exact = root.join(token);
            let candidate = if exact.join(".git").exists() {
                Some(exact)
            } else {
                entries
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(token))
                    .map(|(_, path)| path.clone())
            };
            if let Some(path) = candidate
                && !found
                    .iter()
                    .any(|repo: &RepoEntry| same_workspace_path(Path::new(&repo.path), &path))
            {
                found.push(inspect_git_repo(&path, path.join(".git").is_file()));
            }
        }
    }
    found
}

pub(in crate::shell) fn mentions_path(text: &str, path: &Path) -> bool {
    let text = text.replace('\\', "/");
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return false;
    }
    let (text, path) = if cfg!(windows) {
        (text.to_ascii_lowercase(), path.to_ascii_lowercase())
    } else {
        (text, path.to_owned())
    };
    text.match_indices(&path).any(|(index, _)| {
        let before = text[..index].chars().next_back();
        let after = text[index + path.len()..].chars().next();
        before.is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
            && after
                .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-' && ch != '.')
    })
}

pub(in crate::shell) fn explicit_target_repositories(
    text: &str,
    repos: &[RepoEntry],
) -> Vec<RepoEntry> {
    let mut matched = repos
        .iter()
        .filter(|repo| {
            mentions_name(text, &repo.name) || mentions_path(text, Path::new(&repo.path))
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut candidates = Vec::new();
    for part in text.split(['"', '\'', '`', '\n', '\r']) {
        let part = part.trim();
        if Path::new(part).is_absolute() {
            candidates.push(part);
        } else {
            candidates.extend(
                part.split_whitespace()
                    .map(|token| token.trim_matches([',', ';', ')', ']', '}'])),
            );
        }
    }
    for token in candidates {
        let path = Path::new(token);
        if path.is_absolute()
            && path.join(".git").exists()
            && !matched
                .iter()
                .any(|repo| same_workspace_path(path, Path::new(&repo.path)))
        {
            matched.push(inspect_git_repo(path, path.join(".git").is_file()));
        }
    }
    matched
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
