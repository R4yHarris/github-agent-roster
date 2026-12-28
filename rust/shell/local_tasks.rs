use crate::json::Value;
use crate::shell::elevation;
use crate::shell::local_copy;
use crate::shell::permissions::policy::{Action, Kind};
use crate::shell::session::WorkspaceContext;
use crate::state::secure;
use crate::text::Text;
use crate::{Error, cancel::CancellationToken, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[derive(Debug, Clone)]
pub(super) struct Request {
    operations: Vec<Operation>,
    elevated: bool,
}

pub(super) struct WorkspaceResult {
    pub(super) output: String,
    pub(super) context: Option<WorkspaceContext>,
}

pub(super) struct ToolArgs {
    pub(super) operation: String,
    pub(super) source: String,
    pub(super) destination: String,
    pub(super) branch: String,
    pub(super) content: String,
    pub(super) old: String,
    pub(super) new: String,
    pub(super) recursive: bool,
    pub(super) elevated: bool,
}

#[derive(Debug, Clone)]
enum Operation {
    Copy(local_copy::Request),
    Move {
        source: PathBuf,
        target: PathBuf,
    },
    Mkdir(PathBuf),
    GitInit(PathBuf),
    GitStatus(PathBuf),
    Worktree {
        root: PathBuf,
        branch: String,
        path: PathBuf,
    },
    Worktrees(PathBuf),
    Read(PathBuf),
    CopyFile {
        source: PathBuf,
        target: PathBuf,
    },
    Create {
        path: PathBuf,
        content: String,
    },
    Write {
        path: PathBuf,
        content: String,
    },
    Edit {
        path: PathBuf,
        old: String,
        new: String,
    },
    Delete {
        path: PathBuf,
        recursive: bool,
    },
    Elevated(Vec<String>),
}

fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in text.chars() {
        if let Some(end) = quote {
            if ch == end {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if matches!(ch, '"' | '\'' | '`') && current.is_empty() {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn clean_path(value: &str) -> &str {
    let value = value.trim_matches(['"', '\'', '`', ',', ';']);
    if value.ends_with('.') && !value.ends_with("..") && !value.ends_with(':') {
        value.trim_end_matches('.')
    } else {
        value
    }
}

pub(super) fn local_path(cwd: &Path, value: &str) -> Result<PathBuf, Error> {
    if value.is_empty() || value.chars().any(char::is_control) || value.contains("://") {
        return Err(Error::type_error(
            "Supply a local filesystem path, not a URL or shell command.",
        ));
    }
    let mut path = PathBuf::from(value);
    if cfg!(windows) && value.starts_with("/mnt/") {
        path = crate::attachments::translate_cross_os_path(value)
            .ok_or_else(|| Error::type_error("Cannot resolve the WSL drive path."))?
            .into();
    } else if !cfg!(windows) && (value.starts_with(r"\\wsl") || value.starts_with("//wsl")) {
        path = crate::attachments::translate_cross_os_path(value)
            .ok_or_else(|| Error::type_error("Cannot resolve the WSL path on this platform."))?
            .into();
    }
    paths::resolve(cwd, &path)
}

fn path_like(value: &str) -> bool {
    value.contains(['/', '\\']) || value.contains(':') || value == "." || value == ".."
}

fn named_child(directory: &Path, name: &str) -> Option<PathBuf> {
    let exact = directory.join(name);
    if exact.exists() {
        return Some(exact);
    }
    fs::read_dir(directory).ok()?.flatten().find_map(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|found| found.eq_ignore_ascii_case(name))
            .then(|| entry.path())
    })
}

fn wsl_candidates(value: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if !cfg!(windows) {
        return candidates;
    }
    let relative = value.trim_start_matches(['/', '\\']).replace('\\', "/");
    let relative = relative.strip_prefix("repos/").unwrap_or(&relative);
    let roots = [r"\\wsl.localhost", r"\\wsl$"];
    for root in roots {
        let Ok(distros) = fs::read_dir(root) else {
            continue;
        };
        for distro in distros.flatten().map(|entry| entry.path()) {
            let Ok(users) = fs::read_dir(distro.join("home")) else {
                continue;
            };
            for user in users.flatten().map(|entry| entry.path()) {
                let repos = user.join("repos");
                let parts = relative.split('/').collect::<Vec<_>>();
                let mut candidate = repos.clone();
                let mut complete = true;
                for part in &parts {
                    let Some(next) = named_child(&candidate, part) else {
                        complete = false;
                        break;
                    };
                    candidate = next;
                }
                if complete && candidate != repos && candidate.exists() {
                    candidates.push(candidate);
                }
            }
        }
    }
    candidates
}

fn source_path(cwd: &Path, value: &str) -> Result<PathBuf, Error> {
    let direct = local_path(cwd, value)?;
    if direct.exists() {
        return Ok(direct);
    }
    if path_like(value) {
        let path = Path::new(value);
        if path.is_absolute() {
            return Err(Error::new(
                "PathNotFound",
                format!("Source does not exist: {}", direct.display()),
            ));
        }
    } else if let Some(name) = cwd.file_name().and_then(|name| name.to_str())
        && name.eq_ignore_ascii_case(value)
    {
        return Ok(cwd.to_path_buf());
    }
    let mut candidates = Vec::new();
    if let Some(parent) = cwd.parent() {
        if let Some(candidate) = named_child(parent, value) {
            candidates.push(candidate);
        }
    }
    candidates.extend(wsl_candidates(value));
    if let Some(exact) = candidates.iter().find(|path| {
        let expected = value.rsplit(['/', '\\']).next().unwrap_or(value);
        path.file_name().and_then(|name| name.to_str()) == Some(expected)
    }) {
        return Ok(exact.clone());
    }
    if let Some(candidate) = candidates.first() {
        return Err(Error::new(
            "PathNotFound",
            format!(
                "Exact source casing was not found: {value}. Found {} instead; use the exact path.",
                candidate.display()
            ),
        ));
    }
    Err(Error::new(
        "PathNotFound",
        format!(
            "Source does not exist: {}. Use its exact path, including WSL casing.",
            direct.display()
        ),
    ))
}

fn slug(value: &str) -> Result<String, Error> {
    if value.is_empty()
        || value.len() > 100
        || value
            .chars()
            .any(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '/')))
    {
        return Err(Error::type_error(
            "A branch or worktree name must use ASCII letters, digits, -, _ or /.",
        ));
    }
    if value.starts_with(['-', '/'])
        || value.ends_with(['/', '.'])
        || value.contains("//")
        || value.contains("..")
    {
        return Err(Error::type_error("Invalid Git branch or worktree name."));
    }
    Ok(value.to_owned())
}

fn worktree(
    root: &Path,
    name: &str,
    branch: Option<&str>,
    path: Option<&str>,
) -> Result<Operation, Error> {
    let name = slug(name)?;
    let branch = slug(branch.unwrap_or(&format!("feat/{name}")))?;
    let path = if let Some(path) = path {
        local_path(root, path)?
    } else {
        root.join(".worktrees")
            .join(name.rsplit('/').next().unwrap_or(&name))
    };
    if path == root || !path.starts_with(root) && path.parent().is_none() {
        return Err(Error::type_error(
            "A worktree must use a separate destination from its repository.",
        ));
    }
    Ok(Operation::Worktree {
        root: root.to_path_buf(),
        branch,
        path,
    })
}

fn natural_copy(cwd: &Path, text: &str) -> Result<Option<(Operation, PathBuf)>, Error> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("copy ") && !lower.contains("move ") {
        return Ok(None);
    }
    let tokens = words(text);
    let Some(action_index) = tokens
        .iter()
        .position(|word| matches!(word.to_ascii_lowercase().as_str(), "copy" | "move"))
    else {
        return Ok(None);
    };
    if tokens[..action_index].iter().any(|word| {
        !matches!(
            word.to_ascii_lowercase().as_str(),
            "please" | "can" | "could" | "you" | "let" | "lets" | "us"
        )
    }) {
        return Ok(None);
    }
    let action = tokens[action_index].to_ascii_lowercase();
    let Some(to) = tokens
        .iter()
        .enumerate()
        .skip(action_index + 1)
        .find_map(|(i, word)| {
            (word.eq_ignore_ascii_case("to") || word.eq_ignore_ascii_case("into")).then_some(i)
        })
    else {
        return Ok(None);
    };
    let source_tokens = &tokens[action_index + 1..to];
    let explicit_kind = source_tokens.iter().any(|word| {
        matches!(
            word.to_ascii_lowercase().as_str(),
            "repository" | "repo" | "directory" | "folder" | "file"
        )
    });
    let source_tokens = source_tokens
        .iter()
        .map(String::as_str)
        .filter(|word| {
            !matches!(
                word.to_ascii_lowercase().as_str(),
                "the"
                    | "a"
                    | "my"
                    | "local"
                    | "repository"
                    | "repo"
                    | "directory"
                    | "folder"
                    | "from"
                    | "at"
            )
        })
        .collect::<Vec<_>>();
    let source = if source_tokens.len() == 1 {
        source_tokens[0].to_owned()
    } else if source_tokens.iter().all(|word| !path_like(word)) {
        source_tokens.join(" ")
    } else {
        source_tokens
            .iter()
            .find(|word| path_like(word))
            .map_or_else(|| source_tokens.join(" "), |word| (*word).to_owned())
    };
    if source.is_empty() {
        return Ok(None);
    }
    if !explicit_kind && !path_like(&source) && !local_path(cwd, &source)?.exists() {
        return Ok(None);
    }
    let destination_tokens = &tokens[to + 1..];
    let Some(destination) = destination_tokens.iter().find(|word| {
        !matches!(
            word.to_ascii_lowercase().as_str(),
            "the"
                | "a"
                | "my"
                | "local"
                | "dev"
                | "drive"
                | "directory"
                | "folder"
                | "and"
                | "then"
                | "git"
                | "init"
                | "worktree"
                | "branch"
        )
    }) else {
        return Err(Error::type_error("Supply a destination after 'to'."));
    };
    let source = source_path(cwd, clean_path(&source))?;
    let target = local_path(cwd, clean_path(destination))?;
    let target = destination_for(&source, target);
    if action == "copy" {
        let copy = local_copy::Request::directory_paths(source, target.clone())?;
        Ok(Some((Operation::Copy(copy), target)))
    } else {
        Ok(Some((
            Operation::Move {
                source,
                target: target.clone(),
            },
            target,
        )))
    }
}

fn destination_for(source: &Path, mut target: PathBuf) -> PathBuf {
    if target.is_dir()
        && !target.file_name().is_some_and(|name| {
            source
                .file_name()
                .is_some_and(|source| name.eq_ignore_ascii_case(source))
        })
    {
        if let Some(name) = source.file_name() {
            target.push(name);
        }
    }
    target
}

fn natural_root(cwd: &Path, text: &str) -> Result<PathBuf, Error> {
    let tokens = words(text);
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(token.to_ascii_lowercase().as_str(), "for" | "in" | "at") {
            continue;
        }
        let Some(next) = tokens.get(index + 1) else {
            continue;
        };
        if matches!(
            next.to_ascii_lowercase().as_str(),
            "the" | "a" | "my" | "this" | "next"
        ) {
            if let Some(next) = tokens.get(index + 2)
                && !matches!(
                    next.to_ascii_lowercase().as_str(),
                    "next" | "git" | "repo" | "repository" | "worktree" | "branch"
                )
                && !next.eq_ignore_ascii_case("ask")
                && (path_like(next) || named_child(cwd, next).is_some())
            {
                return source_path(cwd, clean_path(next));
            }
            continue;
        }
        if path_like(next) || named_child(cwd, next).is_some() {
            return source_path(cwd, clean_path(next));
        }
    }
    let name = tokens.iter().find(|word| {
        let word = clean_path(word);
        word.len() >= 4
            && (cwd
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(word))
                || (word.chars().next().is_some_and(char::is_uppercase)
                    && !matches!(word, "Git" | "Rust" | "Copy" | "Init")
                    && !wsl_candidates(word).is_empty()))
    });
    if let Some(name) = name {
        return source_path(cwd, clean_path(name));
    }
    Ok(cwd.to_path_buf())
}

fn natural_name(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("rust")
        && (lower.contains("convert")
            || lower.contains("migration")
            || lower.contains("rewrite")
            || lower.contains("backend"))
    {
        "rust-backend-migration".to_owned()
    } else {
        let tokens = words(text);
        for (index, token) in tokens.iter().enumerate() {
            if !matches!(token.to_ascii_lowercase().as_str(), "branch" | "worktree") {
                continue;
            }
            let next = tokens.get(index + 1).map(String::as_str);
            let next = if next.is_some_and(|word| word.eq_ignore_ascii_case("named")) {
                tokens.get(index + 2).map(String::as_str)
            } else {
                next
            };
            if let Some(next) = next
                && !matches!(
                    next.to_ascii_lowercase().as_str(),
                    "for" | "and" | "the" | "next" | "ask" | "to" | "in" | "a"
                )
                && slug(next).is_ok()
            {
                return next.to_owned();
            }
        }
        "next-ask".to_owned()
    }
}

fn explicit(cwd: &Path, text: &str) -> Result<Option<Request>, Error> {
    let mut tokens = words(text);
    if tokens.is_empty() {
        return Ok(None);
    }
    let group = tokens[0].trim_start_matches('/').to_ascii_lowercase();
    if !matches!(group.as_str(), "git" | "fs" | "sudo" | "elevate") {
        return Ok(None);
    }
    if matches!(group.as_str(), "sudo" | "elevate") {
        if tokens.len() < 2 {
            return Err(Error::type_error(
                "Use /sudo COMMAND [ARGS] to request one-time OS elevation.",
            ));
        }
        let command = tokens[1..].to_vec();
        elevation::validate(&command)?;
        return Ok(Some(Request {
            operations: vec![Operation::Elevated(command)],
            elevated: false,
        }));
    }
    if tokens.len() < 2 {
        return Err(Error::type_error(
            "Use /git init|status|worktree add; or /fs read|create|write|edit|delete|mkdir|copy|move.",
        ));
    }
    let elevated = text.trim_end().ends_with(" --elevated") || text.trim_end().ends_with(" --sudo");
    if elevated {
        tokens.pop();
    }
    let verb = tokens[1].to_ascii_lowercase();
    let args = &tokens[2..];
    let operation = match (group.as_str(), verb.as_str()) {
        ("git", "init") => Operation::GitInit(if let Some(path) = args.first() {
            local_path(cwd, path)?
        } else {
            cwd.to_path_buf()
        }),
        ("git", "status") => Operation::GitStatus(if let Some(path) = args.first() {
            local_path(cwd, path)?
        } else {
            cwd.to_path_buf()
        }),
        ("git", "worktree") => {
            if args
                .first()
                .is_some_and(|arg| arg.eq_ignore_ascii_case("list"))
            {
                Operation::Worktrees(
                    args.get(1)
                        .map(|p| local_path(cwd, p))
                        .transpose()?
                        .unwrap_or_else(|| cwd.to_path_buf()),
                )
            } else if args
                .first()
                .is_some_and(|arg| arg.eq_ignore_ascii_case("add"))
            {
                let name = args.get(1).ok_or_else(|| {
                    Error::type_error("Use /git worktree add NAME [--branch BRANCH] [--path PATH].")
                })?;
                let root = args
                    .iter()
                    .position(|arg| arg == "--repo")
                    .and_then(|i| args.get(i + 1))
                    .map(|p| local_path(cwd, p))
                    .transpose()?
                    .unwrap_or_else(|| cwd.to_path_buf());
                let branch = args
                    .iter()
                    .position(|arg| arg == "--branch" || arg == "-b")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str);
                let path = args
                    .iter()
                    .position(|arg| arg == "--path")
                    .and_then(|i| args.get(i + 1))
                    .map(String::as_str);
                worktree(&root, name, branch, path)?
            } else {
                return Err(Error::type_error(
                    "Use /git worktree add NAME [--branch BRANCH] [--path PATH] or /git worktree list.",
                ));
            }
        }
        ("fs", "mkdir") => {
            let path = args
                .first()
                .ok_or_else(|| Error::type_error("Use /fs mkdir PATH."))?;
            Operation::Mkdir(local_path(cwd, path)?)
        }
        ("fs", "read") => {
            let path = args
                .first()
                .ok_or_else(|| Error::type_error("Use /fs read PATH."))?;
            Operation::Read(local_path(cwd, path)?)
        }
        ("fs", "create" | "write") => {
            let path = args
                .first()
                .ok_or_else(|| Error::type_error("Use /fs create|write PATH [CONTENT]."))?;
            let content = args.get(1).map(String::as_str).unwrap_or("");
            if args.len() > 2 {
                return Err(Error::type_error("Quote file content as one argument."));
            }
            let path = local_path(cwd, path)?;
            if verb == "create" {
                Operation::Create {
                    path,
                    content: content.to_owned(),
                }
            } else {
                Operation::Write {
                    path,
                    content: content.to_owned(),
                }
            }
        }
        ("fs", "edit") => {
            if args.len() != 3 {
                return Err(Error::type_error(
                    "Use /fs edit PATH OLD NEW; quote each argument.",
                ));
            }
            Operation::Edit {
                path: local_path(cwd, &args[0])?,
                old: args[1].clone(),
                new: args[2].clone(),
            }
        }
        ("fs", "delete") => {
            let path = args
                .first()
                .ok_or_else(|| Error::type_error("Use /fs delete PATH [--recursive]."))?;
            let recursive = args.iter().any(|arg| arg == "--recursive");
            if args.len() > 1 + usize::from(recursive) {
                return Err(Error::type_error("Use /fs delete PATH [--recursive]."));
            }
            Operation::Delete {
                path: local_path(cwd, path)?,
                recursive,
            }
        }
        ("fs", "copy" | "move") => {
            let source = args
                .first()
                .ok_or_else(|| Error::type_error("Use /fs copy|move SOURCE DESTINATION."))?;
            let dest = args
                .get(1)
                .ok_or_else(|| Error::type_error("Use /fs copy|move SOURCE DESTINATION."))?;
            if args.len() != 2 {
                return Err(Error::type_error(
                    "Use /fs copy|move SOURCE DESTINATION; quote paths with spaces.",
                ));
            }
            let source = source_path(cwd, source)?;
            let target = destination_for(&source, local_path(cwd, dest)?);
            if verb == "copy" {
                if !source.is_dir() {
                    Operation::CopyFile { source, target }
                } else {
                    Operation::Copy(local_copy::Request::directory_paths(source, target)?)
                }
            } else {
                Operation::Move { source, target }
            }
        }
        _ => {
            return Err(Error::type_error(
                "Use /git init|status|worktree add; or /fs read|create|write|edit|delete|mkdir|copy|move.",
            ));
        }
    };
    Ok(Some(Request {
        operations: vec![operation],
        elevated,
    }))
}

impl Request {
    pub(super) fn parse(cwd: &Path, text: &str) -> Result<Option<Self>, Error> {
        if text.starts_with("!sudo ") {
            return explicit(cwd, &text[1..]);
        }
        if text.starts_with(['/', '!']) {
            return explicit(cwd, text);
        }
        let lower = text.to_ascii_lowercase();
        if lower.starts_with("how ")
            || lower.starts_with("what ")
            || lower.starts_with("why ")
            || lower.starts_with("explain ")
        {
            return Ok(None);
        }
        if lower.starts_with("git ") || lower.starts_with("sudo ") || lower.starts_with("elevate ")
        {
            return explicit(cwd, text);
        }
        if lower.starts_with("run as administrator ") || lower.starts_with("run elevated ") {
            let words = words(text);
            let command = if lower.starts_with("run as administrator ") {
                &words[3..]
            } else {
                &words[2..]
            };
            elevation::validate(command)?;
            return Ok(Some(Self {
                operations: vec![Operation::Elevated(command.to_vec())],
                elevated: false,
            }));
        }
        let copy = natural_copy(cwd, text)?;
        let init = lower.contains("git init")
            || lower.contains("init git")
            || lower.contains("init the git")
            || lower.contains("init the repo")
            || lower.contains("initialize the git")
            || lower.contains("initialize git")
            || lower.contains("initialize the repo")
            || lower.contains("initialize repository");
        let worktree = lower.contains("worktree")
            && (lower.contains("create")
                || lower.contains("facilitate")
                || lower.contains("set up")
                || lower.contains("add")
                || lower.contains("branch"));
        if !init && !worktree && copy.is_none() {
            return Ok(None);
        }
        let root = if let Some((_, ref target)) = copy {
            target.clone()
        } else {
            natural_root(cwd, text)?
        };
        let mut operations = Vec::new();
        if let Some((mut copy, _)) = copy {
            if (init || worktree)
                && let Operation::Copy(request) = &mut copy
            {
                request.for_setup();
            }
            operations.push(copy);
        }
        if init {
            operations.push(Operation::GitInit(root.clone()));
        }
        if worktree {
            let name = natural_name(text);
            operations.push(worktree_at(&root, &name)?);
        }
        if operations.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            operations,
            elevated: false,
        }))
    }

    pub(super) fn read_only(&self) -> bool {
        self.operations.iter().all(|operation| {
            matches!(
                operation,
                Operation::GitStatus(_) | Operation::Worktrees(_) | Operation::Read(_)
            )
        }) && !self.elevated
    }

    pub(super) fn outside_read(&self, cwd: &Path) -> Result<bool, Error> {
        let cwd = paths::absolute(cwd)?;
        Ok(self
            .operations
            .iter()
            .any(|operation| matches!(operation, Operation::Read(path) if !path.starts_with(&cwd))))
    }

    pub(super) fn description(&self) -> String {
        let mut lines =
            vec!["Local workspace actions (no remote, push, or publication):".to_owned()];
        if self.elevated {
            lines.push("OS elevation requested: Windows UAC or Linux/macOS sudo; Roster policy and protected paths still apply.".to_owned());
        }
        for operation in &self.operations {
            lines.push(match operation {
                Operation::Copy(copy) => copy.description(),
                Operation::Move { source, target } => format!("Move {} to {} (no overwrite; cross-device moves verify the copy first).", source.display(), target.display()),
                Operation::Mkdir(path) => format!("Create directory {}.", path.display()),
                Operation::GitInit(root) => format!("Initialize Git in {} (main branch if new; existing history is preserved).", root.display()),
                Operation::GitStatus(root) => format!("Read Git status in {}.", root.display()),
                Operation::Worktree { root, branch, path } => format!("Create worktree {} from {} (branch {}). An occupied default path is preserved and a numbered alternative is used. An empty baseline commit is created only if HEAD is missing; no untracked files are staged.", path.display(), root.display(), branch),
                Operation::Worktrees(root) => format!("List Git worktrees in {}.", root.display()),
                Operation::Read(path) => format!("Read file {}.", path.display()),
                Operation::CopyFile { source, target } => format!("Copy file {} to {} without overwrite.", source.display(), target.display()),
                Operation::Create { path, .. } => format!("Create file {} without overwriting an existing file.", path.display()),
                Operation::Write { path, .. } => format!("Write file {} (may overwrite).", path.display()),
                Operation::Edit { path, .. } => format!("Edit file {} with an exact unique replacement.", path.display()),
                Operation::Delete { path, recursive } => format!("Delete {}{}; protected paths and broad roots are refused.", path.display(), if *recursive { " recursively" } else { "" }),
                Operation::Elevated(command) => format!("Run with OS elevation (Windows UAC / sudo): {}. No automatic approval; protected paths and publishing remain refused.", command.join(" ")),
            });
        }
        lines.join("\n")
    }

    pub(super) fn permission_key(&self) -> String {
        let operations = self
            .operations
            .iter()
            .map(|operation| {
                let mut value = operation.value();
                if let Value::Object(entries) = &mut value {
                    entries.retain(|(key, _)| {
                        !matches!(
                            key.to_utf8().ok().as_deref(),
                            Some("content" | "old" | "new")
                        )
                    });
                }
                value
            })
            .collect();
        Value::object(vec![
            ("kind", Value::string("workspace")),
            ("elevated", Value::Boolean(self.elevated)),
            ("operations", Value::Array(operations)),
        ])
        .json()
    }

    pub(super) fn permission_actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();
        for operation in &self.operations {
            match operation {
                Operation::Copy(request) => {
                    actions.push(Action::path(Kind::Read, request.source()));
                    actions.push(Action::path(Kind::Write, request.target()));
                }
                Operation::Move { source, target } => {
                    actions.push(Action::path(Kind::Read, source));
                    actions.push(Action::path(Kind::Write, target));
                    actions.push(Action::path(Kind::Delete, source));
                }
                Operation::Mkdir(path)
                | Operation::Create { path, .. }
                | Operation::Write { path, .. }
                | Operation::Edit { path, .. } => actions.push(Action::path(Kind::Write, path)),
                Operation::Delete { path, .. } => actions.push(Action::path(Kind::Delete, path)),
                Operation::Read(path) => actions.push(Action::path(Kind::Read, path)),
                Operation::CopyFile { source, target } => {
                    actions.push(Action::path(Kind::Read, source));
                    actions.push(Action::path(Kind::Write, target));
                }
                Operation::GitInit(_) => actions.push(Action::new(Kind::Git, "init")),
                Operation::GitStatus(_) => actions.push(Action::new(Kind::Git, "status")),
                Operation::Worktrees(_) => actions.push(Action::new(Kind::Git, "worktrees")),
                Operation::Worktree { .. } => actions.push(Action::new(Kind::Git, "worktree add")),
                Operation::Elevated(command) => {
                    let mut action = Action::new(Kind::Shell, command.join(" "));
                    action.elevated = true;
                    actions.push(action);
                }
            }
        }
        if self.elevated {
            for action in &mut actions {
                action.elevated = true;
            }
        }
        actions
    }

    pub(super) fn from_tool(cwd: &Path, args: ToolArgs) -> Result<Self, Error> {
        let source = args.source.as_str();
        let destination = args.destination.as_str();
        let branch = args.branch.as_str();
        let content = args.content.as_str();
        let old = args.old.as_str();
        let new = args.new.as_str();
        let recursive = args.recursive;
        let elevated = args.elevated;
        let op = match args.operation.as_str() {
            "git_init" => Operation::GitInit(if source.is_empty() {
                cwd.to_path_buf()
            } else {
                local_path(cwd, source)?
            }),
            "git_status" => Operation::GitStatus(if source.is_empty() {
                cwd.to_path_buf()
            } else {
                source_path(cwd, source)?
            }),
            "git_worktree_add" => {
                let root = if source.is_empty() {
                    cwd.to_path_buf()
                } else {
                    source_path(cwd, source)?
                };
                let name = if destination.is_empty() {
                    "next-ask"
                } else {
                    destination
                };
                if path_like(name) {
                    let basename = Path::new(name)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("next-ask");
                    worktree(
                        &root,
                        basename,
                        (!branch.is_empty()).then_some(branch),
                        Some(name),
                    )?
                } else {
                    worktree(&root, name, (!branch.is_empty()).then_some(branch), None)?
                }
            }
            "mkdir" => Operation::Mkdir(local_path(
                cwd,
                if source.is_empty() {
                    destination
                } else {
                    source
                },
            )?),
            "read" => Operation::Read(local_path(cwd, source)?),
            "create" => Operation::Create {
                path: local_path(cwd, source)?,
                content: content.to_owned(),
            },
            "write" => Operation::Write {
                path: local_path(cwd, source)?,
                content: content.to_owned(),
            },
            "edit" => Operation::Edit {
                path: local_path(cwd, source)?,
                old: old.to_owned(),
                new: new.to_owned(),
            },
            "delete" => Operation::Delete {
                path: local_path(cwd, source)?,
                recursive,
            },
            "copy" => {
                let source = source_path(cwd, source)?;
                let target = destination_for(&source, local_path(cwd, destination)?);
                if !source.is_dir() {
                    Operation::CopyFile { source, target }
                } else {
                    Operation::Copy(local_copy::Request::directory_paths(source, target)?)
                }
            }
            "move" => {
                let source = source_path(cwd, source)?;
                let target = destination_for(&source, local_path(cwd, destination)?);
                Operation::Move { source, target }
            }
            _ => {
                return Err(Error::type_error(
                    "Use workspace_action operation git_init, git_status, git_worktree_add, read, create, write, edit, delete, mkdir, copy or move.",
                ));
            }
        };
        Ok(Self {
            operations: vec![op],
            elevated,
        })
    }

    pub(super) fn execute(&self, token: &CancellationToken) -> Result<String, Error> {
        if self.elevated {
            token.check()?;
            let executable =
                std::env::current_exe().map_err(|e| Error::new("ElevationError", e.to_string()))?;
            return elevation::run(
                &executable,
                &["--workspace-elevated".to_owned(), self.encode()?],
                token,
            );
        }
        self.execute_inner(token)
    }

    pub(super) fn execute_with_context(
        &self,
        token: &CancellationToken,
    ) -> Result<WorkspaceResult, Error> {
        let mut output = self.execute(token)?;
        let mut context = None;
        for operation in &self.operations {
            match operation {
                Operation::Copy(request) if request.target().join(".git").exists() => {
                    context = Some(WorkspaceContext {
                        repository: request.target().to_path_buf(),
                        requested_worktree: None,
                        worktree: None,
                        branch: None,
                    });
                }
                Operation::GitInit(root) => {
                    context = Some(WorkspaceContext {
                        repository: root.clone(),
                        requested_worktree: None,
                        worktree: None,
                        branch: None,
                    });
                }
                Operation::Worktree { root, branch, path } => {
                    let mut selected = WorkspaceContext {
                        repository: root.clone(),
                        requested_worktree: Some(path.clone()),
                        worktree: None,
                        branch: Some(branch.clone()),
                    };
                    match registered_worktrees(root) {
                        Ok(entries) => {
                            let mut verification_error = None;
                            let candidates = entries
                                .iter()
                                .filter(|(entry, found)| {
                                    found.as_deref() == Some(branch.as_str())
                                        && !same_git_path(root, entry, root)
                                })
                                .map(|(entry, _)| registered_path(root, entry))
                                .filter_map(|candidate| {
                                    if !candidate.join(".git").exists() {
                                        return None;
                                    }
                                    match git_success(
                                        &candidate,
                                        &["rev-parse", "--is-inside-work-tree"],
                                    ) {
                                        Ok(true) => Some(candidate),
                                        Ok(false) => None,
                                        Err(error) => {
                                            verification_error = Some(error);
                                            None
                                        }
                                    }
                                })
                                .collect::<Vec<_>>();
                            selected.worktree = candidates
                                .iter()
                                .find(|candidate| {
                                    same_git_path(root, &candidate.display().to_string(), path)
                                })
                                .or_else(|| {
                                    candidates
                                        .iter()
                                        .find(|candidate| within_root(root, candidate))
                                })
                                .cloned();
                            if selected.worktree.is_none() {
                                let detail = verification_error.map_or_else(
                                    || "Git did not verify a live registration for the selected branch".to_owned(),
                                    |error| error.message,
                                );
                                output.push_str(&format!(
                                    "Session workspace warning: {detail}; inspect /session and /worktrees before continuing.\n",
                                ));
                            }
                        }
                        Err(error) => {
                            output.push_str(&format!(
                                "Session workspace warning: {}. Inspect /session and /worktrees before continuing.\n",
                                error.message
                            ));
                        }
                    }
                    context = Some(selected);
                }
                _ => {}
            }
        }
        Ok(WorkspaceResult { output, context })
    }

    pub(super) fn read_target(&self) -> Option<&Path> {
        if self.operations.len() == 1
            && let Some(Operation::Read(path)) = self.operations.first()
        {
            return Some(path);
        }
        None
    }

    fn execute_inner(&self, token: &CancellationToken) -> Result<String, Error> {
        let mut output = Vec::new();
        let mut setup_copy = None;
        for operation in &self.operations {
            token.check()?;
            if let Operation::Copy(request) = operation {
                setup_copy = request
                    .setup_source()
                    .map(|source| (source, request.target()));
            }
            let copy_source = match operation {
                Operation::Worktree { root, .. } => setup_copy
                    .filter(|(_, target)| *target == root.as_path())
                    .map(|(source, _)| source),
                _ => None,
            };
            let result = if let Some(source) = copy_source {
                operation.execute_with_source(token, Some(source))?
            } else {
                operation.execute(token)?
            };
            output.push(result.trim_end_matches(['\r', '\n']).to_owned());
        }
        Ok(format!("{}\n", output.join("\n")))
    }

    fn encode(&self) -> Result<String, Error> {
        let mut operations = Vec::new();
        for operation in &self.operations {
            operations.push(operation.value());
        }
        let raw = Value::Array(operations).json();
        if raw.len() > 12_000 {
            return Err(Error::type_error(
                "Elevated file content exceeds 12 KiB; use a normal coding seat for larger edits.",
            ));
        }
        Ok(base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            raw.as_bytes(),
        ))
    }

    pub(super) fn from_encoded(encoded: &str) -> Result<Self, Error> {
        if encoded.len() > 16_000 {
            return Err(Error::type_error(
                "Elevated operation payload is too large.",
            ));
        }
        let bytes =
            base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, encoded)
                .map_err(|_| Error::type_error("Invalid elevated operation payload."))?;
        let text = String::from_utf8(bytes)
            .map_err(|_| Error::type_error("Invalid elevated operation encoding."))?;
        let value = crate::json::parse(&Text::from(text.as_str()))?;
        let Value::Array(items) = value else {
            return Err(Error::type_error("Invalid elevated operation list."));
        };
        if items.is_empty() || items.len() > 8 {
            return Err(Error::type_error(
                "Elevated operation list must contain 1-8 actions.",
            ));
        }
        let operations = items
            .iter()
            .map(Operation::from_value)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            operations,
            elevated: false,
        })
    }
}

pub fn run_elevated_workspace(encoded: &str) -> Result<String, Error> {
    Request::from_encoded(encoded)?
        .execute_inner(&crate::cancel::CancellationSource::default().token())
}

fn worktree_at(root: &Path, name: &str) -> Result<Operation, Error> {
    worktree(root, name, None, None)
}

fn git(root: &Path, args: &[&str]) -> Result<Output, Error> {
    let mut command = if cfg!(windows)
        && let Some((distro, path)) = wsl_parts(root)
    {
        let mut command = Command::new("wsl.exe");
        command.args([
            "-d",
            &distro,
            "--",
            "git",
            "--no-optional-locks",
            "-C",
            &format!("/{}", path.replace('\\', "/")),
        ]);
        command
    } else {
        let mut command =
            Command::new(std::env::var_os("ROSTER_GIT").unwrap_or_else(|| "git".into()));
        command
            .args([
                "--no-optional-locks",
                "-c",
                "safe.directory=*",
                "-c",
                "core.filemode=false",
                "-C",
            ])
            .arg(root);
        command
    };
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .map_err(|e| secure::io_error("Run Git", root, e))
}

fn wsl_parts(root: &Path) -> Option<(String, String)> {
    let raw = root.to_str()?;
    let mut parts = raw.splitn(5, '\\');
    if !parts.next()?.is_empty() || !parts.next()?.is_empty() {
        return None;
    }
    let host = parts.next()?;
    if !host.eq_ignore_ascii_case("wsl.localhost") && !host.eq_ignore_ascii_case("wsl$") {
        return None;
    }
    Some((parts.next()?.to_owned(), parts.next()?.to_owned()))
}

fn git_argument(root: &Path, path: &Path) -> String {
    if cfg!(windows) && wsl_parts(root).is_some() {
        if let Some(translated) =
            crate::attachments::translate_cross_os_path(&path.to_string_lossy())
        {
            return translated;
        }
    }
    path.to_string_lossy().into_owned()
}

fn successful_git(root: &Path, args: &[&str]) -> Result<String, Error> {
    let out = git(root, args)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(Error::new(
            "GitError",
            format!(
                "git {} failed in {} ({}): {detail}",
                args.join(" "),
                root.display(),
                out.status
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn git_success(root: &Path, args: &[&str]) -> Result<bool, Error> {
    Ok(git(root, args)?.status.success())
}

fn registered_worktrees(root: &Path) -> Result<Vec<(String, Option<String>)>, Error> {
    let output = successful_git(root, &["worktree", "list", "--porcelain", "-z"])?;
    let mut entries = Vec::new();
    let mut current = None;
    for field in output.split('\0') {
        if let Some(path) = field.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some((path.to_owned(), None));
        } else if let Some(branch) = field.strip_prefix("branch refs/heads/")
            && let Some((_, current_branch)) = current.as_mut()
        {
            *current_branch = Some(branch.to_owned());
        } else if field == "detached"
            && let Some((_, branch)) = current.as_mut()
        {
            *branch = None;
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    Ok(entries)
}

fn normalized_git_path(value: &str) -> String {
    let value = value.trim_matches('"').replace('\\', "/");
    let value = value.trim_end_matches('/');
    if cfg!(windows) {
        value.to_ascii_lowercase()
    } else {
        value.to_owned()
    }
}

fn wsl_git_path(path: &str) -> Option<(&str, String)> {
    path.strip_prefix("//wsl.localhost/")
        .or_else(|| path.strip_prefix("//wsl$/"))
        .and_then(|path| path.split_once('/'))
        .map(|(distro, rest)| (distro, format!("/{rest}")))
}

fn same_git_path(root: &Path, registered: &str, target: &Path) -> bool {
    let registered = normalized_git_path(registered);
    let target = normalized_git_path(&git_argument(root, target));
    if registered == target {
        return true;
    }
    if cfg!(windows) {
        if let (
            Some((registered_distro, registered_suffix)),
            Some((target_distro, target_suffix)),
        ) = (wsl_git_path(&registered), wsl_git_path(&target))
        {
            return registered_distro == target_distro && registered_suffix == target_suffix;
        }
        if let Some((_, suffix)) = wsl_git_path(&registered)
            && target.starts_with('/')
            && !target.starts_with("//")
        {
            return suffix == target;
        }
        if let Some((_, suffix)) = wsl_git_path(&target)
            && registered.starts_with('/')
            && !registered.starts_with("//")
        {
            return suffix == registered;
        }
    }
    false
}

fn registered_path(root: &Path, registered: &str) -> PathBuf {
    let registered = registered.trim_matches('"');
    if cfg!(windows)
        && let Some((distro, _)) = wsl_parts(root)
        && registered.starts_with('/')
        && !registered.starts_with("//")
    {
        return PathBuf::from(format!(
            r"\\wsl.localhost\{}\{}",
            distro,
            registered.trim_start_matches('/').replace('/', "\\")
        ));
    }
    if cfg!(windows) {
        PathBuf::from(registered.replace('/', "\\"))
    } else {
        PathBuf::from(registered)
    }
}

fn within_root(root: &Path, path: &Path) -> bool {
    let normalize = |path: &Path| {
        let normalized = path.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            normalized.to_ascii_lowercase()
        } else {
            normalized
        }
    };
    let root = normalize(root);
    let path = normalize(path);
    path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
}

fn managed_worktree_path(root: &Path, branch: &str, path: &Path) -> bool {
    let name = branch.rsplit('/').next().unwrap_or(branch);
    path.parent() == Some(root.join(".worktrees").as_path())
        && path
            .file_name()
            .is_some_and(|file| file.eq_ignore_ascii_case(name))
}

fn copied_registration_id(
    root: &Path,
    branch: &str,
    registered: &str,
    token: &CancellationToken,
) -> Result<Option<String>, Error> {
    let directory = root.join(".git").join("worktrees");
    secure::check_components(&directory)?;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(secure::io_error(
                "Read copied Git registrations",
                &directory,
                error,
            ));
        }
    };
    let mut matching = Vec::new();
    let mut count = 0;
    for entry in entries {
        token.check()?;
        count += 1;
        if count > 256 {
            return Err(Error::type_error(
                "Copied Git worktree registrations exceed 256 entries; inspect before recovery.",
            ));
        }
        let entry = entry
            .map_err(|error| secure::io_error("Read copied Git registration", &directory, error))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| secure::io_error("Inspect copied Git registration", &path, error))?;
        if !metadata.is_dir() || secure::linked(&metadata) {
            continue;
        }
        let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !local_copy::valid_registration_id(&id) {
            continue;
        }
        let head = path.join("HEAD");
        let Some(head) = secure::read(&head, 16 * 1024)? else {
            continue;
        };
        let head = String::from_utf8(head.bytes).map_err(|_| {
            Error::type_error("Copied Git worktree registration HEAD must be UTF-8.")
        })?;
        if head.trim() != format!("ref: refs/heads/{branch}") {
            continue;
        }
        let gitdir = path.join("gitdir");
        let Some(gitdir) = secure::read(&gitdir, 16 * 1024)? else {
            continue;
        };
        let gitdir = String::from_utf8(gitdir.bytes).map_err(|_| {
            Error::type_error("Copied Git worktree registration gitdir must be UTF-8.")
        })?;
        let gitdir = gitdir.trim_end_matches(['\r', '\n']);
        if gitdir.is_empty() || gitdir.chars().any(char::is_control) {
            return Err(Error::type_error(
                "Copied Git worktree registration has an invalid gitdir.",
            ));
        }
        let gitdir = Path::new(gitdir);
        if !gitdir
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".git"))
        {
            continue;
        }
        if let Some(worktree) = gitdir.parent()
            && same_git_path(root, registered, worktree)
        {
            matching.push(id);
        }
    }
    if matching.len() > 1 {
        return Err(Error::type_error(
            "Multiple copied Git registrations claim the requested branch; inspect them before recovery.",
        ));
    }
    Ok(matching.pop())
}

fn quarantine_copied_registration(root: &Path, id: &str) -> Result<PathBuf, Error> {
    if !local_copy::valid_registration_id(id) {
        return Err(Error::type_error(
            "Copied Git worktree registration has an invalid identifier.",
        ));
    }
    let source = root.join(".git").join("worktrees").join(id);
    let parent = root
        .join(".git")
        .join("roster-quarantine")
        .join("worktrees");
    secure::check_components(&parent)?;
    crate::state::files::create_private_directories(&parent)?;
    let target = parent.join(format!("{id}-{}", crate::state::files::nonce()?));
    match fs::symlink_metadata(&target) {
        Ok(_) => {
            return Err(Error::type_error(
                "Quarantine destination already exists; inspect it before retrying.",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(secure::io_error(
                "Inspect Git registration quarantine",
                &target,
                error,
            ));
        }
    }
    fs::rename(&source, &target)
        .map_err(|error| secure::io_error("Quarantine copied Git registration", &source, error))?;
    Ok(target)
}

fn available_worktree_path(path: &Path) -> Result<PathBuf, Error> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::type_error("Worktree path requires a name."))?;
    for index in 2..=100 {
        let candidate = path.with_file_name(format!("{name}-{index}"));
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(error) => {
                return Err(secure::io_error(
                    "Inspect worktree destination",
                    &candidate,
                    error,
                ));
            }
        }
    }
    Err(Error::type_error(format!(
        "Worktree destinations {}-2 through {}-100 already exist; choose a new path explicitly.",
        path.display(),
        path.display()
    )))
}

fn protected_path(path: &Path) -> bool {
    path.components().any(|part| matches!(part, std::path::Component::Normal(name) if [".git", ".roster", "vendor"].iter().any(|blocked| name.eq_ignore_ascii_case(blocked)))) ||
        crate::shell::permissions::policy::workflow_path(path) ||
        path.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name == ".env" || name.starts_with(".env.") || name == "agent-policy.yml" || name.ends_with(".pem") || name.ends_with(".key") || name.ends_with(".pfx")
        })
}

fn protected_read_path(path: &Path) -> bool {
    path.components().any(|part| matches!(part, std::path::Component::Normal(name) if [".git", ".roster"].iter().any(|blocked| name.eq_ignore_ascii_case(blocked)))) ||
        path.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            name == ".env" || (name.starts_with(".env.") && name != ".env.example") || name.ends_with(".pem") || name.ends_with(".key") || name.ends_with(".pfx") || name.contains("firebase-adminsdk")
        })
}

fn safe_target(path: &Path) -> Result<(), Error> {
    if path.parent().is_none()
        || protected_path(path)
        || path.components().count() <= 1
        || broad_path(path)
    {
        return Err(Error::type_error(
            "Refusing a root, drive, Git metadata or protected destination.",
        ));
    }
    secure::check_components(path)
}

fn broad_path(path: &Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if matches!(
        normalized.as_str(),
        "/" | "/home"
            | "/users"
            | "/tmp"
            | "/var"
            | "/usr"
            | "/opt"
            | "/etc"
            | "/bin"
            | "/sbin"
            | "/dev"
            | "/proc"
            | "/sys"
            | "/run"
            | "/root"
            | "/mnt"
            | "/volumes"
            | "c:/windows"
            | "c:/program files"
            | "c:/program files (x86)"
            | "c:/users"
    ) {
        return true;
    }
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        && Path::new(&home) == path
    {
        return true;
    }
    if let Some(name) = path.file_name().and_then(|name| name.to_str())
        && matches!(
            name.to_ascii_lowercase().as_str(),
            "oss" | "repos" | "workspace" | "workspaces"
        )
        && path.parent().is_some_and(|parent| {
            parent.parent().is_none()
                || parent
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.eq_ignore_ascii_case("home") || name.eq_ignore_ascii_case("users")
                    })
        })
    {
        return true;
    }
    false
}

fn safe_source(path: &Path) -> Result<(), Error> {
    safe_target(path)?;
    if !path.exists() {
        return Err(Error::new(
            "PathNotFound",
            format!("Source does not exist: {}", path.display()),
        ));
    }
    let meta =
        fs::symlink_metadata(path).map_err(|e| secure::io_error("Inspect source", path, e))?;
    if secure::linked(&meta) || !(meta.is_dir() || meta.is_file()) {
        return Err(Error::type_error(
            "Refusing a linked or unsupported source.",
        ));
    }
    if let Ok(current) = std::env::current_dir()
        && paths::absolute(path)? == paths::absolute(&current)?
    {
        return Err(Error::type_error(
            "Refusing to move the active working directory.",
        ));
    }
    Ok(())
}

fn read_source(path: &Path) -> Result<String, Error> {
    if protected_read_path(path) || path.components().count() <= 1 {
        return Err(Error::type_error("Refusing a protected file or root."));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(Error::type_error(format!(
                "Read target is a directory: {}. Use list_dir (or /fs read on a file) instead.",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(secure::io_error("Inspect read target", path, error)),
    }
    let snapshot = secure::read(path, 512 * 1024)?.ok_or_else(|| {
        Error::new(
            "PathNotFound",
            format!("File does not exist: {}", path.display()),
        )
    })?;
    if paths::file_information(path)?.links != 1 {
        return Err(Error::type_error(
            "Refusing to edit or copy a hard-linked file.",
        ));
    }
    let size = snapshot.bytes.len();
    match String::from_utf8(snapshot.bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let bytes = error.as_bytes();
            let preview = &bytes[..bytes.len().min(4096)];
            Ok(format!(
                "Binary file {} ({} bytes; {} preview bytes): {}",
                path.display(),
                size,
                preview.len(),
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, preview)
            ))
        }
    }
}

fn write_content(path: &Path, content: &str, create: bool) -> Result<String, Error> {
    safe_target(path)?;
    if content.len() > 512 * 1024 || content.contains('\0') {
        return Err(Error::type_error(
            "File content must be UTF-8 without NUL and at most 512 KiB.",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::type_error("File needs a parent directory."))?;
    fs::create_dir_all(parent).map_err(|e| secure::io_error("Create file parent", parent, e))?;
    if create {
        secure::write_exclusive(path, content.as_bytes())?;
        return Ok(format!(
            "Created {} ({} bytes).",
            path.display(),
            content.len()
        ));
    }
    if path.exists() {
        let metadata =
            fs::symlink_metadata(path).map_err(|e| secure::io_error("Inspect file", path, e))?;
        if secure::linked(&metadata)
            || !metadata.is_file()
            || paths::file_information(path)?.links != 1
        {
            return Err(Error::type_error("Refusing a linked or non-file target."));
        }
    }
    let temporary = parent.join(format!(
        ".roster-write-{}.tmp",
        crate::state::files::nonce()?
    ));
    let result = (|| -> Result<(), Error> {
        secure::write_exclusive(&temporary, content.as_bytes())?;
        if path.exists() {
            fs::set_permissions(
                &temporary,
                fs::metadata(path)
                    .map_err(|e| secure::io_error("Inspect permissions", path, e))?
                    .permissions(),
            )
            .map_err(|e| secure::io_error("Preserve permissions", &temporary, e))?;
        }
        fs::rename(&temporary, path).map_err(|e| secure::io_error("Replace file", path, e))?;
        Ok(())
    })();
    if result.is_err() && temporary.exists() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    Ok(format!(
        "Wrote {} ({} bytes).",
        path.display(),
        content.len()
    ))
}

fn edit_content(path: &Path, old: &str, new: &str) -> Result<String, Error> {
    safe_target(path)?;
    if old.is_empty() || old.len() > 512 * 1024 || new.len() > 512 * 1024 {
        return Err(Error::type_error(
            "An edit requires a nonempty old value and bounded replacement.",
        ));
    }
    let snapshot = secure::read(path, 512 * 1024)?.ok_or_else(|| {
        Error::new(
            "PathNotFound",
            format!("File does not exist: {}", path.display()),
        )
    })?;
    if paths::file_information(path)?.links != 1 {
        return Err(Error::type_error("Refusing a hard-linked edit target."));
    }
    let content = String::from_utf8(snapshot.bytes.clone())
        .map_err(|_| Error::type_error("Edit target must be UTF-8."))?;
    let (old, new) = if content.contains("\r\n") && !old.contains("\r\n") {
        (
            old.replace('\n', "\r\n"),
            new.replace("\r\n", "\n").replace('\n', "\r\n"),
        )
    } else {
        (old.to_owned(), new.to_owned())
    };
    if content.matches(&old).count() != 1 {
        return Err(Error::type_error(
            "Edit old value must occur exactly once; inspect the file and retry.",
        ));
    }
    let updated = content.replacen(&old, &new, 1);
    if !secure::unchanged(path, &snapshot, 512 * 1024)? {
        return Err(Error::type_error(
            "File changed while editing; inspect it and retry.",
        ));
    }
    write_content(path, &updated, false)
}

fn delete_path(path: &Path, recursive: bool) -> Result<String, Error> {
    safe_target(path)?;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| secure::io_error("Inspect delete target", path, e))?;
    if secure::linked(&meta) {
        return Err(Error::type_error("Refusing to delete a linked target."));
    }
    if let Ok(current) = std::env::current_dir()
        && paths::absolute(path)? == paths::absolute(&current)?
    {
        return Err(Error::type_error(
            "Refusing to delete the active working directory.",
        ));
    }
    if meta.is_dir() {
        if !recursive {
            return Err(Error::type_error(
                "Deleting a directory requires --recursive.",
            ));
        }
        if path.join(".git").exists() {
            return Err(Error::type_error(
                "Refusing recursive deletion of a Git repository root.",
            ));
        }
        let mut stack = vec![path.to_path_buf()];
        let mut seen = 0;
        while let Some(directory) = stack.pop() {
            for entry in fs::read_dir(&directory)
                .map_err(|e| secure::io_error("Inspect delete directory", &directory, e))?
            {
                let entry =
                    entry.map_err(|e| secure::io_error("Inspect delete entry", &directory, e))?;
                let entry_path = entry.path();
                if protected_path(&entry_path) {
                    return Err(Error::type_error(format!(
                        "Refusing recursive deletion containing protected path {}.",
                        entry_path.display()
                    )));
                }
                let metadata = fs::symlink_metadata(&entry_path)
                    .map_err(|e| secure::io_error("Inspect delete entry", &entry_path, e))?;
                if secure::linked(&metadata) {
                    return Err(Error::type_error(
                        "Refusing recursive deletion containing a link.",
                    ));
                }
                if metadata.is_dir() {
                    seen += 1;
                    if seen > 100_000 {
                        return Err(Error::type_error(
                            "Delete scope exceeds 100000 directories.",
                        ));
                    }
                    stack.push(entry_path);
                }
            }
        }
        fs::remove_dir_all(path).map_err(|e| secure::io_error("Delete directory", path, e))?;
    } else if meta.is_file() {
        if paths::file_information(path)?.links != 1 {
            return Err(Error::type_error("Refusing to delete a hard-linked file."));
        }
        fs::remove_file(path).map_err(|e| secure::io_error("Delete file", path, e))?;
    } else {
        return Err(Error::type_error(
            "Refusing to delete an unsupported target.",
        ));
    }
    Ok(format!("Deleted {}.", path.display()))
}

fn move_file(source: &Path, target: &Path, token: &CancellationToken) -> Result<(), Error> {
    let parent = target
        .parent()
        .ok_or_else(|| Error::type_error("Destination needs a parent."))?;
    fs::create_dir_all(parent)
        .map_err(|e| secure::io_error("Create destination parent", parent, e))?;
    let size = fs::symlink_metadata(source)
        .map_err(|e| secure::io_error("Inspect source", source, e))?
        .len();
    let mut buffer = vec![0; 128 * 1024];
    local_copy::copy_verified(source, target, size, &mut buffer, token)
}

fn move_path(source: &Path, target: &Path, token: &CancellationToken) -> Result<String, Error> {
    safe_source(source)?;
    safe_target(target)?;
    if target.exists() {
        return Err(Error::type_error(
            "Destination already exists; nothing was moved or overwritten.",
        ));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| secure::io_error("Create move parent", parent, e))?;
    }
    match fs::rename(source, target) {
        Ok(()) => {
            return Ok(format!(
                "Moved {} to {}.",
                source.display(),
                target.display()
            ));
        }
        Err(error) if is_cross_device(&error) => {}
        Err(error) => return Err(secure::io_error("Move source", source, error)),
    }
    if source.is_dir() {
        local_copy::Request::directory_paths(source.to_path_buf(), target.to_path_buf())?
            .execute(false, token)?;
    } else {
        move_file(source, target, token)?;
    }
    let removed = if source.is_dir() {
        fs::remove_dir_all(source)
    } else {
        fs::remove_file(source)
    };
    if let Err(error) = removed {
        return Err(Error::new(
            "MovePartial",
            format!(
                "Copy verified at {}; source {} was not removed: {error}",
                target.display(),
                source.display()
            ),
        ));
    }
    Ok(format!(
        "Moved and verified {} to {}.",
        source.display(),
        target.display()
    ))
}

fn is_cross_device(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    #[cfg(windows)]
    {
        error.raw_os_error() == Some(17)
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(18)
    }
}

impl Operation {
    fn value(&self) -> Value {
        let path = |path: &Path| Value::string(&path.to_string_lossy());
        match self {
            Self::Copy(request) => Value::object(vec![
                ("op", Value::string("copy")),
                ("source", path(request.source())),
                ("target", path(request.target())),
            ]),
            Self::Move { source, target } => Value::object(vec![
                ("op", Value::string("move")),
                ("source", path(source)),
                ("target", path(target)),
            ]),
            Self::Mkdir(target) => Value::object(vec![
                ("op", Value::string("mkdir")),
                ("target", path(target)),
            ]),
            Self::GitInit(target) => Value::object(vec![
                ("op", Value::string("git_init")),
                ("target", path(target)),
            ]),
            Self::GitStatus(target) => Value::object(vec![
                ("op", Value::string("git_status")),
                ("target", path(target)),
            ]),
            Self::Worktrees(target) => Value::object(vec![
                ("op", Value::string("git_worktrees")),
                ("target", path(target)),
            ]),
            Self::Worktree {
                root,
                branch,
                path: target,
            } => Value::object(vec![
                ("op", Value::string("git_worktree_add")),
                ("source", path(root)),
                ("branch", Value::string(branch)),
                ("target", path(target)),
            ]),
            Self::Read(target) => Value::object(vec![
                ("op", Value::string("read")),
                ("target", path(target)),
            ]),
            Self::CopyFile { source, target } => Value::object(vec![
                ("op", Value::string("copy_file")),
                ("source", path(source)),
                ("target", path(target)),
            ]),
            Self::Create {
                path: target,
                content,
            } => Value::object(vec![
                ("op", Value::string("create")),
                ("target", path(target)),
                ("content", Value::string(content)),
            ]),
            Self::Write {
                path: target,
                content,
            } => Value::object(vec![
                ("op", Value::string("write")),
                ("target", path(target)),
                ("content", Value::string(content)),
            ]),
            Self::Edit {
                path: target,
                old,
                new,
            } => Value::object(vec![
                ("op", Value::string("edit")),
                ("target", path(target)),
                ("old", Value::string(old)),
                ("new", Value::string(new)),
            ]),
            Self::Delete {
                path: target,
                recursive,
            } => Value::object(vec![
                ("op", Value::string("delete")),
                ("target", path(target)),
                ("recursive", Value::Boolean(*recursive)),
            ]),
            Self::Elevated(command) => Value::object(vec![
                ("op", Value::string("elevated")),
                (
                    "command",
                    Value::Array(command.iter().map(|arg| Value::string(arg)).collect()),
                ),
            ]),
        }
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        let text = |key: &str| -> Result<String, Error> {
            value
                .get(key)
                .and_then(Value::as_string)
                .map(Text::to_utf8)
                .transpose()?
                .ok_or_else(|| Error::type_error("Missing elevated operation field."))
        };
        let path = |key: &str| -> Result<PathBuf, Error> {
            let path = PathBuf::from(text(key)?);
            if !path.is_absolute() {
                return Err(Error::type_error(
                    "Elevated operation paths must be absolute.",
                ));
            }
            Ok(path)
        };
        match text("op")?.as_str() {
            "copy" => Ok(Self::Copy(local_copy::Request::directory_paths(
                path("source")?,
                path("target")?,
            )?)),
            "move" => Ok(Self::Move {
                source: path("source")?,
                target: path("target")?,
            }),
            "mkdir" => Ok(Self::Mkdir(path("target")?)),
            "git_init" => Ok(Self::GitInit(path("target")?)),
            "git_status" => Ok(Self::GitStatus(path("target")?)),
            "git_worktrees" => Ok(Self::Worktrees(path("target")?)),
            "git_worktree_add" => worktree(
                &path("source")?,
                &text("branch")?,
                Some(&text("branch")?),
                Some(&text("target")?),
            ),
            "read" => Ok(Self::Read(path("target")?)),
            "copy_file" => Ok(Self::CopyFile {
                source: path("source")?,
                target: path("target")?,
            }),
            "create" => Ok(Self::Create {
                path: path("target")?,
                content: text("content")?,
            }),
            "write" => Ok(Self::Write {
                path: path("target")?,
                content: text("content")?,
            }),
            "edit" => Ok(Self::Edit {
                path: path("target")?,
                old: text("old")?,
                new: text("new")?,
            }),
            "delete" => Ok(Self::Delete {
                path: path("target")?,
                recursive: value
                    .get("recursive")
                    .is_some_and(|v| v == &Value::Boolean(true)),
            }),
            _ => Err(Error::type_error("Unknown elevated operation.")),
        }
    }

    fn execute(&self, token: &CancellationToken) -> Result<String, Error> {
        self.execute_with_source(token, None)
    }

    fn execute_with_source(
        &self,
        token: &CancellationToken,
        copy_source: Option<&Path>,
    ) -> Result<String, Error> {
        token.check()?;
        match self {
            Self::Copy(request) => request.execute(true, token),
            Self::Move { source, target } => move_path(source, target, token),
            Self::Mkdir(path) => {
                safe_target(path)?;
                fs::create_dir_all(path)
                    .map_err(|e| secure::io_error("Create directory", path, e))?;
                Ok(format!("Directory ready: {}", path.display()))
            }
            Self::GitInit(root) => {
                safe_target(root)?;
                if !root.is_dir() {
                    return Err(Error::new(
                        "PathNotFound",
                        format!("Git target directory does not exist: {}", root.display()),
                    ));
                }
                let git = root.join(".git");
                match fs::symlink_metadata(&git) {
                    Ok(metadata) => {
                        if secure::linked(&metadata) || !metadata.is_dir() {
                            return Err(Error::type_error(
                                "Git target metadata is linked or not a standalone repository.",
                            ));
                        }
                        if !git.join("HEAD").is_file() || !git.join("objects").is_dir() {
                            return Err(Error::type_error(
                                "Git metadata exists but is incomplete; inspect it before retrying.",
                            ));
                        }
                        return Ok(format!(
                            "Git repository already initialized at {}.",
                            root.display()
                        ));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(secure::io_error("Inspect Git metadata", &git, error));
                    }
                }
                successful_git(root, &["init", "-b", "main"])?;
                Ok(format!(
                    "Initialized local Git repository at {} (main; no remote).",
                    root.display()
                ))
            }
            Self::GitStatus(root) => successful_git(root, &["status", "-sb"]),
            Self::Worktrees(root) => successful_git(root, &["worktree", "list"]),
            Self::Read(path) => read_source(path),
            Self::CopyFile { source, target } => {
                safe_source(source)?;
                safe_target(target)?;
                if target.exists() {
                    return Err(Error::type_error(
                        "Destination already exists; nothing was overwritten.",
                    ));
                }
                move_file(source, target, token)?;
                Ok(format!(
                    "Copied and verified {} to {}.",
                    source.display(),
                    target.display()
                ))
            }
            Self::Create { path, content } => write_content(path, content, true),
            Self::Write { path, content } => write_content(path, content, false),
            Self::Edit { path, old, new } => edit_content(path, old, new),
            Self::Delete { path, recursive } => delete_path(path, *recursive),
            Self::Elevated(command) => {
                elevation::validate(command)?;
                let executable = command
                    .first()
                    .ok_or_else(|| Error::type_error("Supply an elevated command."))?;
                elevation::run(Path::new(executable), &command[1..], token)
            }
            Self::Worktree { root, branch, path } => {
                safe_target(path)?;
                if !root.join(".git").exists() {
                    return Err(Error::new(
                        "GitError",
                        format!("Initialize Git first: {}", root.display()),
                    ));
                }
                let mut registered = registered_worktrees(root)?;
                let mut quarantine = None;
                if let Some((_entry, registered_branch)) = registered
                    .iter()
                    .find(|(entry, _)| same_git_path(root, entry, path))
                {
                    if registered_branch.as_deref() == Some(branch.as_str())
                        && path.join(".git").exists()
                        && git_success(path, &["rev-parse", "--is-inside-work-tree"])?
                    {
                        return Ok(format!(
                            "Worktree already registered at {} (branch {}).",
                            path.display(),
                            branch
                        ));
                    }
                    if registered_branch
                        .as_deref()
                        .is_some_and(|found| found != branch)
                    {
                        return Err(Error::type_error(format!(
                            "Worktree {} is registered to branch {}; requested {}. Nothing was overwritten.",
                            path.display(),
                            registered_branch.as_deref().unwrap_or("-"),
                            branch
                        )));
                    }
                }
                if let Some((entry, _)) = registered.iter().find(|(entry, found)| {
                    found.as_deref() == Some(branch.as_str()) && !same_git_path(root, entry, root)
                }) {
                    let existing = registered_path(root, entry);
                    if !within_root(root, &existing)
                        || !existing.join(".git").exists()
                        || !git_success(&existing, &["rev-parse", "--is-inside-work-tree"])?
                    {
                        let Some(source) = copy_source else {
                            return Err(Error::type_error(format!(
                                "Branch {branch} is registered at {} but that worktree is missing, linked outside this repository or stale. Inspect it before retrying, or rerun the original copy + Git setup Ask to verify provenance; nothing was overwritten.",
                                entry
                            )));
                        };
                        if within_root(root, &existing) {
                            return Err(Error::type_error(format!(
                                "Branch {branch} is registered inside this repository at {} but that worktree is stale. Inspect it before retrying; nothing was overwritten.",
                                entry
                            )));
                        }
                        if registered
                            .iter()
                            .filter(|(_, found)| found.as_deref() == Some(branch.as_str()))
                            .count()
                            > 1
                        {
                            return Err(Error::type_error(
                                "Multiple Git registrations claim the requested branch; inspect them before recovery.",
                            ));
                        }
                        let id = copied_registration_id(root, branch, entry, token)?
                            .ok_or_else(|| Error::type_error(format!(
                                "Branch {branch} registration cannot be matched to copied Git metadata; inspect it before recovery."
                            )))?;
                        match local_copy::copied_worktree_registration(source, root, &id, token)? {
                            local_copy::RegistrationMatch::Exact => {
                                quarantine = Some(quarantine_copied_registration(root, &id)?);
                            }
                            local_copy::RegistrationMatch::Locked => {
                                return Err(Error::type_error(
                                    "The copied Git worktree registration is locked; inspect it before recovery. Nothing was overwritten.",
                                ));
                            }
                            local_copy::RegistrationMatch::Missing => {
                                return Err(Error::type_error(
                                    "The source Git worktree registration is missing; copied provenance cannot be verified. Inspect it before recovery; nothing was overwritten.",
                                ));
                            }
                            local_copy::RegistrationMatch::Different => {
                                return Err(Error::type_error(
                                    "The stale Git worktree registration is not an unchanged copy of the source; inspect it before recovery. Nothing was overwritten.",
                                ));
                            }
                        }
                        registered = registered_worktrees(root)?;
                        if registered
                            .iter()
                            .any(|(_, found)| found.as_deref() == Some(branch.as_str()))
                        {
                            return Err(Error::type_error(
                                "The requested branch remains registered after quarantine; inspect it before retrying.",
                            ));
                        }
                    } else {
                        return Ok(format!(
                            "Using existing worktree {} (branch {}). Requested destination was preserved.",
                            entry, branch
                        ));
                    }
                }
                let mut destination = path.clone();
                let mut recovered = None;
                if path
                    .try_exists()
                    .map_err(|e| secure::io_error("Inspect worktree destination", path, e))?
                {
                    if !managed_worktree_path(root, branch, path) {
                        return Err(Error::type_error(format!(
                            "Worktree destination already exists: {}. Choose a new --path; nothing was overwritten.",
                            path.display()
                        )));
                    }
                    destination = available_worktree_path(path)?;
                    recovered = Some(path.clone());
                }
                if !git_success(root, &["rev-parse", "--verify", "HEAD"])? {
                    if !git_success(root, &["diff", "--cached", "--quiet"])? {
                        return Err(Error::type_error(
                            "Staged changes exist in this unborn repository; commit or unstage them explicitly before creating a worktree. Roster will not commit them implicitly.",
                        ));
                    }
                    successful_git(
                        root,
                        &[
                            "-c",
                            "user.name=Roster Local",
                            "-c",
                            "user.email=roster@local",
                            "commit",
                            "--allow-empty",
                            "-m",
                            "chore: initialize local repository",
                        ],
                    )?;
                }
                crate::shell::ensure_repo_git_exclude(root)?;
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| secure::io_error("Create worktree parent", parent, e))?;
                }
                let path_string = git_argument(root, &destination);
                let branch_exists = git_success(
                    root,
                    &[
                        "show-ref",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{branch}"),
                    ],
                )?;
                if branch_exists {
                    successful_git(root, &["worktree", "add", &path_string, branch])?;
                } else {
                    successful_git(root, &["worktree", "add", "-b", branch, &path_string])?;
                }
                let quarantine_note = quarantine.map_or_else(String::new, |path| {
                    format!(
                        "Quarantined copied stale Git worktree registration at {}. Source unchanged.\n",
                        path.display()
                    )
                });
                if let Some(preserved) = recovered {
                    return Ok(format!(
                        "{quarantine_note}Created worktree {} (branch {}). Existing unregistered destination {} was preserved. No remote or publication was used.",
                        destination.display(),
                        branch,
                        preserved.display()
                    ));
                }
                Ok(format!(
                    "{quarantine_note}Created worktree {} (branch {}). No remote or publication was used.",
                    destination.display(),
                    branch
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;

    fn fixture() -> Result<PathBuf, Error> {
        let root = std::env::temp_dir().join(format!("roster-local-tasks-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        Ok(root)
    }

    fn git_worktree_fixture(root: &Path) -> Result<(PathBuf, PathBuf, String), Error> {
        let source = root.join("Barberlytics");
        files::create_private_directories(&source)?;
        fs::write(source.join("README.md"), "planning\n")
            .map_err(|error| secure::io_error("Write fixture", &source, error))?;
        successful_git(&source, &["init", "-b", "main"])?;
        successful_git(&source, &["add", "README.md"])?;
        successful_git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@local",
                "commit",
                "-m",
                "baseline",
            ],
        )?;
        let worktree = source.join(".worktrees").join("rust-backend-migration");
        files::create_private_directories(
            worktree
                .parent()
                .ok_or_else(|| Error::new("TestError", "fixture worktree needs a parent"))?,
        )?;
        successful_git(
            &source,
            &[
                "worktree",
                "add",
                "-b",
                "feat/rust-backend-migration",
                &git_argument(&source, &worktree),
            ],
        )?;
        fs::write(worktree.join("source.txt"), "source state")
            .map_err(|error| secure::io_error("Write fixture", &worktree, error))?;
        let registrations = source.join(".git").join("worktrees");
        let mut entries = fs::read_dir(&registrations)
            .map_err(|error| secure::io_error("Read fixture registrations", &registrations, error))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| secure::io_error("Read fixture entry", &registrations, error))?;
        if entries.len() != 1 {
            return Err(Error::new("TestError", "expected one fixture registration"));
        }
        let id = entries
            .pop()
            .and_then(|entry| entry.file_name().to_str().map(str::to_owned))
            .ok_or_else(|| Error::new("TestError", "fixture registration must be Unicode"))?;
        Ok((source, worktree, id))
    }

    #[test]
    fn natural_copy_init_and_worktree_resolve_exact_paths_and_do_not_stage()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("Barberlytics");
        let target = root.join("destination");
        fs::create_dir(&source)?;
        fs::create_dir(&target)?;
        fs::write(source.join("README.md"), "planning\n")?;
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            target.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        assert_eq!(request.operations.len(), 3);
        assert!(request.description().contains("no remote"));
        let token = crate::cancel::CancellationSource::default().token();
        let output = request.execute(&token)?;
        assert!(output.contains("Copied and verified"));
        assert!(output.contains("Initialized local Git"));
        assert!(output.contains("feat/rust-backend-migration"));
        let copied = target.join("Barberlytics");
        assert!(copied.join("README.md").is_file());
        assert!(
            copied
                .join(".worktrees")
                .join("rust-backend-migration")
                .join(".git")
                .is_file()
        );
        assert!(git_success(&copied, &["rev-parse", "--verify", "HEAD"])?);
        assert!(successful_git(&copied, &["status", "--porcelain"])?.contains("README.md"));
        assert!(successful_git(&copied, &["ls-files"])?.is_empty());
        assert!(
            request
                .execute(&token)?
                .contains("Worktree already registered")
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn copied_worktree_collision_is_preserved_and_retry_reuses_the_recovered_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("Barberlytics");
        let parent = root.join("destination");
        let target = parent.join("Barberlytics");
        files::create_private_directories(
            &source.join(".worktrees").join("rust-backend-migration"),
        )?;
        files::create_private_directories(
            &target.join(".worktrees").join("rust-backend-migration"),
        )?;
        fs::write(source.join("README.md"), "planning\n")?;
        fs::write(
            source
                .join(".worktrees")
                .join("rust-backend-migration")
                .join("source.txt"),
            "source state",
        )?;
        fs::write(target.join("README.md"), "planning\n")?;
        fs::write(
            target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join("preserved.txt"),
            "copied state",
        )?;
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            parent.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        assert_eq!(request.operations.len(), 3);
        let token = crate::cancel::CancellationSource::default().token();
        let output = request.execute(&token)?;
        assert!(output.contains("verified copy; resuming"));
        assert!(output.contains("Existing unregistered destination"));
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join("preserved.txt")
                .is_file()
        );
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration-2")
                .join(".git")
                .is_file()
        );
        assert!(
            !target
                .join(".worktrees")
                .join("rust-backend-migration-2")
                .join("source.txt")
                .exists()
        );
        let retry = Request::parse(&root, &text)?
            .ok_or("missing retry")?
            .execute(&token)?;
        assert!(retry.contains("Using existing worktree"));
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join("preserved.txt")
                .is_file()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn setup_copy_refuses_a_different_existing_destination()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("source").join("Barberlytics");
        let target = root.join("target").join("Barberlytics");
        files::create_private_directories(&source)?;
        files::create_private_directories(&target)?;
        fs::write(source.join("README.md"), "source")?;
        fs::write(target.join("README.md"), "target")?;
        let mut copy = local_copy::Request::directory_paths(source, target.clone())?;
        copy.for_setup();
        let token = crate::cancel::CancellationSource::default().token();
        assert!(copy.execute(false, &token).is_err());
        assert_eq!(fs::read_to_string(target.join("README.md"))?, "target");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn fresh_setup_skips_source_worktree_state_and_explicit_collisions_are_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("Barberlytics");
        let parent = root.join("destination");
        files::create_private_directories(&source.join(".worktrees").join("old"))?;
        files::create_private_directories(&parent)?;
        fs::write(source.join("README.md"), "planning\n")?;
        fs::write(
            source.join(".worktrees").join("old").join("private.txt"),
            "source state",
        )?;
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            parent.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        let token = crate::cancel::CancellationSource::default().token();
        let output = request.execute(&token)?;
        assert!(output.contains("Roster-managed .worktrees"));
        let target = parent.join("Barberlytics");
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join(".git")
                .is_file()
        );
        assert!(!target.join(".worktrees").join("old").exists());
        let occupied = root.join("explicit");
        fs::create_dir(&occupied)?;
        let explicit = worktree(&target, "other", None, Some(&occupied.to_string_lossy()))?;
        assert!(explicit.execute(&token).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn setup_resume_verifies_copied_git_history_before_reusing_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("Barberlytics");
        let parent = root.join("destination");
        files::create_private_directories(&source)?;
        files::create_private_directories(&parent)?;
        fs::write(source.join("README.md"), "planning\n")?;
        successful_git(&source, &["init", "-b", "main"])?;
        successful_git(&source, &["add", "README.md"])?;
        successful_git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@local",
                "commit",
                "-m",
                "baseline",
            ],
        )?;
        successful_git(&source, &["branch", "other"])?;
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            parent.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        let token = crate::cancel::CancellationSource::default().token();
        request.execute(&token)?;
        assert!(request.execute(&token)?.contains("verified copy; resuming"));
        let target = parent.join("Barberlytics");
        let other = target.join(".git").join("refs").join("heads").join("other");
        let other_bytes = fs::read(&other)?;
        fs::remove_file(&other)?;
        assert!(request.execute(&token).is_err());
        fs::write(&other, other_bytes)?;
        successful_git(
            &target,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@local",
                "commit",
                "--allow-empty",
                "-m",
                "changed history",
            ],
        )?;
        assert!(request.execute(&token).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn setup_copy_skips_source_git_worktree_registrations_without_touching_live_worktrees()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let (source, source_worktree, id) = git_worktree_fixture(&root)?;
        successful_git(
            &source,
            &["worktree", "lock", &git_argument(&source, &source_worktree)],
        )?;
        let parent = root.join("destination");
        files::create_private_directories(&parent)?;
        let target = parent.join("Barberlytics");
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            parent.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        let token = crate::cancel::CancellationSource::default().token();
        let output = request.execute(&token)?;
        assert!(output.contains("Created worktree"));
        assert!(source_worktree.join("source.txt").is_file());
        assert!(source.join(".git").join("worktrees").join(&id).is_dir());
        assert!(
            source
                .join(".git")
                .join("worktrees")
                .join(&id)
                .join("locked")
                .is_file()
        );
        let copied = target
            .join(".git")
            .join("worktrees")
            .join(&id)
            .join("gitdir");
        let gitdir = fs::read_to_string(&copied)?;
        assert!(!gitdir.contains("source"));
        assert!(gitdir.contains("destination"));
        assert!(
            !target
                .join(".git")
                .join("worktrees")
                .join(&id)
                .join("locked")
                .exists()
        );
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join(".git")
                .is_file()
        );
        assert!(
            !target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join("source.txt")
                .exists()
        );
        assert!(request.execute(&token)?.contains("verified copy; resuming"));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn setup_retry_quarantines_only_an_identical_copied_stale_registration()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let (source, source_worktree, id) = git_worktree_fixture(&root)?;
        let parent = root.join("destination");
        files::create_private_directories(&parent)?;
        let target = parent.join("Barberlytics");
        local_copy::Request::directory_paths(source.clone(), target.clone())?
            .execute(false, &crate::cancel::CancellationSource::default().token())?;
        let admin = target.join(".git").join("worktrees").join(&id);
        assert!(admin.is_dir());
        let original = fs::read(admin.join("gitdir"))?;
        let explicit = worktree(&target, "rust-backend-migration", None, None)?;
        let error = explicit
            .execute(&crate::cancel::CancellationSource::default().token())
            .err()
            .ok_or("explicit stale registration recovered")?;
        assert!(error.message.contains("Inspect it before retrying"));
        assert!(admin.is_dir());
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            parent.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        let token = crate::cancel::CancellationSource::default().token();
        let output = request.execute(&token)?;
        assert!(output.contains("Quarantined copied stale Git worktree registration"));
        assert!(output.contains("Existing unregistered destination"));
        assert!(!admin.exists());
        assert!(source_worktree.join("source.txt").is_file());
        assert_eq!(
            fs::read(
                source
                    .join(".git")
                    .join("worktrees")
                    .join(&id)
                    .join("gitdir")
            )?,
            original
        );
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration")
                .join("source.txt")
                .is_file()
        );
        assert!(
            target
                .join(".worktrees")
                .join("rust-backend-migration-2")
                .join(".git")
                .is_file()
        );
        let quarantine = target
            .join(".git")
            .join("roster-quarantine")
            .join("worktrees");
        assert!(quarantine.is_dir());
        assert_eq!(fs::read_dir(&quarantine)?.count(), 1);
        assert!(request.execute(&token)?.contains("Using existing worktree"));
        assert_eq!(fs::read_dir(&quarantine)?.count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn copied_registration_paths_match_wsl_gitdir_forms_without_collapsing_distros()
    -> Result<(), Error> {
        let root = Path::new(r"D:\Barberlytics");
        let linux =
            Path::new("/home/r4yharris/repos/Barberlytics/.worktrees/rust-backend-migration");
        assert!(same_git_path(
            root,
            "//wsl.localhost/Ubuntu/home/r4yharris/repos/Barberlytics/.worktrees/rust-backend-migration",
            linux,
        ));
        assert!(same_git_path(
            root,
            "//wsl.localhost/Ubuntu/home/r4yharris/repos/Barberlytics/.worktrees/rust-backend-migration",
            Path::new(
                "//wsl$/Ubuntu/home/r4yharris/repos/Barberlytics/.worktrees/rust-backend-migration"
            ),
        ));
        assert!(!same_git_path(
            root,
            "//wsl.localhost/Debian/home/r4yharris/repos/Barberlytics/.worktrees/rust-backend-migration",
            Path::new(
                "//wsl.localhost/Ubuntu/home/r4yharris/repos/Barberlytics/.worktrees/rust-backend-migration"
            ),
        ));
        Ok(())
    }

    #[test]
    fn setup_recovery_refuses_locked_or_modified_copied_registrations()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let (source, _, id) = git_worktree_fixture(&root)?;
        let parent = root.join("destination");
        files::create_private_directories(&parent)?;
        let target = parent.join("Barberlytics");
        local_copy::Request::directory_paths(source.clone(), target.clone())?
            .execute(false, &crate::cancel::CancellationSource::default().token())?;
        let admin = target.join(".git").join("worktrees").join(&id);
        fs::write(admin.join("target-only"), "preserve")?;
        let text = format!(
            "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            source.display(),
            parent.display()
        );
        let request = Request::parse(&root, &text)?.ok_or("missing request")?;
        let token = crate::cancel::CancellationSource::default().token();
        let error = request
            .execute(&token)
            .err()
            .ok_or("modified registration recovered")?;
        assert!(error.message.contains("not an unchanged copy"));
        assert!(admin.join("target-only").is_file());
        assert!(!target.join(".git").join("roster-quarantine").exists());
        fs::remove_file(admin.join("target-only"))?;
        fs::write(admin.join("locked"), "operator lock")?;
        let error = request
            .execute(&token)
            .err()
            .ok_or("locked registration recovered")?;
        assert!(error.message.contains("locked"));
        assert!(admin.join("locked").is_file());
        assert!(!target.join(".git").join("roster-quarantine").exists());
        fs::remove_file(admin.join("locked"))?;
        fs::write(admin.join("index.lock"), "active Git operation")?;
        let error = request
            .execute(&token)
            .err()
            .ok_or("transient Git lock recovered")?;
        assert!(error.message.contains("locked"));
        assert!(admin.join("index.lock").is_file());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn explicit_operations_are_bounded_and_move_preserves_source_on_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("source");
        fs::create_dir(&source)?;
        fs::write(source.join("file.txt"), "original")?;
        assert!(Request::parse(&root, "/git worktree add ../escape").is_err());
        assert!(Request::parse(&root, "/git push origin main").is_err());
        let mkdir = Request::parse(&root, "/fs mkdir new")
            .ok()
            .flatten()
            .ok_or("missing mkdir")?;
        assert!(!mkdir.read_only());
        mkdir.execute(&crate::cancel::CancellationSource::default().token())?;
        assert!(root.join("new").is_dir());
        let copy = Request::parse(&root, "/fs copy source copy")
            .ok()
            .flatten()
            .ok_or("missing copy")?;
        copy.execute(&crate::cancel::CancellationSource::default().token())?;
        assert!(root.join("copy").join("file.txt").is_file());
        let move_request = Request::parse(&root, "/fs move source copy/file.txt")
            .ok()
            .flatten()
            .ok_or("missing move")?;
        assert!(
            move_request
                .execute(&crate::cancel::CancellationSource::default().token())
                .is_err()
        );
        assert!(source.join("file.txt").is_file());
        let move_request = Request::parse(&root, "/fs move source moved")
            .ok()
            .flatten()
            .ok_or("missing move")?;
        move_request.execute(&crate::cancel::CancellationSource::default().token())?;
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(root.join("moved").join("file.txt"))?,
            "original"
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn file_crud_is_exact_bounded_and_never_overwrites_without_authority()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let token = crate::cancel::CancellationSource::default().token();
        let run = |text: &str| {
            Request::parse(&root, text)
                .and_then(|request| request.ok_or_else(|| Error::type_error("Missing action")))
                .and_then(|request| request.execute(&token))
        };
        run("/fs create notes.txt first")?;
        assert_eq!(fs::read_to_string(root.join("notes.txt"))?, "first");
        assert!(run("/fs create notes.txt second").is_err());
        run("/fs write notes.txt second")?;
        assert!(run("/fs edit notes.txt missing third").is_err());
        run("/fs edit notes.txt second third")?;
        assert_eq!(run("/fs read notes.txt")?, "third\n");
        run("/fs copy notes.txt copy.txt")?;
        assert_eq!(fs::read_to_string(root.join("copy.txt"))?, "third");
        run("/fs move copy.txt moved.txt")?;
        assert!(!root.join("copy.txt").exists());
        assert!(run("/fs delete notes.txt").is_ok());
        assert!(!root.join("notes.txt").exists());
        assert!(run("/fs delete moved.txt --recursive").is_ok());
        assert!(run("/fs write .env secret").is_err());
        assert!(run("/fs delete .git").is_err());
        fs::write(root.join(".env"), "secret")?;
        assert!(run("/fs read .env").is_err());
        fs::write(root.join("agent-policy.yml"), "policy body")?;
        assert_eq!(run("/fs read agent-policy.yml")?, "policy body\n");
        let directory = run("/fs read .").err().ok_or("directory read succeeded")?;
        assert!(directory.message.contains("directory"));
        assert!(directory.message.contains("list_dir"));
        assert!(!directory.message.contains("State path"));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn elevated_requests_round_trip_without_invoking_uac_or_sudo()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let request = Request::parse(&root, "/fs write notes.txt \"hello world\" --elevated")?
            .ok_or("missing elevation")?;
        assert!(request.elevated);
        assert!(request.description().contains("Windows UAC"));
        let encoded = request.encode()?;
        let decoded = Request::from_encoded(&encoded)?;
        assert!(!decoded.elevated);
        decoded.execute_inner(&crate::cancel::CancellationSource::default().token())?;
        assert_eq!(fs::read_to_string(root.join("notes.txt"))?, "hello world");
        assert!(Request::parse(&root, "/sudo git push").is_err());
        assert!(Request::parse(&root, "/sudo whoami")?.is_some());
        assert!(Request::parse(&root, "How does git init work?")?.is_none());
        assert!(Request::parse(&root, "copy this to clipboard")?.is_none());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn worktree_refuses_to_commit_staged_user_changes_implicitly()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        successful_git(&root, &["init", "-b", "main"])?;
        fs::write(root.join("staged.txt"), "operator data")?;
        successful_git(&root, &["add", "staged.txt"])?;
        let request = Request::parse(&root, "/git worktree add next")
            .ok()
            .flatten()
            .ok_or("missing worktree")?;
        assert!(
            request
                .execute(&crate::cancel::CancellationSource::default().token())
                .is_err()
        );
        assert!(!root.join(".worktrees").join("next").exists());
        assert!(
            successful_git(&root, &["diff", "--cached", "--name-only"])?.contains("staged.txt")
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn native_dispatch_requires_one_approval_and_never_calls_a_model()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let source = root.join("repos").join("Barberlytics");
        let target = root.join("dev");
        files::create_private_directories(&source)?;
        files::create_private_directories(&target)?;
        fs::write(source.join("README.md"), "planning\n")?;
        let mut session =
            crate::shell::ShellSession::new(&root, &root, &Value::object(Vec::new()), false)?;
        let prompt = format!(
            "Copy the repos/Barberlytics repository to the dev drive \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
            target.display()
        );
        let response = session.dispatch_line(&prompt).await?;
        assert!(
            matches!(response, crate::shell::ShellAction::Continue(ref text) if text.contains("Permission Required") && text.contains("no remote"))
        );
        assert!(!target.join("Barberlytics").exists());
        assert!(session.dispatch_line("yes").await.is_err());
        let output = session.decide_permission(true).await?;
        assert!(output.contains("Created worktree"));
        assert!(
            target
                .join("Barberlytics")
                .join(".worktrees")
                .join("rust-backend-migration")
                .join(".git")
                .is_file()
        );
        assert!(source.join("README.md").is_file());
        assert!(!source.join(".git").exists());
        let elevated = session
            .dispatch_line("/fs write notes.txt example --elevated")
            .await?;
        assert!(
            matches!(elevated, crate::shell::ShellAction::Continue(ref text) if text.contains("Windows UAC"))
        );
        assert!(session.decide_permission(false).await?.contains("Denied"));
        assert!(!root.join("notes.txt").exists());
        let sudo = session.dispatch_line("!sudo whoami").await?;
        assert!(
            matches!(sudo, crate::shell::ShellAction::Continue(ref text) if text.contains("Windows UAC"))
        );
        assert!(session.decide_permission(false).await?.contains("Denied"));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
