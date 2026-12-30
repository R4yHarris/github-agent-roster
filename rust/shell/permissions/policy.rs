use crate::shell::is_protected_agent_edit_path;
use crate::{Error, paths};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) enum Kind {
    Read,
    Write,
    Delete,
    Shell,
    Git,
    Network,
    Mcp,
    Tool,
}

impl Kind {
    pub(in crate::shell) fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "read" | "fs:read" => Some(Self::Read),
            "write" | "fs:write" | "fs:create" | "fs:edit" | "fs:mkdir" | "fs:copy" | "fs:move" => {
                Some(Self::Write)
            }
            "delete" | "fs:delete" => Some(Self::Delete),
            "shell" | "exec" | "cmd:host" | "command" => Some(Self::Shell),
            "git" | "git:init" | "git:worktree" | "git:status" => Some(Self::Git),
            "network" | "url" | "web" | "webfetch" => Some(Self::Network),
            "mcp" => Some(Self::Mcp),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }

    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Read => "Read",
            Self::Write => "Write",
            Self::Delete => "Delete",
            Self::Shell => "Shell",
            Self::Git => "Git",
            Self::Network => "Network",
            Self::Mcp => "Mcp",
            Self::Tool => "Tool",
        }
    }

    pub(in crate::shell) fn path(self) -> bool {
        matches!(self, Self::Read | Self::Write | Self::Delete)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) enum Effect {
    Allow,
    Ask,
    Deny,
}

impl Effect {
    pub(in crate::shell) fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "allow" => Some(Self::Allow),
            "ask" => Some(Self::Ask),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }

    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Allow => "ALLOW",
            Self::Ask => "ASK",
            Self::Deny => "DENY",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::shell) enum Scope {
    Session,
    Project,
    Machine,
}

impl Scope {
    pub(in crate::shell) fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "session" => Some(Self::Session),
            "project" | "repo" | "repository" => Some(Self::Project),
            "machine" | "global" | "user" | "permanent" | "persistent" => Some(Self::Machine),
            _ => None,
        }
    }

    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Project => "project",
            Self::Machine => "machine",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) enum Risk {
    Low,
    Medium,
    High,
}

impl Risk {
    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::Medium => "MEDIUM",
            Self::High => "HIGH",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::shell) struct Action {
    pub(in crate::shell) kind: Kind,
    pub(in crate::shell) target: String,
    pub(in crate::shell) elevated: bool,
}

impl Action {
    pub(in crate::shell) fn new(kind: Kind, target: impl Into<String>) -> Self {
        Self {
            kind,
            target: target.into(),
            elevated: false,
        }
    }

    pub(in crate::shell) fn path(kind: Kind, path: &Path) -> Self {
        Self::new(kind, path.to_string_lossy().into_owned())
    }

    pub(in crate::shell) fn risk(&self) -> Risk {
        if self.elevated {
            return Risk::High;
        }
        match self.kind {
            Kind::Read => Risk::Low,
            Kind::Tool if self.target.starts_with("identity:") || self.target == "vault:secure" => {
                Risk::High
            }
            Kind::Write | Kind::Network | Kind::Tool => Risk::Medium,
            Kind::Git => {
                if safe_read_only_git(&self.target) {
                    Risk::Low
                } else {
                    Risk::Medium
                }
            }
            Kind::Shell => {
                if safe_read_only_shell(&self.target) {
                    Risk::Low
                } else if dangerous_shell(&self.target) {
                    Risk::High
                } else {
                    Risk::Medium
                }
            }
            Kind::Delete | Kind::Mcp => Risk::High,
        }
    }

    pub(in crate::shell) fn proposed_rule(&self, cwd: &Path) -> String {
        let target = if self.kind.path() {
            Path::new(&self.target)
                .strip_prefix(cwd)
                .ok()
                .map(|relative| {
                    if relative.as_os_str().is_empty() {
                        ".".to_owned()
                    } else {
                        relative.to_string_lossy().into_owned()
                    }
                })
                .unwrap_or_else(|| self.target.clone())
        } else {
            self.target.clone()
        };
        format!("{}({target})", self.kind.label())
    }

    pub(in crate::shell) fn parse(kind: &str, target: &str) -> Result<Self, Error> {
        let kind = Kind::parse(kind).ok_or_else(|| Error::type_error("Unknown permission action. Use Read, Write, Delete, Shell, Git, Network, Mcp or Tool."))?;
        if target.trim().is_empty() || target.len() > 4096 || target.chars().any(char::is_control) {
            return Err(Error::type_error(
                "Permission actions require a bounded, nonempty target without controls.",
            ));
        }
        Ok(Self::new(kind, target.trim()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::shell) struct Decision {
    pub(in crate::shell) effect: Effect,
    pub(in crate::shell) reason: String,
    pub(in crate::shell) source: String,
    pub(in crate::shell) id: Option<String>,
}

impl Decision {
    pub(in crate::shell) fn new(
        effect: Effect,
        source: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            effect,
            reason: reason.into(),
            source: source.into(),
            id: None,
        }
    }

    pub(in crate::shell) fn with_id(mut self, id: String) -> Self {
        self.id = Some(id);
        self
    }
}

pub(in crate::shell) fn hard_deny(action: &Action) -> Option<&'static str> {
    if action.kind.path() {
        let path = Path::new(&action.target);
        let secret = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let name = name.to_ascii_lowercase();
                name == ".env"
                    || (name.starts_with(".env.") && name != ".env.example")
                    || name.ends_with(".pem")
                    || name.ends_with(".key")
                    || name.ends_with(".pfx")
                    || name.contains("firebase-adminsdk")
            });
        if secret || path.components().any(|component| matches!(component, Component::Normal(name) if [".git", ".roster"].iter().any(|blocked| name.eq_ignore_ascii_case(blocked)))) {
            return Some("human-owned policy, workflow, vendor, Git metadata or secret surface");
        }
        if action.kind != Kind::Read && (is_protected_agent_edit_path(path) || workflow_path(path) || path.components().any(|component| matches!(component, Component::Normal(name) if name.eq_ignore_ascii_case("vendor")))) {
            return Some("human-owned policy, workflow, vendor, Git metadata or secret surface");
        }
    }

    if action.kind == Kind::Shell {
        let command = action.target.to_ascii_lowercase().replace('\\', "/");
        if command.contains("rm -rf /")
            || command.contains("rm -fr /")
            || (drive_root(&command)
                && (command.contains("format ")
                    || command.contains("del /s /q")
                    || command.contains("rd /s /q")
                    || command.contains("rm -rf")
                    || command.contains("rm -fr")
                    || (command.contains("remove-item") && command.contains("-recurse"))))
            || command.contains("mkfs.")
            || (command.contains("dd if=") && command.contains("of=/dev/"))
        {
            return Some("destructive root or drive wipe");
        }
        if command.contains("git push") {
            return Some("Git publication belongs to the reviewed GitHub App publisher");
        }
        if command.contains("agent-policy.yml")
            || command.contains(".github/workflows")
            || command.contains("vendor/github-agent-contracts")
            || command.contains(".env")
            || command.contains(".pem")
            || command.contains(".key")
            || command.contains(".pfx")
        {
            return Some("protected policy, workflow, vendor or secret surface");
        }
    }
    if action.kind == Kind::Git
        && matches!(
            action.target.to_ascii_lowercase().as_str(),
            "push" | "force-push" | "merge" | "publish"
        )
    {
        return Some("publication belongs to the reviewed GitHub App publisher");
    }
    if action.kind == Kind::Tool
        && matches!(
            action.target.to_ascii_lowercase().as_str(),
            "publish" | "deploy"
        )
    {
        return Some("publication and deploy require separate human-owned authority");
    }
    None
}

pub(in crate::shell) fn workflow_path(path: &Path) -> bool {
    let mut github = false;
    for component in path.components() {
        if let Component::Normal(name) = component {
            if github && name.eq_ignore_ascii_case("workflows") {
                return true;
            }
            github = name.eq_ignore_ascii_case(".github");
        }
    }
    false
}

pub(in crate::shell) fn safe_read_only_shell(command: &str) -> bool {
    if compound_shell(command) {
        return false;
    }
    let command = command.trim().to_ascii_lowercase();
    if command.contains("--output") || command.contains("--ext-diff") || command.contains("--exec")
    {
        return false;
    }
    matches!(
        command.as_str(),
        "pwd"
            | "whoami"
            | "ls"
            | "dir"
            | "get-childitem"
            | "get-location"
            | "git branch --show-current"
            | "git worktree list"
    ) || [
        "git status",
        "git diff",
        "git log",
        "git ls-files",
        "ls",
        "dir",
        "get-childitem",
    ]
    .iter()
    .any(|prefix| {
        command == *prefix
            || command
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with(' '))
    })
}

fn drive_root(command: &str) -> bool {
    let bytes = command.as_bytes();
    bytes.windows(2).enumerate().any(|(index, window)| {
        window[0].is_ascii_alphabetic()
            && window[1] == b':'
            && (index == 0
                || bytes
                    .get(index - 1)
                    .is_some_and(|byte| !byte.is_ascii_alphanumeric()))
            && match bytes.get(index + 2) {
                Some(b'/') => bytes.get(index + 3).is_none_or(|byte| {
                    byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b';' | b'|' | b'&')
                }),
                Some(byte) => {
                    byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b';' | b'|' | b'&')
                }
                None => true,
            }
    })
}

pub(in crate::shell) fn safe_read_only_git(operation: &str) -> bool {
    matches!(
        operation.to_ascii_lowercase().as_str(),
        "status"
            | "worktrees"
            | "list"
            | "diff"
            | "log"
            | "ls-files"
            | "ls_files"
            | "branches"
            | "deep-audit"
            | "deep_audit"
    )
}

fn dangerous_shell(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    [
        "rm ",
        "del ",
        "remove-item",
        "git reset",
        "git clean",
        "git push",
        "sudo ",
        "curl ",
        "wget ",
        "invoke-webrequest",
        "npm install",
        "pip install",
        "cargo install",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

pub(in crate::shell) fn pattern_matches(
    kind: Kind,
    pattern: &str,
    target: &str,
    project: &Path,
    effect: Effect,
) -> bool {
    if kind.path() {
        let pattern = pattern.replace('\\', "/");
        let pattern = if Path::new(&pattern).is_absolute() {
            PathBuf::from(pattern)
        } else {
            project.join(pattern)
        };
        let target = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            project.join(target)
        };
        let pattern = normalized_path(&pattern);
        let target = normalized_path(&target);
        return glob(&pattern, &target, true)
            || pattern
                .strip_suffix("/**")
                .is_some_and(|base| base == target);
    }
    if kind == Kind::Network {
        return glob(&normalize_host(pattern), &normalize_host(target), false);
    }
    if kind == Kind::Shell && effect == Effect::Allow && compound_shell(target) && pattern != target
    {
        return false;
    }
    if kind == Kind::Shell && effect != Effect::Allow {
        return glob(pattern, target, false)
            || shell_segments(target)
                .iter()
                .any(|segment| glob(pattern, segment, false));
    }
    glob(pattern, target, false)
}

fn normalized_path(path: &Path) -> String {
    let raw = paths::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    if cfg!(windows) {
        raw.to_ascii_lowercase()
    } else {
        raw
    }
}

fn normalize_host(value: &str) -> String {
    let value = value.trim().trim_start_matches("domain:");
    let value = value.split_once("://").map_or(value, |(_, rest)| rest);
    let value = value.split('/').next().unwrap_or(value);
    let value = value.rsplit('@').next().unwrap_or(value);
    let (host, port) = value
        .split_once(':')
        .map_or((value, None), |(host, port)| (host, Some(port)));
    if host.eq_ignore_ascii_case("localhost")
        || host.starts_with("127.")
        || host.starts_with("10.")
        || host.starts_with("192.168.")
    {
        return if let Some(port) = port {
            format!("{}:{port}", host.to_ascii_lowercase())
        } else {
            host.to_ascii_lowercase()
        };
    }
    host.to_ascii_lowercase()
}

fn compound_shell(command: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            }
        } else if matches!(ch, '"' | '\'') {
            quote = Some(ch);
        } else if matches!(ch, ';' | '|' | '&' | '>' | '<' | '\n' | '\r' | '`') {
            return true;
        }
    }
    command.contains("$(")
}

fn shell_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            }
        } else if matches!(ch, '"' | '\'') {
            quote = Some(ch);
        } else if matches!(ch, ';' | '|' | '&' | '\n' | '\r') {
            let segment = command[start..index].trim();
            if !segment.is_empty() {
                segments.push(segment);
            }
            start = index + ch.len_utf8();
        }
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

fn glob(pattern: &str, target: &str, path: bool) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let target = target.chars().collect::<Vec<_>>();
    let mut previous = vec![false; target.len() + 1];
    previous[0] = true;
    let mut skip = false;
    for (index, &token) in pattern.iter().enumerate() {
        if skip {
            skip = false;
            continue;
        }
        let mut current = vec![false; target.len() + 1];
        if token == '*' {
            let recursive = path && pattern.get(index + 1) == Some(&'*');
            skip = recursive;
            current[0] = previous[0];
            for position in 1..=target.len() {
                let separator = target[position - 1] == '/';
                current[position] = previous[position]
                    || (current[position - 1] && (!path || recursive || !separator));
            }
        } else {
            for position in 1..=target.len() {
                let ch = target[position - 1];
                current[position] =
                    previous[position - 1] && (token == '?' && (!path || ch != '/') || token == ch);
            }
        }
        previous = current;
    }
    previous[target.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_match_paths_commands_and_hard_denies() {
        let root = Path::new(if cfg!(windows) { "D:/repo" } else { "/repo" });
        assert!(pattern_matches(
            Kind::Read,
            "src/**",
            "src/lib.rs",
            root,
            Effect::Allow
        ));
        assert!(pattern_matches(
            Kind::Read,
            "src/**",
            "src/nested/lib.rs",
            root,
            Effect::Allow
        ));
        assert!(pattern_matches(
            Kind::Read,
            "src/**",
            "src",
            root,
            Effect::Deny
        ));
        assert!(!pattern_matches(
            Kind::Read,
            "src/*",
            "src/nested/lib.rs",
            root,
            Effect::Allow
        ));
        assert!(pattern_matches(
            Kind::Shell,
            "git status*",
            "git status --short",
            root,
            Effect::Allow
        ));
        assert!(!pattern_matches(
            Kind::Shell,
            "git status*",
            "git status && rm -rf /",
            root,
            Effect::Allow
        ));
        assert!(pattern_matches(
            Kind::Shell,
            "rm *",
            "git status && rm -rf /",
            root,
            Effect::Deny
        ));
        assert!(hard_deny(&Action::new(Kind::Shell, "git push --force")).is_some());
        assert!(hard_deny(&Action::new(Kind::Shell, "git push origin feature")).is_some());
        assert!(hard_deny(&Action::new(Kind::Write, "agent-policy.yml")).is_some());
        assert!(hard_deny(&Action::new(Kind::Read, "agent-policy.yml")).is_none());
        assert!(hard_deny(&Action::new(Kind::Read, ".github/workflows/ci.yml")).is_none());
        assert!(hard_deny(&Action::new(Kind::Write, ".github/workflows/ci.yml")).is_some());
        assert!(
            hard_deny(&Action::new(
                Kind::Write,
                ".github/instructions/cli.instructions.md"
            ))
            .is_none()
        );
        assert!(hard_deny(&Action::new(Kind::Read, ".env")).is_some());
        assert!(hard_deny(&Action::new(Kind::Read, ".git/config")).is_some());
        assert!(hard_deny(&Action::new(Kind::Shell, "Remove-Item -Recurse E:/")).is_some());
        assert!(hard_deny(&Action::new(Kind::Shell, "format E:")).is_some());
        assert!(hard_deny(&Action::new(Kind::Shell, "Remove-Item -Recurse E:/bounded")).is_none());
        assert!(safe_read_only_shell("git diff --stat"));
        assert!(!safe_read_only_shell("git diff --output=file"));
        assert!(!safe_read_only_shell("git status && echo x"));
    }
}
