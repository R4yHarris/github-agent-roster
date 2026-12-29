use crate::json::Value;
use crate::{domain, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

pub(super) fn ensure_delivery_tool_env(env: &Value) -> Value {
    ensure_delivery_tool_env_for_root(env, None)
}

pub(super) fn ensure_delivery_tool_env_for_root(env: &Value, root: Option<&Path>) -> Value {
    let mut next = env.clone();
    if next.get("ROSTER_GIT").is_none() {
        if let Some(p) = which_executable(if cfg!(windows) { "git.exe" } else { "git" }) {
            let _ = domain::put(&mut next, "ROSTER_GIT", Value::string(&p));
        }
    }
    let modern_node = root.is_some_and(crate::execution::policy::consumer_requires_modern_node);
    let node_needs_resolve = next
        .get("ROSTER_NODE20")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .is_none_or(|s| {
            let p = Path::new(&s);
            s.is_empty()
                || fs::symlink_metadata(p).is_err_and(|_| true)
                || fs::symlink_metadata(p).is_ok_and(|m| crate::state::secure::linked(&m))
                || (modern_node && is_node20_binary(&s))
        });
    if node_needs_resolve {
        let resolved = if modern_node {
            find_modern_node_executable().or_else(find_node20_executable)
        } else {
            find_node20_executable()
        }
        .or_else(|| which_executable(if cfg!(windows) { "node.exe" } else { "node" }));
        if let Some(p) = resolved {
            let _ = domain::put(&mut next, "ROSTER_NODE20", Value::string(&p));
        }
    }
    let cargo_needs_resolve = next
        .get("ROSTER_CARGO")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .is_none_or(|s| {
            let p = Path::new(&s);
            s.is_empty()
                || s.ends_with("rustup")
                || s.ends_with("rustup.exe")
                || fs::symlink_metadata(p).is_err_and(|_| true)
                || fs::symlink_metadata(p).is_ok_and(|m| crate::state::secure::linked(&m))
        });
    if cargo_needs_resolve {
        if let Some(p) = find_cargo_executable() {
            let _ = domain::put(&mut next, "ROSTER_CARGO", Value::string(&p));
        }
    }
    if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
    {
        if next.get("CARGO_HOME").is_none() {
            let ch = home.join(".cargo");
            if ch.is_dir() {
                let _ = domain::put(
                    &mut next,
                    "CARGO_HOME",
                    Value::string(&ch.display().to_string()),
                );
            }
        }
        if next.get("RUSTUP_HOME").is_none() {
            let rh = home.join(".rustup");
            if rh.is_dir() {
                let _ = domain::put(
                    &mut next,
                    "RUSTUP_HOME",
                    Value::string(&rh.display().to_string()),
                );
            }
        }
    }
    next
}

pub fn find_cargo_executable() -> Option<String> {
    if let Ok(toolchain) =
        crate::update::toolchain::resolve(&crate::ask::environment_value_from_process())
    {
        return Some(toolchain.cargo.display().to_string());
    }
    let bin_name = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    let mut home_dirs = Vec::new();
    for var in ["USERPROFILE", "HOME"] {
        if let Some(val) = std::env::var_os(var).map(PathBuf::from) {
            if !home_dirs.contains(&val) {
                home_dirs.push(val);
            }
        }
    }
    let mut rustup_roots = Vec::new();
    if let Some(rh) = std::env::var_os("RUSTUP_HOME").map(PathBuf::from) {
        rustup_roots.push(rh);
    }
    for home in &home_dirs {
        rustup_roots.push(home.join(".rustup"));
        rustup_roots.push(home.join("rustup"));
        let session_states = home.join(".copilot").join("session-state");
        if let Ok(rd) = fs::read_dir(&session_states) {
            for entry in rd.flatten() {
                rustup_roots.push(
                    entry
                        .path()
                        .join("files")
                        .join("rust-toolchain")
                        .join("rustup"),
                );
            }
        }
    }
    for root in rustup_roots {
        let toolchains = root.join("toolchains");
        if let Ok(rd) = fs::read_dir(&toolchains) {
            let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            entries.sort_by_key(|p| {
                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                (!name.starts_with("stable"), name.to_owned())
            });
            for entry in entries {
                let candidate = entry.join("bin").join(bin_name);
                if let Some(real) = canonical_real_binary(&candidate) {
                    if !real.ends_with("rustup") && !real.ends_with("rustup.exe") {
                        return Some(real);
                    }
                }
            }
        }
    }
    if cfg!(windows) {
        for home in &home_dirs {
            let session_states = home.join(".copilot").join("session-state");
            if let Ok(rd) = fs::read_dir(&session_states) {
                for entry in rd.flatten() {
                    let candidate = entry
                        .path()
                        .join("files")
                        .join("rust-toolchain")
                        .join("cargo")
                        .join("bin")
                        .join("cargo.exe");
                    if let Some(real) = canonical_real_binary(&candidate) {
                        if !real.ends_with("rustup.exe") {
                            return Some(real);
                        }
                    }
                }
            }
        }
    }
    which_executable(bin_name)
        .filter(|real| !real.ends_with("rustup") && !real.ends_with("rustup.exe"))
}

fn canonical_real_binary(candidate: &Path) -> Option<String> {
    if !candidate.is_file() {
        return None;
    }
    let resolved = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let clean = paths::strip_verbatim(resolved);
    let cand_name = candidate
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let clean_name = clean
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !cand_name.starts_with("rustup") && clean_name.starts_with("rustup") {
        return None;
    }
    if clean.is_file() {
        Some(clean.display().to_string())
    } else {
        None
    }
}

pub(super) fn which_executable(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if let Some(real) = canonical_real_binary(&candidate) {
            return Some(real);
        }
    }
    None
}

fn is_node20_binary(path: &str) -> bool {
    StdCommand::new(path)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|v| v.trim().starts_with("v20."))
}

pub fn find_node20_executable() -> Option<String> {
    let bin_name = if cfg!(windows) { "node.exe" } else { "node" };
    if let Some(p) = which_executable(bin_name) {
        if is_node20_binary(&p) {
            return Some(p);
        }
    }
    let mut nvm_roots = Vec::new();
    for var in ["NVM_HOME", "LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME"] {
        if let Some(val) = std::env::var_os(var) {
            let base = PathBuf::from(val);
            nvm_roots.push(base.clone());
            nvm_roots.push(base.join("nvm"));
            nvm_roots.push(base.join(".nvm").join("versions").join("node"));
        }
    }
    let mut candidates = Vec::new();
    for root in nvm_roots {
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("v20.") || name.starts_with("20.") {
                let p1 = entry.path().join(bin_name);
                let p2 = entry.path().join("bin").join(bin_name);
                for cand in [p1, p2] {
                    if let Some(real) = canonical_real_binary(&cand) {
                        if !candidates.contains(&real) {
                            candidates.push(real);
                        }
                    }
                }
            }
        }
    }
    candidates.sort();
    candidates.into_iter().rev().find(|p| is_node20_binary(p))
}

fn is_modern_node_binary(path: &str) -> bool {
    StdCommand::new(path)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|v| {
            let t = v.trim();
            t.starts_with("v24.") || t.starts_with("v22.")
        })
}

pub fn find_modern_node_executable() -> Option<String> {
    let bin_name = if cfg!(windows) { "node.exe" } else { "node" };
    if let Some(p) = which_executable(bin_name) {
        if is_modern_node_binary(&p) {
            return Some(p);
        }
    }
    let mut nvm_roots = Vec::new();
    for var in ["NVM_HOME", "LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME"] {
        if let Some(val) = std::env::var_os(var) {
            let base = PathBuf::from(val);
            nvm_roots.push(base.clone());
            nvm_roots.push(base.join("nvm"));
            nvm_roots.push(base.join(".nvm").join("versions").join("node"));
        }
    }
    let mut candidates = Vec::new();
    for root in nvm_roots {
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("v24.")
                || name.starts_with("24.")
                || name.starts_with("v22.")
                || name.starts_with("22.")
            {
                let p1 = entry.path().join(bin_name);
                let p2 = entry.path().join("bin").join(bin_name);
                for cand in [p1, p2] {
                    if let Some(real) = canonical_real_binary(&cand) {
                        if !candidates.contains(&real) {
                            candidates.push(real);
                        }
                    }
                }
            }
        }
    }
    candidates.sort();
    candidates
        .into_iter()
        .rev()
        .find(|p| is_modern_node_binary(p))
}
