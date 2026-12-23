use super::git::read_workspace_git;
use crate::json::Value;
use crate::planning::intake;
use crate::state::secure;
use crate::{Error, config};
use regex_lite::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveEntry {
    pub mount: String,
    pub kind: String,
    pub total_gib: String,
    pub free_gib: String,
    pub used_pct: String,
    pub dev_roots: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    pub name: String,
    pub path: String,
    pub kind: String,
    pub branch: String,
    pub state: String,
    pub remote: String,
    pub last_commit: String,
    pub modified_epoch: u64,
    pub modified_utc: String,
    pub linked_worktrees: Vec<String>,
}

fn format_gib(bytes: u64) -> String {
    let gib_tenths = (bytes as u128 * 10) / (1024 * 1024 * 1024);
    format!("{}.{} GiB", gib_tenths / 10, gib_tenths % 10)
}

pub fn is_workspace_inventory_ask(text: &str) -> Result<bool, Error> {
    let requirements = intake::requirements(&Value::string(text), true)?;
    matches_inventory(text, &requirements)
}

pub(in crate::shell) fn matches_inventory(
    text: &str,
    requirements: &intake::Requirements,
) -> Result<bool, Error> {
    static TERMS: LazyLock<Result<[Regex; 5], regex_lite::Error>> = LazyLock::new(|| {
        Ok([
            Regex::new(r"(?i)\b(?:dev\s+drives?|drives?|disks?|mounts?|volumes?|filesystems?)\b")?,
            Regex::new(r"(?i)\b(?:repositories|repos|worktrees)\b")?,
            Regex::new(r"(?i)\b(?:repository|repositories|repo|repos|worktrees?)\b")?,
            Regex::new(
                r"(?i)\b(?:dig\s+into|complian\w*|audit|sdlc|analysis|analy[sz]e|generating\s+a\s+report|place\s+it\s+into\s+a\s+.*report)\b",
            )?,
            Regex::new(
                r"(?i)\b(?:what|which|list|state|status|on\s+this|windows\s+pc|machine|pc|wsl|current\s+.*directory|current\s+folder|top\s+level\s+repos\s+directory)\b",
            )?,
        ])
    });
    let [drives, plural, repo, report, machine] = TERMS
        .as_ref()
        .map_err(|e| Error::new("Error", e.to_string()))?;
    let multiple = plural.is_match(text);
    let context = machine.is_match(text);
    Ok((drives.is_match(text) && (multiple || context))
        || (requirements.files.is_empty()
            && ((multiple && context) || (repo.is_match(text) && report.is_match(text)))))
}

pub fn discover_drives(cwd: &Path, env: &Value) -> Vec<DriveEntry> {
    let mut entries = Vec::new();
    let home = config::environment_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
        });

    let push_mount = |entries: &mut Vec<DriveEntry>,
                      mount_path: &Path,
                      label: String,
                      kind: &str,
                      candidate_subdirs: &[PathBuf]| {
        let Ok(total) = fs4::total_space(mount_path) else {
            return;
        };
        if total == 0 {
            return;
        }
        let free = fs4::available_space(mount_path).unwrap_or(0);
        let used = total.saturating_sub(free);
        let pct = ((used as u128 * 100) / (total as u128).max(1)) as u64;
        let mut dev_roots = Vec::new();
        for sub in candidate_subdirs {
            if sub.is_dir() {
                dev_roots.push(sub.display().to_string());
            }
        }
        entries.push(DriveEntry {
            mount: label,
            kind: kind.to_owned(),
            total_gib: format_gib(total),
            free_gib: format_gib(free),
            used_pct: format!("{pct}%"),
            dev_roots,
        });
    };

    if cfg!(windows) {
        for letter in b'A'..=b'Z' {
            let root_str = format!("{}:\\", letter as char);
            let root_path = PathBuf::from(&root_str);
            if !root_path.is_dir() {
                continue;
            }
            let mut candidates = vec![
                root_path.join("oss"),
                root_path.join("repos"),
                root_path.join("dev"),
                root_path.join("src"),
                root_path.join("projects"),
            ];
            if let Some(ref h) = home {
                if h.starts_with(&root_path) {
                    candidates.push(h.join("repos"));
                    candidates.push(h.join("source").join("repos"));
                    candidates.push(h.join(".roster").join("installation"));
                }
            }
            let kind = if root_path.join("oss").is_dir() || root_path.join("repos").is_dir() {
                "Windows Volume (Dev Workspace)"
            } else {
                "Windows Volume"
            };
            push_mount(&mut entries, &root_path, root_str, kind, &candidates);
        }
    } else {
        let root_path = Path::new("/");
        let mut root_candidates = Vec::new();
        if let Some(ref h) = home {
            root_candidates.push(h.join("repos"));
            root_candidates.push(h.join("src"));
            root_candidates.push(h.join("projects"));
            root_candidates.push(h.join(".roster").join("installation"));
        }
        let is_wsl = Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
            || std::env::var_os("WSL_DISTRO_NAME").is_some();
        push_mount(
            &mut entries,
            root_path,
            "/ (Linux root)".to_owned(),
            if is_wsl {
                "WSL 2 Virtual Disk (ext4)"
            } else {
                "POSIX Root Filesystem"
            },
            &root_candidates,
        );
        for letter in b'a'..=b'z' {
            let mnt_str = format!("/mnt/{}", letter as char);
            let mnt_path = PathBuf::from(&mnt_str);
            if !mnt_path.is_dir() {
                continue;
            }
            let candidates = vec![
                mnt_path.join("oss"),
                mnt_path.join("repos"),
                mnt_path.join("dev"),
                mnt_path.join("projects"),
            ];
            let label = format!("{mnt_str} ({}:\\)", (letter as char).to_ascii_uppercase());
            push_mount(
                &mut entries,
                &mnt_path,
                label,
                "Windows Host Drive (WSL mount)",
                &candidates,
            );
        }
    }

    if entries.is_empty() {
        let candidates = vec![cwd.to_path_buf()];
        push_mount(
            &mut entries,
            cwd,
            cwd.display().to_string(),
            "Workspace Volume",
            &candidates,
        );
    }
    entries
}

fn modified_utc(seconds: u64) -> String {
    i64::try_from(seconds)
        .ok()
        .and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok())
        .map(|dt| {
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                dt.year(),
                dt.month() as u8,
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            )
        })
        .unwrap_or_else(|| "-".to_owned())
}

pub(in crate::shell) fn inspect_git_repo(path: &Path, is_worktree: bool) -> RepoEntry {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo")
        .to_owned();
    let kind = if is_worktree {
        "Worktree"
    } else {
        "Repository"
    }
    .to_owned();

    let mut latest_mtime = 0_u64;
    if let Ok(meta) = fs::metadata(path) {
        if let Ok(modified) = meta.modified() {
            if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                latest_mtime = latest_mtime.max(dur.as_secs());
            }
        }
    }
    if let Ok(rd) = fs::read_dir(path) {
        for entry in rd.flatten().take(48) {
            if entry.file_name() == ".git" {
                continue;
            }
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(dur) = modified.duration_since(std::time::UNIX_EPOCH) {
                        latest_mtime = latest_mtime.max(dur.as_secs());
                    }
                }
            }
        }
    }

    let path_str = path.display().to_string();
    let is_wsl_unc = path_str.starts_with(r"\\wsl.localhost\") || path_str.starts_with(r"\\wsl$\");

    if is_wsl_unc {
        let git_dir = path.join(".git");
        let head_file = git_dir.join("HEAD");
        let branch = fs::read_to_string(&head_file)
            .ok()
            .and_then(|s| {
                let trimmed = s.trim();
                trimmed
                    .strip_prefix("ref: refs/heads/")
                    .map(str::to_owned)
                    .or_else(|| Some(trimmed.chars().take(8).collect()))
            })
            .unwrap_or_else(|| {
                if is_worktree {
                    "linked-worktree".to_owned()
                } else {
                    "main".to_owned()
                }
            });
        let remote = fs::read_to_string(git_dir.join("config"))
            .ok()
            .and_then(|cfg| {
                cfg.lines()
                    .find_map(|l| l.trim().strip_prefix("url = ").map(str::to_owned))
            })
            .unwrap_or_else(|| "-".to_owned());
        return RepoEntry {
            name,
            path: path_str,
            kind,
            branch,
            state: "wsl-repo".to_owned(),
            remote,
            last_commit: "-".to_owned(),
            modified_epoch: latest_mtime,
            modified_utc: modified_utc(latest_mtime),
            linked_worktrees: Vec::new(),
        };
    }

    if !path.join(".git").exists() {
        return RepoEntry {
            name,
            path: path_str,
            kind: "Monorepo / Workspace".to_owned(),
            branch: "local".to_owned(),
            state: "local-workspace (no .git)".to_owned(),
            remote: "local-only".to_owned(),
            last_commit: "-".to_owned(),
            modified_epoch: latest_mtime,
            modified_utc: modified_utc(latest_mtime),
            linked_worktrees: Vec::new(),
        };
    }

    let run_git = |args: &[&str]| {
        read_workspace_git(path, args)
            .ok()
            .map(|s| s.trim().to_owned())
    };
    let branch = run_git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| {
        if is_worktree {
            "linked-worktree".to_owned()
        } else {
            "-".to_owned()
        }
    });
    let state = match run_git(&["status", "--porcelain=v1"]) {
        Some(s) if s.is_empty() => "clean".to_owned(),
        Some(s) => {
            let mut modified = 0_usize;
            let mut untracked = 0_usize;
            for line in s.lines() {
                if line.starts_with("??") {
                    untracked += 1;
                } else if !line.trim().is_empty() {
                    modified += 1;
                }
            }
            match (modified, untracked) {
                (0, u) => format!("dirty ({u} untracked)"),
                (m, 0) => format!("dirty ({m} modified)"),
                (m, u) => format!("dirty ({m} modified, {u} untracked)"),
            }
        }
        None => "cross-host worktree".to_owned(),
    };
    let remote =
        run_git(&["config", "--get", "remote.origin.url"]).unwrap_or_else(|| "-".to_owned());
    let log = run_git(&["log", "-1", "--format=%ct %h (%cr) %s"]);
    let last_commit = match log.as_deref().and_then(|line| line.split_once(' ')) {
        Some((timestamp, summary)) => {
            if let Ok(seconds) = timestamp.parse::<u64>() {
                latest_mtime = latest_mtime.max(seconds);
            }
            summary.to_owned()
        }
        None => "-".to_owned(),
    };

    let mut linked_worktrees = Vec::new();
    if !is_worktree {
        if let Some(wt_out) = run_git(&["worktree", "list", "--porcelain"]) {
            let norm_self = path_str.replace('\\', "/");
            for line in wt_out.lines() {
                if let Some(wt_path) = line.strip_prefix("worktree ") {
                    let trimmed = wt_path.trim();
                    let norm_wt = trimmed.replace('\\', "/");
                    if !norm_wt.eq_ignore_ascii_case(&norm_self) {
                        linked_worktrees.push(trimmed.to_owned());
                    }
                }
            }
        }
    }

    RepoEntry {
        name,
        path: path_str,
        kind,
        branch,
        state,
        remote,
        last_commit,
        modified_epoch: latest_mtime,
        modified_utc: modified_utc(latest_mtime),
        linked_worktrees,
    }
}

pub fn discover_repositories(cwd: &Path, env: &Value) -> Vec<RepoEntry> {
    let mut scan_roots = Vec::new();
    let mut push_root = |p: PathBuf| {
        if p.is_dir() && !scan_roots.iter().any(|existing: &PathBuf| existing == &p) {
            scan_roots.push(p);
        }
    };
    push_root(cwd.to_path_buf());
    let home = config::environment_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
        });
    if let Some(ref h) = home {
        push_root(h.join("repos"));
        push_root(h.join("source").join("repos"));
        push_root(h.join("projects"));
        push_root(h.join("dev"));
        push_root(h.join("workspace"));
        push_root(h.join(".roster").join("installation"));
    }
    if cfg!(windows) {
        for letter in b'C'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", letter as char));
            if root.is_dir() {
                push_root(root.join("oss"));
                push_root(root.join("repos"));
                push_root(root.join("dev"));
                push_root(root.join("projects"));
            }
        }
        let is_temp_home = home
            .as_ref()
            .is_some_and(|h| h.starts_with(std::env::temp_dir()));
        if !is_temp_home {
            let wsl_home = Path::new(r"\\wsl.localhost\Ubuntu\home");
            if let Ok(rd) = fs::read_dir(wsl_home) {
                for entry in rd.flatten() {
                    push_root(entry.path().join("repos"));
                }
            }
        }
    } else {
        for letter in b'c'..=b'z' {
            let mnt = PathBuf::from(format!("/mnt/{}", letter as char));
            if mnt.is_dir() {
                push_root(mnt.join("oss"));
                push_root(mnt.join("repos"));
                push_root(mnt.join("dev"));
                push_root(mnt.join("projects"));
            }
        }
    }

    let skip_names = [
        "AppData",
        "Application Data",
        "Local Settings",
        "Windows",
        "Program Files",
        "Program Files (x86)",
        "ProgramData",
        "$Recycle.Bin",
        "System Volume Information",
        "node_modules",
        "target",
        ".cargo",
        ".rustup",
        ".nvm",
        ".local",
        ".cache",
        ".dotnet",
        ".vscode",
        ".vscode-insiders",
        ".copilot",
        ".hermes",
        "vendor",
    ];

    let mut seen_paths = std::collections::BTreeSet::new();
    let mut repos = Vec::new();

    fn walk_dir(
        dir: &Path,
        depth: usize,
        max_depth: usize,
        skip_names: &[&str],
        seen: &mut std::collections::BTreeSet<String>,
        repos: &mut Vec<RepoEntry>,
    ) {
        if repos.len() >= 64 {
            return;
        }
        let git_marker = dir.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&git_marker) {
            let canonical_key = dir.display().to_string();
            if seen.insert(canonical_key) {
                repos.push(inspect_git_repo(dir, meta.is_file()));
            }
            let wt_container = dir.join(".worktrees");
            if wt_container.is_dir() {
                if let Ok(rd) = fs::read_dir(&wt_container) {
                    for entry in rd.flatten() {
                        if repos.len() >= 64 {
                            break;
                        }
                        let p = entry.path();
                        if p.join(".git").exists() {
                            let k = p.display().to_string();
                            if seen.insert(k) {
                                repos.push(inspect_git_repo(&p, true));
                            }
                        }
                    }
                }
            }
            return;
        }
        let has_project_marker = depth >= 1
            && (dir.join("AGENTS.md").is_file()
                || dir.join("Directory.Build.props").is_file()
                || dir.join("Cargo.toml").is_file()
                || dir.join("package.json").is_file()
                || dir.join("composer.json").is_file()
                || dir.join("pyproject.toml").is_file());
        if has_project_marker {
            let is_numbered_clone = dir
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|n| n.rsplit_once('-'))
                .is_some_and(|(stem, suffix)| {
                    !stem.is_empty()
                        && suffix.len() >= 3
                        && suffix.chars().all(|c| c.is_ascii_digit())
                        && dir.parent().is_some_and(|p| p.join(stem).is_dir())
                });
            if !is_numbered_clone {
                let canonical_key = dir.display().to_string();
                if seen.insert(canonical_key) {
                    repos.push(inspect_git_repo(dir, false));
                }
            }
            return;
        }
        if depth >= max_depth {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut children = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
        children.sort();
        for child in children {
            let Some(name) = child.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if skip_names.iter().any(|s| s.eq_ignore_ascii_case(name)) {
                continue;
            }
            if name.starts_with('.') && name != ".roster" && !name.ends_with(".worktrees") {
                continue;
            }
            if let Some((stem, suffix)) = name.rsplit_once('-') {
                if !stem.is_empty()
                    && suffix.len() >= 3
                    && suffix.chars().all(|c| c.is_ascii_digit())
                    && dir.join(stem).is_dir()
                {
                    continue;
                }
            }
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if meta.is_dir() && !secure::linked(&meta) {
                walk_dir(&child, depth + 1, max_depth, skip_names, seen, repos);
            }
        }
    }

    for root in scan_roots {
        let is_mnt = !cfg!(windows) && root.starts_with("/mnt/");
        let max_d = if home.as_ref().is_some_and(|h| h == &root) || is_mnt {
            1
        } else {
            2
        };
        walk_dir(&root, 0, max_d, &skip_names, &mut seen_paths, &mut repos);
    }
    repos
}

pub fn resolve_inventory_target_path(text: &str, cwd: &Path, env: &Value) -> PathBuf {
    let home = config::environment_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
        });

    let filename = regex_lite::Regex::new(r"\b([A-Za-z0-9_.-]+\.(?:md|html))\b")
        .ok()
        .and_then(|re| re.captures(text))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .unwrap_or_else(|| "DEV_DRIVES_AND_REPOSITORIES.md".to_owned());

    if let Some(ref h) = home {
        if let Ok(re) = regex_lite::Regex::new(r"(?:^|\s)~(?:/([A-Za-z0-9_./-]+))?") {
            if let Some(caps) = re.captures(text) {
                let candidate = match caps.get(1) {
                    Some(sub) => h.join(sub.as_str().trim_end_matches(['.', ',', ';'])),
                    None => h.clone(),
                };
                if candidate.is_dir() {
                    return candidate.join(&filename);
                }
            }
        }
    }

    if cfg!(windows) {
        if let Ok(re) = regex_lite::Regex::new(r"([A-Za-z]:\\[A-Za-z0-9_.\\-]+)") {
            for caps in re.captures_iter(text) {
                if let Some(m) = caps.get(1) {
                    let p = PathBuf::from(m.as_str().trim_end_matches(['.', ',', ';']));
                    if p.is_dir() {
                        return p.join(&filename);
                    }
                }
            }
        }
    } else if let Ok(re) = regex_lite::Regex::new(r"(/(?:home|mnt|tmp|var|opt)/[A-Za-z0-9_./-]+)") {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                let p = PathBuf::from(m.as_str().trim_end_matches(['.', ',', ';']));
                if p.is_dir() {
                    return p.join(&filename);
                }
            }
        }
    }

    cwd.join(filename)
}
