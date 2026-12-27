use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::{Error, cancel::CancellationToken, paths, state::secure};

const USAGE: &str =
    r#"Use /copyrepo "SOURCE" "NEW DIRECTORY" (a trailing slash appends the repository name)."#;
const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 500_000;
const MAX_REGISTRATION_BYTES: u64 = 64 * 1024 * 1024;
const MAX_REGISTRATION_ENTRIES: usize = 256;

static COPY_PREFIX: LazyLock<Result<regex_lite::Regex, regex_lite::Error>> = LazyLock::new(|| {
    regex_lite::Regex::new(
        r"(?i)^(?:please\s+|can\s+you\s+|could\s+you\s+)*copy\s+(?:the\s+|a\s+|my\s+)?(?:local\s+)?repo(?:sitory)?(?:\s+local\s+only)?(?:\s+from)?\s+",
    )
});

#[derive(Debug, Clone)]
pub(super) struct Request {
    source: PathBuf,
    target: PathBuf,
    require_git: bool,
    resume_matching: bool,
    skip_managed: bool,
}

pub(super) enum RegistrationMatch {
    Missing,
    Different,
    Locked,
    Exact,
}

struct RegistrationEntry {
    path: PathBuf,
    size: Option<u64>,
}

pub(super) fn valid_registration_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !matches!(id, "." | "..")
        && !id
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
}

fn local_path(cwd: &Path, raw: &str) -> Result<PathBuf, Error> {
    if raw.is_empty() || raw.chars().any(char::is_control) || raw.contains("://") {
        return Err(Error::type_error(USAGE));
    }
    let normalized = raw.replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    let wsl = lower.starts_with("//wsl.localhost/") || lower.starts_with("//wsl$/");
    if lower.starts_with("//") && !wsl {
        return Err(Error::type_error(
            "Only local disks and WSL shares are supported.",
        ));
    }
    let mut path = PathBuf::from(raw);
    if cfg!(windows) && lower.starts_with("/mnt/") {
        path = crate::attachments::translate_cross_os_path(raw)
            .ok_or_else(|| Error::type_error(USAGE))?
            .into();
    } else if !cfg!(windows) && (wsl || normalized.as_bytes().get(1) == Some(&b':')) {
        let distro = std::env::var("WSL_DISTRO_NAME").map_err(|_| {
            Error::type_error("Use a native local path here; Windows paths require a WSL session.")
        })?;
        if wsl
            && !normalized
                .split('/')
                .nth(3)
                .is_some_and(|name| name.eq_ignore_ascii_case(&distro))
        {
            return Err(Error::type_error(
                "Run from the named WSL distribution or use a Windows terminal.",
            ));
        }
        path = crate::attachments::translate_cross_os_path(raw)
            .ok_or_else(|| Error::type_error(USAGE))?
            .into();
    } else if cfg!(windows) && lower.starts_with("/home/") {
        return Err(Error::type_error(
            r"Name the WSL distribution explicitly: \\wsl.localhost\DISTRO\home\USER\REPO",
        ));
    }
    let resolved = paths::resolve(cwd, &path)?;
    if resolved.components().any(|part| {
        matches!(part, std::path::Component::Normal(name)
        if name.to_string_lossy().contains(':'))
    }) {
        return Err(Error::type_error(USAGE));
    }
    Ok(resolved)
}

impl Request {
    pub(super) fn parse(cwd: &Path, text: &str) -> Result<Option<Self>, Error> {
        let text = text.trim();
        let direct = text.starts_with('/');
        let args = if direct {
            let Some(args) = text.strip_prefix("/copyrepo") else {
                return Ok(None);
            };
            if !args.is_empty() && !args.starts_with(char::is_whitespace) {
                return Ok(None);
            }
            args
        } else {
            let prefix = COPY_PREFIX
                .as_ref()
                .map_err(|e| Error::new("Error", e.to_string()))?;
            let Some(found) = prefix.find(text) else {
                return Ok(None);
            };
            &text[found.end()..]
        };
        let mut rest = args.trim();
        let mut path = || -> Result<&str, Error> {
            let value;
            if let Some(quote @ ('"' | '\'' | '`')) = rest.chars().next() {
                let (quoted, tail) = rest[1..]
                    .split_once(quote)
                    .ok_or_else(|| Error::type_error(USAGE))?;
                if !tail.is_empty() && !tail.starts_with(char::is_whitespace) {
                    return Err(Error::type_error(USAGE));
                }
                value = quoted;
                rest = tail.trim_start();
            } else {
                let (word, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                value = word;
                rest = tail.trim_start();
            }
            Ok(value)
        };
        let from = path()?;
        if !direct && !path()?.eq_ignore_ascii_case("to") {
            return Err(Error::type_error(USAGE));
        }
        let to = path()?;
        if !rest.is_empty() && (direct || !rest.eq_ignore_ascii_case("local only")) {
            return Err(Error::type_error(USAGE));
        }
        let source = local_path(cwd, from)?;
        let mut target = local_path(cwd, to)?;
        if to.ends_with(['/', '\\']) {
            target.push(source.file_name().ok_or_else(|| Error::type_error(USAGE))?);
        }
        if target.starts_with(&source) || target.components().any(|part| {
            matches!(part, std::path::Component::Normal(name) if [".git", ".roster", ".github", "vendor"].iter().any(|blocked| name.eq_ignore_ascii_case(blocked)))
        }) {
            return Err(Error::type_error("Choose a new directory outside the source and protected directories."));
        }
        Ok(Some(Self {
            source,
            target,
            require_git: true,
            resume_matching: false,
            skip_managed: false,
        }))
    }

    pub(super) fn directory_paths(source: PathBuf, mut target: PathBuf) -> Result<Self, Error> {
        if target
            .try_exists()
            .map_err(|e| secure::io_error("Inspect destination", &target, e))?
            && target.is_dir()
            && !target.file_name().is_some_and(|name| {
                source
                    .file_name()
                    .is_some_and(|source| name.eq_ignore_ascii_case(source))
            })
        {
            target.push(source.file_name().ok_or_else(|| Error::type_error(USAGE))?);
        }
        if target.starts_with(&source) || target.components().any(|part| {
            matches!(part, std::path::Component::Normal(name) if [".git", ".roster", ".github", "vendor"].iter().any(|blocked| name.eq_ignore_ascii_case(blocked)))
        }) {
            return Err(Error::type_error("Choose a new directory outside the source and protected directories."));
        }
        Ok(Self {
            source,
            target,
            require_git: false,
            resume_matching: false,
            skip_managed: false,
        })
    }

    pub(super) fn for_setup(&mut self) {
        self.resume_matching = true;
        self.skip_managed = true;
    }

    pub(super) fn source(&self) -> &Path {
        &self.source
    }

    pub(super) fn target(&self) -> &Path {
        &self.target
    }

    pub(super) fn setup_source(&self) -> Option<&Path> {
        self.skip_managed.then_some(&self.source)
    }

    pub(super) fn description(&self) -> String {
        let mut description = format!(
            "Copy local directory (including Git history and uncommitted files when present)\n  Read:   {}\n  Create: {}\n  No remote operations, overwrite or source removal.",
            self.source.display(),
            self.target.display()
        );
        if self.skip_managed {
            description.push_str("\n  Roster-managed .worktrees and .roster state stay at the source; Git worktree registrations are not imported.\n  A matching destination may be resumed; identical copied stale registrations are quarantined locally, never removed from the source.");
        }
        description
    }

    pub(super) fn execute(
        &self,
        progress: bool,
        token: &CancellationToken,
    ) -> Result<String, Error> {
        token.check()?;
        secure::check_components(&self.source)?;
        secure::check_components(&self.target)?;
        let git = self.source.join(".git");
        if self.require_git
            || git
                .try_exists()
                .map_err(|e| secure::io_error("Inspect Git metadata", &git, e))?
        {
            secure::check_components(&git)?;
            if !git.is_dir() || !git.join("HEAD").is_file() || !git.join("objects").is_dir() {
                return Err(Error::type_error(
                    "Select the root of a standalone Git repository, not a linked worktree.",
                ));
            }
        }
        if !self.source.is_dir() {
            return Err(Error::type_error("Select an existing source directory."));
        }
        let parent = self
            .target
            .parent()
            .ok_or_else(|| Error::type_error(USAGE))?;
        let identity = paths::file_information(&self.source)?.identity;
        for ancestor in parent.ancestors() {
            if !ancestor.exists() {
                continue;
            }
            if paths::file_information(ancestor)?.identity == identity {
                return Err(Error::type_error(
                    "The destination cannot be inside the source repository.",
                ));
            }
        }
        if self
            .target
            .try_exists()
            .map_err(|e| secure::io_error("Inspect destination", &self.target, e))?
        {
            if self.resume_matching {
                if !self.target.is_dir() {
                    return Err(Error::type_error(
                        "Destination exists and is not a directory; nothing was overwritten.",
                    ));
                }
                if progress {
                    eprintln!("Verifying existing destination before resuming local setup...");
                }
                if let Some(relative) = self.matching_copy(token)? {
                    return Err(Error::type_error(format!(
                        "Destination already exists and differs at {}; nothing was overwritten. Choose a new directory or inspect it before retrying.",
                        relative.display()
                    )));
                }
                return Ok(format!(
                    "Destination already contains a verified copy; resuming local setup at {}. Source unchanged.\n",
                    self.target.display()
                ));
            }
            return Err(Error::type_error(
                "Destination already exists. Choose a new directory; nothing was overwritten.",
            ));
        }
        let mut entries = Vec::new();
        let mut total = 0;
        collect(
            &self.source,
            Path::new(""),
            &mut entries,
            &mut total,
            token,
            self.skip_managed,
            false,
        )?;
        if parent
            .try_exists()
            .map_err(|e| secure::io_error("Inspect parent", parent, e))?
        {
            if !parent.is_dir() {
                return Err(Error::type_error(
                    "The copy destination parent is not a directory.",
                ));
            }
        } else {
            fs::create_dir_all(parent)
                .map_err(|e| secure::io_error("Create destination parent", parent, e))?;
        }
        if progress {
            eprintln!(
                "Copying and verifying {total} bytes across {} entries...",
                entries.len()
            );
        }
        token.check()?;
        secure::check_components(&self.target)?;
        create_directory(&self.target)?;
        let mut files = 0;
        let mut buffer = vec![0; 128 * 1024];
        for (relative, size) in entries {
            let src = self.source.join(&relative);
            let dst = self.target.join(&relative);
            let result = token
                .check()
                .and_then(|()| secure::check_components(&dst))
                .and_then(|()| match size {
                    None => create_directory(&dst),
                    Some(size) => {
                        files += 1;
                        copy_verified(&src, &dst, size, &mut buffer, token)
                    }
                });
            if let Err(error) = result {
                return Err(Error::new(
                    "CopyError",
                    format!(
                        "Copy incomplete at {}. Inspect the partial directory before retrying. {}",
                        self.target.display(),
                        error.message
                    ),
                ));
            }
            if progress && size.is_some() && files % 1000 == 0 {
                eprintln!("Verified {files} files...");
            }
        }
        let skipped = if self.skip_managed
            && (self.source.join(".worktrees").exists() || self.source.join(".roster").exists())
        {
            " Roster-managed .worktrees and .roster state were preserved at the source and not copied.\n"
        } else {
            ""
        };
        Ok(format!(
            "Copied and verified {files} files ({total} bytes) at {}. Source unchanged.\n{skipped}",
            self.target.display()
        ))
    }

    fn matching_copy(&self, token: &CancellationToken) -> Result<Option<PathBuf>, Error> {
        let mut source = Vec::new();
        let mut target = Vec::new();
        let mut source_total = 0;
        let mut target_total = 0;
        let git = self.target.join(".git");
        match fs::symlink_metadata(&git) {
            Ok(metadata) => {
                if secure::linked(&metadata) || !metadata.is_dir() {
                    return Err(Error::type_error(
                        "Destination Git metadata is linked or not a standalone repository; nothing was overwritten.",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(secure::io_error("Inspect copied Git metadata", &git, error)),
        }
        if self.source.join(".git").exists() && !git.is_dir() {
            return Ok(Some(PathBuf::from(".git")));
        }
        if self.source.join(".git").exists()
            && let Some(relative) = matching_git(&self.source, &self.target, token)?
        {
            return Ok(Some(relative));
        }
        collect(
            &self.source,
            Path::new(""),
            &mut source,
            &mut source_total,
            token,
            true,
            true,
        )?;
        collect(
            &self.target,
            Path::new(""),
            &mut target,
            &mut target_total,
            token,
            true,
            true,
        )?;
        source.sort_by(|a, b| a.0.cmp(&b.0));
        target.sort_by(|a, b| a.0.cmp(&b.0));
        let mut target_entries = target.into_iter().peekable();
        let mut buffer = vec![0; 128 * 1024];
        for (relative, size) in source {
            token.check()?;
            let Some((found, found_size)) = target_entries.next() else {
                return Ok(Some(relative));
            };
            if found != relative || found_size != size {
                return Ok(Some(relative));
            }
            if let Some(size) = size {
                let source = self.source.join(&relative);
                let target = self.target.join(&relative);
                if paths::file_information(&target)?.links != 1
                    || file_digest(&source, size, &mut buffer, token)?
                        != file_digest(&target, size, &mut buffer, token)?
                {
                    return Ok(Some(relative));
                }
            }
        }
        Ok(target_entries.next().map(|(relative, _)| relative))
    }
}

fn head_identity(git: &Path) -> Result<Option<String>, Error> {
    let head = git.join("HEAD");
    secure::check_components(&head)?;
    let content = read_git_text(&head, 16 * 1024)?
        .ok_or_else(|| Error::type_error("Git HEAD is missing; inspect it before resuming."))?;
    let value = content.trim();
    if !value.starts_with("ref: ") {
        if value.is_empty() || !valid_git_identity(value) {
            return Err(Error::type_error(
                "Git HEAD is not a valid commit identity or reference.",
            ));
        }
        return Ok(Some(value.to_owned()));
    }
    let reference = value.trim_start_matches("ref: ");
    if !reference.starts_with("refs/")
        || reference.contains('\\')
        || Path::new(reference)
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(Error::type_error(
            "Git HEAD reference is outside refs; inspect it before resuming.",
        ));
    }
    let path = git.join(reference);
    secure::check_components(&path)?;
    if let Some(content) = read_git_text(&path, 16 * 1024)? {
        let identity = content.trim();
        if !valid_git_identity(identity) {
            return Err(Error::type_error(
                "Git reference is not a valid commit identity.",
            ));
        }
        return Ok(Some(identity.to_owned()));
    }
    let packed = git.join("packed-refs");
    secure::check_components(&packed)?;
    match read_git_text(&packed, 16 * 1024 * 1024)? {
        Some(content) => Ok(content.lines().find_map(|line| {
            let (identity, name) = line.split_once(' ')?;
            (name == reference && valid_git_identity(identity)).then(|| identity.to_owned())
        })),
        None => Ok(None),
    }
}

fn valid_git_identity(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn read_git_text(path: &Path, maximum: u64) -> Result<Option<String>, Error> {
    let Some(snapshot) = secure::read(path, maximum)? else {
        return Ok(None);
    };
    String::from_utf8(snapshot.bytes).map(Some).map_err(|_| {
        Error::type_error(format!(
            "Git metadata {} is not UTF-8; inspect it before resuming.",
            path.display()
        ))
    })
}

fn matching_git(
    source: &Path,
    target: &Path,
    token: &CancellationToken,
) -> Result<Option<PathBuf>, Error> {
    let source_git = source.join(".git");
    let target_git = target.join(".git");
    let source_head = source_git.join("HEAD");
    let target_head = target_git.join("HEAD");
    secure::check_components(&source_head)?;
    secure::check_components(&target_head)?;
    if !target_head.is_file() || paths::file_information(&target_head)?.links != 1 {
        return Ok(Some(PathBuf::from(".git/HEAD")));
    }
    if read_git_text(&source_head, 16 * 1024)? != read_git_text(&target_head, 16 * 1024)? {
        return Ok(Some(PathBuf::from(".git/HEAD")));
    }
    if let Some(source_identity) = head_identity(&source_git)?
        && head_identity(&target_git)? != Some(source_identity)
    {
        return Ok(Some(PathBuf::from(".git/HEAD")));
    }
    for relative in [Path::new(".git/objects"), Path::new(".git/refs")] {
        if let Some(mismatch) = matching_git_tree(source, target, relative, token)? {
            return Ok(Some(mismatch));
        }
    }
    let packed = Path::new(".git/packed-refs");
    if source.join(packed).exists() {
        let source_packed = source.join(packed);
        let target_packed = target.join(packed);
        if !target_packed.is_file() {
            return Ok(Some(packed.to_path_buf()));
        }
        let size = fs::symlink_metadata(&source_packed)
            .map_err(|e| secure::io_error("Inspect packed Git references", &source_packed, e))?
            .len();
        if fs::symlink_metadata(&target_packed)
            .map_err(|e| {
                secure::io_error("Inspect copied packed Git references", &target_packed, e)
            })?
            .len()
            != size
        {
            return Ok(Some(packed.to_path_buf()));
        }
        let mut buffer = vec![0; 128 * 1024];
        if file_digest(&source_packed, size, &mut buffer, token)?
            != file_digest(&target_packed, size, &mut buffer, token)?
        {
            return Ok(Some(packed.to_path_buf()));
        }
    }
    Ok(None)
}

fn matching_git_tree(
    source: &Path,
    target: &Path,
    relative: &Path,
    token: &CancellationToken,
) -> Result<Option<PathBuf>, Error> {
    let mut source_entries = Vec::new();
    let mut target_entries = Vec::new();
    let mut source_total = 0;
    let mut target_total = 0;
    collect(
        source,
        relative,
        &mut source_entries,
        &mut source_total,
        token,
        false,
        false,
    )?;
    collect(
        target,
        relative,
        &mut target_entries,
        &mut target_total,
        token,
        false,
        false,
    )?;
    let target_entries = target_entries
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut buffer = vec![0; 128 * 1024];
    for (relative, size) in source_entries {
        let Some(size) = size else {
            continue;
        };
        if target_entries.get(&relative).copied().flatten() != Some(size) {
            return Ok(Some(relative));
        }
        let source = source.join(&relative);
        let target = target.join(&relative);
        if paths::file_information(&target)?.links != 1
            || file_digest(&source, size, &mut buffer, token)?
                != file_digest(&target, size, &mut buffer, token)?
        {
            return Ok(Some(relative));
        }
    }
    Ok(None)
}

fn registration_entries(
    root: &Path,
    id: &str,
    token: &CancellationToken,
) -> Result<Option<Vec<RegistrationEntry>>, Error> {
    if !valid_registration_id(id) {
        return Err(Error::type_error(
            "Copied Git worktree registration has an invalid identifier.",
        ));
    }
    let relative = Path::new(".git").join("worktrees").join(id);
    let directory = root.join(&relative);
    secure::check_components(&directory)?;
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() && !secure::linked(&metadata) => {}
        Ok(_) => {
            return Err(Error::type_error(
                "Copied Git worktree registration is linked or not a directory.",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(secure::io_error(
                "Inspect Git registration",
                &directory,
                error,
            ));
        }
    }
    let mut entries = Vec::new();
    let mut stack = vec![relative];
    let mut total = 0_u64;
    while let Some(relative) = stack.pop() {
        token.check()?;
        let directory = root.join(&relative);
        for entry in fs::read_dir(&directory)
            .map_err(|error| secure::io_error("Read Git registration", &directory, error))?
        {
            token.check()?;
            let entry = entry.map_err(|error| {
                secure::io_error("Read Git registration entry", &directory, error)
            })?;
            let relative = relative.join(entry.file_name());
            let path = root.join(&relative);
            let metadata = fs::symlink_metadata(&path).map_err(|error| {
                secure::io_error("Inspect Git registration entry", &path, error)
            })?;
            if secure::linked(&metadata) || !(metadata.is_dir() || metadata.is_file()) {
                return Err(Error::type_error(
                    "Copied Git worktree registration contains a linked or unsupported entry.",
                ));
            }
            if entries.len() >= MAX_REGISTRATION_ENTRIES || relative.components().count() > 16 {
                return Err(Error::type_error(
                    "Copied Git worktree registration exceeds safe entry or depth limits.",
                ));
            }
            let size = if metadata.is_file() {
                if paths::file_information(&path)?.links != 1 {
                    return Err(Error::type_error(
                        "Copied Git worktree registration contains a hard-linked file.",
                    ));
                }
                total = total.saturating_add(metadata.len());
                if total > MAX_REGISTRATION_BYTES {
                    return Err(Error::type_error(
                        "Copied Git worktree registration exceeds 64 MiB.",
                    ));
                }
                Some(metadata.len())
            } else {
                stack.push(relative.clone());
                None
            };
            entries.push(RegistrationEntry {
                path: relative,
                size,
            });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Some(entries))
}

pub(super) fn copied_worktree_registration(
    source: &Path,
    target: &Path,
    id: &str,
    token: &CancellationToken,
) -> Result<RegistrationMatch, Error> {
    if !valid_registration_id(id) {
        return Err(Error::type_error(
            "Copied Git worktree registration has an invalid identifier.",
        ));
    }
    for root in [source, target] {
        let locked = root.join(".git").join("worktrees").join(id).join("locked");
        secure::check_components(&locked)?;
        match fs::symlink_metadata(&locked) {
            Ok(_) => return Ok(RegistrationMatch::Locked),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(secure::io_error(
                    "Inspect Git registration lock",
                    &locked,
                    error,
                ));
            }
        }
    }
    let (Some(source_entries), Some(target_entries)) = (
        registration_entries(source, id, token)?,
        registration_entries(target, id, token)?,
    ) else {
        return Ok(RegistrationMatch::Missing);
    };
    if source_entries.iter().chain(&target_entries).any(|entry| {
        entry.size.is_some()
            && entry
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".lock"))
    }) {
        return Ok(RegistrationMatch::Locked);
    }
    if source_entries.len() != target_entries.len() {
        return Ok(RegistrationMatch::Different);
    }
    let mut buffer = vec![0; 128 * 1024];
    for (source_entry, target_entry) in source_entries.iter().zip(&target_entries) {
        if source_entry.path != target_entry.path || source_entry.size != target_entry.size {
            return Ok(RegistrationMatch::Different);
        }
        if let Some(size) = source_entry.size {
            if file_digest(&source.join(&source_entry.path), size, &mut buffer, token)?
                != file_digest(&target.join(&target_entry.path), size, &mut buffer, token)?
            {
                return Ok(RegistrationMatch::Different);
            }
        }
    }
    Ok(RegistrationMatch::Exact)
}

fn create_directory(path: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(windows)]
    let builder = fs::DirBuilder::new();
    builder
        .create(path)
        .map_err(|e| secure::io_error("Create new directory", path, e))
}

fn collect(
    root: &Path,
    relative: &Path,
    entries: &mut Vec<(PathBuf, Option<u64>)>,
    total: &mut u64,
    token: &CancellationToken,
    skip_managed: bool,
    skip_git: bool,
) -> Result<(), Error> {
    let directory = root.join(relative);
    secure::check_components(&directory)?;
    let failure = |e| secure::io_error("Read source directory", &directory, e);
    for entry in fs::read_dir(&directory).map_err(failure)? {
        token.check()?;
        let entry = entry.map_err(failure)?;
        let path = entry.path();
        let rel = relative.join(entry.file_name());
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if (skip_managed
            && rel.components().count() == 1
            && matches!(name.as_str(), ".roster" | ".worktrees"))
            || (skip_managed && rel.parent() == Some(Path::new(".git")) && name == "worktrees")
            || (skip_git && rel == Path::new(".git"))
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| secure::io_error("Inspect source", &path, e))?;
        if secure::linked(&meta)
            || !(meta.is_dir() || meta.is_file())
            || name == ".roster"
            || name == ".env"
            || (name.starts_with(".env.") && name != ".env.example")
            || name.ends_with(".pem")
            || name.ends_with(".key")
            || name.ends_with(".pfx")
            || rel
                == Path::new(".git")
                    .join("objects")
                    .join("info")
                    .join("alternates")
        {
            return Err(Error::type_error(format!(
                "Copy refused: linked, private or unsupported entry {}. Nothing copied.",
                rel.display()
            )));
        }
        if meta.is_file() {
            *total = total.saturating_add(meta.len());
        }
        if *total > MAX_BYTES || entries.len() >= MAX_ENTRIES || rel.components().count() > 128 {
            return Err(Error::type_error(
                "Copy exceeds 64 GiB, 500000 entries or 128 levels. Nothing copied.",
            ));
        }
        entries.push((rel.clone(), meta.is_file().then_some(meta.len())));
        if meta.is_dir() {
            collect(root, &rel, entries, total, token, skip_managed, skip_git)?;
        }
    }
    Ok(())
}

fn file_digest(
    path: &Path,
    size: u64,
    buffer: &mut [u8],
    token: &CancellationToken,
) -> Result<[u8; 32], Error> {
    use sha2::{Digest, Sha256};
    secure::check_components(path)?;
    let file = File::open(path).map_err(|e| secure::io_error("Open copied file", path, e))?;
    let identity = paths::handle_information(&file)?.identity;
    if identity != paths::file_information(path)?.identity {
        return Err(Error::type_error(format!(
            "Copied file changed while opening: {}",
            path.display()
        )));
    }
    let mut digest = Sha256::new();
    let mut read = 0;
    let mut input = file.take(size + 1);
    loop {
        token.check()?;
        let count = input
            .read(buffer)
            .map_err(|e| secure::io_error("Verify copied file", path, e))?;
        if count == 0 {
            break;
        }
        read += count as u64;
        if read > size {
            return Err(Error::type_error(format!(
                "Copied file changed size: {}",
                path.display()
            )));
        }
        digest.update(&buffer[..count]);
    }
    if read != size || paths::file_information(path)?.identity != identity {
        return Err(Error::type_error(format!(
            "Copied file changed during verification: {}",
            path.display()
        )));
    }
    Ok(digest.finalize().into())
}

pub(super) fn copy_verified(
    src: &Path,
    dst: &Path,
    size: u64,
    buffer: &mut [u8],
    token: &CancellationToken,
) -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    secure::check_components(src)?;
    let input = File::open(src).map_err(|e| secure::io_error("Open source", src, e))?;
    let info = paths::handle_information(&input)?;
    if info.identity != paths::file_information(src)?.identity {
        return Err(Error::type_error("Source changed while opening."));
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = input
            .metadata()
            .map_err(|e| secure::io_error("Inspect source", src, e))?
            .permissions()
            .mode();
        options.mode(0o600 | (mode & 0o100));
    }
    let failure = |e| secure::io_error("Copy or verify", dst, e);
    let mut output = options.open(dst).map_err(failure)?;
    let mut digest = Sha256::new();
    let mut input = input.take(size + 1);
    let mut written = 0;
    loop {
        token.check()?;
        let n = input.read(buffer).map_err(failure)?;
        if n == 0 {
            break;
        }
        written += n as u64;
        output.write_all(&buffer[..n]).map_err(failure)?;
        digest.update(&buffer[..n]);
    }
    output.flush().map_err(failure)?;
    drop(output);
    let mut actual = Sha256::new();
    let mut copied = File::open(dst).map_err(failure)?.take(size + 1);
    loop {
        token.check()?;
        let n = copied.read(buffer).map_err(failure)?;
        if n == 0 {
            break;
        }
        actual.update(&buffer[..n]);
    }
    if written != size || digest.finalize() != actual.finalize() {
        return Err(Error::new(
            "CopyError",
            format!("Verification failed for {}", dst.display()),
        ));
    }
    Ok(())
}
