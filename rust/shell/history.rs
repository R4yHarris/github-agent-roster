use crate::json::Value;
use crate::llm::redact::Redactor;
use crate::state::{files, redaction, secure};
use crate::text::{Text, trim};
use crate::{Error, paths};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Arc, LazyLock};

const MAX_HISTORY_LINES: usize = 200;
const MAX_HISTORY_FILE_BYTES: u64 = 4 * 1024 * 1024;

static SENSITIVE: LazyLock<Result<regex_lite::Regex, regex_lite::Error>> = LazyLock::new(|| {
    regex_lite::Regex::new(
        r"(?i)\.pem(?:\b|$)|\b(?:password|passwd|token|private[_ -]?key|authorization|bearer)\b",
    )
});

struct HistoryFilter {
    redactor: Redactor,
    evidence: redaction::Config,
}

impl HistoryFilter {
    fn new(env: Option<&Value>) -> Self {
        let environment = env
            .cloned()
            .unwrap_or_else(crate::ask::environment_value_from_process);
        let redactor = Redactor::new(&environment, None);
        let mut evidence = redaction::Config {
            environment,
            ..Default::default()
        };
        evidence.credential_values = evidence.secret_values().into_iter().cloned().collect();
        evidence.environment = Value::Object(Vec::new());
        Self { redactor, evidence }
    }

    fn allows(&self, line: &str) -> bool {
        if line.len() > 16_384 || line.bytes().any(|byte| byte.is_ascii_control()) {
            return false;
        }
        let mut words = line.split_whitespace();
        if let Some(command) = words.next() {
            if command.eq_ignore_ascii_case("/vault")
                || (command.eq_ignore_ascii_case("/auth")
                    && words
                        .next()
                        .is_some_and(|sub| sub.eq_ignore_ascii_case("set")))
            {
                return false;
            }
        }
        let Ok(sensitive) = SENSITIVE.as_ref() else {
            eprintln!("History disabled: invalid sensitive-input pattern.");
            return false;
        };
        let text = Text::from(line);
        !trim(&text.0).is_empty()
            && !sensitive.is_match(line)
            && self.redactor.redact(&text, None) == text
            && redaction::evidence(&text, &self.evidence) == text
    }
}

pub fn safe_history_line(line: &str, env: Option<&Value>, secret: bool) -> bool {
    !secret && HistoryFilter::new(env).allows(line)
}

pub struct ShellHistory {
    repo_root: PathBuf,
    file: PathBuf,
    filter: HistoryFilter,
    lines: Arc<Vec<String>>,
    loaded: bool,
    saved: Option<paths::FileIdentity>,
}

impl ShellHistory {
    pub fn new(repo_root: &Path, env: Option<&Value>) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            file: repo_root.join(".roster").join("history"),
            filter: HistoryFilter::new(env),
            lines: Arc::default(),
            loaded: false,
            saved: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub(super) fn snapshot(&self) -> Arc<Vec<String>> {
        Arc::clone(&self.lines)
    }

    pub(super) fn protected_credentials(&self) -> &[Text] {
        &self.filter.evidence.credential_values
    }

    pub(super) fn recent(&self, environment: &Value, count: usize) -> Vec<&str> {
        let filter = HistoryFilter::new(Some(environment));
        let mut recent = self
            .lines
            .iter()
            .rev()
            .map(String::as_str)
            .filter(|line| filter.allows(line))
            .take(count)
            .collect::<Vec<_>>();
        recent.reverse();
        recent
    }

    pub(super) fn search(&self, environment: &Value, query: &str, limit: usize) -> Vec<&str> {
        let query = query.to_lowercase();
        self.recent(environment, MAX_HISTORY_LINES)
            .into_iter()
            .rev()
            .filter(|line| line.to_lowercase().contains(&query))
            .take(limit)
            .collect()
    }

    pub fn load(&mut self) -> Result<Vec<String>, Error> {
        self.read_existing()?;
        Ok(self.lines.as_ref().clone())
    }

    pub(super) fn read_existing(&mut self) -> Result<(), Error> {
        self.loaded = false;
        self.saved = None;
        paths::ensure_local_path(&self.file, &self.repo_root)?;
        match fs::symlink_metadata(&self.file) {
            Ok(meta) => {
                let single_err = || {
                    Error::new(
                        "Error",
                        "Shell history must be a regular, single-link file of at most 4 MiB",
                    )
                };
                if secure::linked(&meta) || !meta.is_file() || meta.len() > MAX_HISTORY_FILE_BYTES {
                    return Err(single_err());
                }
                let before_info = paths::file_information(&self.file).map_err(|_| single_err())?;
                let handle = fs::File::open(&self.file).map_err(|_| single_err())?;
                let info = paths::handle_information(&handle).map_err(|_| single_err())?;
                let handle_meta = handle.metadata().map_err(|_| single_err())?;
                if !handle_meta.is_file()
                    || info.links != 1
                    || info.identity != before_info.identity
                    || handle_meta.len() > MAX_HISTORY_FILE_BYTES
                {
                    return Err(single_err());
                }
                let mut bytes = Vec::new();
                handle
                    .take(MAX_HISTORY_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|error| Error::new("Error", error.to_string()))?;
                if bytes.len() as u64 > MAX_HISTORY_FILE_BYTES {
                    return Err(single_err());
                }
                let content = String::from_utf8(bytes)
                    .map_err(|error| Error::new("Error", error.to_string()))?;
                let mut lines = content
                    .lines()
                    .rev()
                    .filter(|line| self.filter.allows(line))
                    .take(MAX_HISTORY_LINES)
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                lines.reverse();
                self.lines = Arc::new(lines);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600))
                        .map_err(|e| secure::io_error("Protect shell history", &self.file, e))?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.lines = Arc::default();
            }
            Err(error) => return Err(Error::new("Error", error.to_string())),
        }
        self.loaded = true;
        Ok(())
    }

    pub fn record(&mut self, line: &str, secret: bool) -> Result<(), Error> {
        let entries = [line];
        self.record_entries(if secret { &[] } else { &entries })
    }

    pub(super) fn protect_credential(&mut self, value: &str) -> Result<(), Error> {
        if value.is_empty() {
            return Ok(());
        }
        let credentials = &mut self.filter.evidence.credential_values;
        let secret = Text::from(value);
        if !credentials.contains(&secret) {
            credentials.push(secret);
        }
        let previous = self.lines.len();
        Arc::make_mut(&mut self.lines).retain(|line| !line.contains(value));
        if previous != self.lines.len() {
            self.persist()?;
        }
        Ok(())
    }

    pub(super) fn record_entries(&mut self, entries: &[&str]) -> Result<(), Error> {
        if !self.loaded {
            return Err(Error::new(
                "Error",
                "Load shell history before recording commands",
            ));
        }
        if let Some(saved) = self.saved {
            if !entries.is_empty()
                && self
                    .lines
                    .iter()
                    .rev()
                    .take(entries.len())
                    .map(String::as_str)
                    .eq(entries.iter().rev().copied())
                && self
                    .file
                    .try_exists()
                    .map_err(|e| secure::io_error("Inspect history", &self.file, e))?
            {
                let current = paths::file_information(&self.file)?;
                if current.links == 1 && current.identity == saved {
                    return Ok(());
                }
            }
        }
        let mut changed = false;
        for &line in entries {
            if !self.filter.allows(line) {
                continue;
            }
            let lines = Arc::make_mut(&mut self.lines);
            lines.retain(|entry| entry != line);
            lines.push(line.to_owned());
            if lines.len() > MAX_HISTORY_LINES {
                lines.remove(0);
            }
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        self.persist()
    }

    fn persist(&mut self) -> Result<(), Error> {
        self.saved = None;
        let snapshot = format!("{}\n", self.lines.join("\n"));
        paths::ensure_local_path(&self.file, &self.repo_root)?;
        let has_git = match fs::symlink_metadata(self.repo_root.join(".git")) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(Error::new("Error", error.to_string())),
        };
        if has_git {
            let git = std::env::var_os("ROSTER_TEST_GIT")
                .map_or_else(|| PathBuf::from("git"), PathBuf::from);
            let status = StdCommand::new(git)
                .current_dir(&self.repo_root)
                .args(["check-ignore", "--quiet", "--", ".roster/history"])
                .status()
                .map_err(|error| Error::new("Error", error.to_string()))?;
            if !status.success() {
                if status.code() == Some(1) {
                    return Err(Error::new(
                        "Error",
                        "Shell history must be untracked and gitignored; ignore .roster/history",
                    ));
                }
                return Err(Error::new("Error", "git check-ignore failed"));
            }
        }
        if let Some(parent) = self.file.parent() {
            files::create_private_directories(parent)?;
        }
        paths::ensure_local_path(&self.file, &self.repo_root)?;
        match fs::symlink_metadata(&self.file) {
            Ok(current) => {
                let links = paths::file_information(&self.file).map_or(0, |info| info.links);
                if !current.is_file() || secure::linked(&current) || links != 1 {
                    return Err(Error::new(
                        "Error",
                        "Shell history must remain a regular, single-link file",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::new("Error", error.to_string())),
        }
        let temporary = PathBuf::from(format!("{}.{}", self.file.display(), files::nonce()?));
        let write_result = (|| -> Result<(), Error> {
            let mut open = OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open.mode(0o600);
            }
            let mut handle = open
                .open(&temporary)
                .map_err(|error| Error::new("Error", error.to_string()))?;
            handle
                .write_all(snapshot.as_bytes())
                .and_then(|()| handle.sync_all())
                .map_err(|error| Error::new("Error", error.to_string()))?;
            let identity = paths::handle_information(&handle)?.identity;
            drop(handle);
            fs::rename(&temporary, &self.file)
                .map_err(|error| Error::new("Error", error.to_string()))?;
            self.saved = Some(identity);
            Ok(())
        })();
        let _ = fs::remove_file(&temporary);
        write_result
    }
}
