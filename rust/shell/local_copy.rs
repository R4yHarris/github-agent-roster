use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::{Error, cancel::CancellationToken, paths, state::secure};

const USAGE: &str =
    r#"Use /copyrepo "SOURCE" "NEW DIRECTORY" (a trailing slash appends the repository name)."#;
const MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 500_000;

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
        }))
    }

    pub(super) fn directory_paths(source: PathBuf, mut target: PathBuf) -> Result<Self, Error> {
        if target
            .try_exists()
            .map_err(|e| secure::io_error("Inspect destination", &target, e))?
            && target.is_dir()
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
        })
    }

    pub(super) fn source(&self) -> &Path {
        &self.source
    }

    pub(super) fn target(&self) -> &Path {
        &self.target
    }

    pub(super) fn description(&self) -> String {
        format!(
            "Copy local directory (including Git history and uncommitted files when present)\n  Read:   {}\n  Create: {}\n  No remote operations, overwrite or source removal.",
            self.source.display(),
            self.target.display()
        )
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
            return Err(Error::type_error(
                "Destination already exists. Choose a new directory; nothing was overwritten.",
            ));
        }
        let mut entries = Vec::new();
        let mut total = 0;
        collect(&self.source, Path::new(""), &mut entries, &mut total, token)?;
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
        Ok(format!(
            "Copied and verified {files} files ({total} bytes) at {}. Source unchanged.\n",
            self.target.display()
        ))
    }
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
            collect(root, &rel, entries, total, token)?;
        }
    }
    Ok(())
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
