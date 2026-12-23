use crate::shell::environment::which_executable;
use crate::shell::{ShellSession, find_node20_executable};
use crate::state::secure;
use crate::text::Text;
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;

pub fn check_written_file_syntax(target: &Path) -> Option<String> {
    let ext = target
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if ext == "json" {
        if let Ok(raw) = fs::read_to_string(target) {
            if let Err(e) = crate::json::parse(&Text::from(raw.as_str())) {
                return Some(format!(
                    "JSON syntax error in {}: {}",
                    target.display(),
                    e.message
                ));
            }
        }
        return None;
    }
    if matches!(ext.as_str(), "mjs" | "js" | "cjs") {
        let node_bin = find_node20_executable()
            .or_else(|| which_executable(if cfg!(windows) { "node.exe" } else { "node" }))
            .unwrap_or_else(|| "node".to_owned());
        if let Ok(out) = StdCommand::new(&node_bin)
            .arg("--check")
            .arg(target)
            .output()
        {
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                return Some(format!(
                    "JavaScript syntax error in {}: {stderr}",
                    target.display()
                ));
            }
        }
    }
    None
}

pub fn is_protected_agent_edit_path(target: &Path) -> bool {
    let norm = target.display().to_string().replace('\\', "/");
    let lower = norm.to_lowercase();
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    fname == "agent-policy.yml"
        || fname == ".env"
        || (fname.starts_with(".env.") && fname != ".env.example")
        || fname.ends_with(".pem")
        || fname.ends_with(".key")
        || fname.ends_with(".pfx")
        || lower.contains("/.github/workflows/")
        || lower.contains("/vendor/github-agent-contracts/")
}

pub fn apply_surgical_file_edit(
    target: &Path,
    old_str: &str,
    new_str: &str,
    session: &ShellSession,
) -> Result<(usize, usize), String> {
    if old_str.is_empty() {
        return Err("old_str must not be empty".to_owned());
    }
    if is_protected_agent_edit_path(target) {
        return Err(format!(
            "Refusing to edit protected policy, workflow, vendor, or secret file: {}",
            target.display()
        ));
    }
    let meta = fs::symlink_metadata(target)
        .map_err(|e| format!("File not found ({}): {e}", target.display()))?;
    if secure::linked(&meta) {
        return Err("Refusing to edit symbolic link or reparse point".to_owned());
    }
    if !meta.is_file() || meta.len() > 524_288 {
        return Err("Target file must be a regular file under 512 KiB".to_owned());
    }
    let content = fs::read_to_string(target)
        .map_err(|e| format!("Unable to read {}: {e}", target.display()))?;
    let uses_crlf = content.contains("\r\n");
    let (effective_old, effective_new) = if uses_crlf && !old_str.contains("\r\n") {
        (
            old_str.replace('\n', "\r\n"),
            new_str.replace("\r\n", "\n").replace('\n', "\r\n"),
        )
    } else {
        (old_str.to_owned(), new_str.to_owned())
    };
    let match_count = content.matches(&effective_old).count();
    if match_count == 0 {
        return Err(format!(
            "old_str not found in {}; use read_file first to verify exact text",
            target.display()
        ));
    }
    if match_count > 1 {
        return Err(format!(
            "old_str matched {match_count} locations in {}; include more surrounding lines so old_str is unique",
            target.display()
        ));
    }
    let updated = content.replacen(&effective_old, &effective_new, 1);
    let redacted = session
        .redact_text(&updated)
        .map_err(|error| error.message)?;
    session
        .cancellation
        .token()
        .check()
        .map_err(|error| error.message)?;
    fs::write(target, redacted.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", target.display()))?;
    let old_lines = effective_old.lines().count().max(1);
    let new_lines = effective_new.lines().count().max(1);
    Ok((old_lines, new_lines))
}
