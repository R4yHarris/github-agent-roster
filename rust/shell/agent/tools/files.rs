use super::super::edit::{apply_surgical_file_edit, check_written_file_syntax};
use super::{TurnInput, str_arg};
use crate::domain;
use crate::json::Value;
use crate::shell::workspace::in_requested_directory;
use crate::shell::{
    RepoEntry, ShellSession, render_markdown_as_html_report, resolve_agent_path,
    resolve_inventory_target_path,
};
use crate::state::secure;
use std::fs;
use std::path::{Path, PathBuf};

impl ShellSession {
    pub(super) fn tool_list_dir(&mut self, args: &Value, repos: &[RepoEntry]) -> String {
        let raw_path = str_arg(args, "path");
        let target = resolve_agent_path(
            if raw_path.is_empty() { "." } else { &raw_path },
            &self.cwd,
            repos,
            &self.environment,
        );
        if let Err(error) = self.authorize_read(&target) {
            return self.block_tool(error);
        }
        let Ok(rd) = fs::read_dir(&target) else {
            return Value::object(vec![(
                "error",
                Value::string(&format!("Directory not found: {}", target.display())),
            )])
            .json();
        };
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for entry in rd.flatten().take(100) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" || name == "node_modules" || name == "target" {
                continue;
            }

            if let Ok(meta) = entry.metadata() {
                if meta.is_dir() {
                    dirs.push(format!("[dir]  {name}/"));
                } else {
                    files.push(format!("[file] {name} ({} B)", meta.len()));
                }
            }
        }
        dirs.sort();
        files.sort();
        dirs.extend(files);
        let mut fields = vec![
            ("path", Value::string(&target.display().to_string())),
            ("entries", Value::string(&dirs.join("\n"))),
        ];
        if let Some(hint) = self.collect_subdirectory_context_hint(&target, repos) {
            fields.push(("context_hint", Value::string(&hint)));
        }
        Value::object(fields).json()
    }

    pub(super) fn tool_read_file(&mut self, args: &Value, repos: &[RepoEntry]) -> String {
        let raw_path = str_arg(args, "path");
        if raw_path.is_empty() {
            return Value::object(vec![("error", Value::string("Missing path"))]).json();
        }
        let target = resolve_agent_path(&raw_path, &self.cwd, repos, &self.environment);
        let fname = target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        if (fname == ".env" || (fname.starts_with(".env.") && fname != ".env.example"))
            || fname.ends_with(".pem")
            || fname.ends_with(".key")
            || fname.ends_with(".pfx")
            || fname.contains("firebase-adminsdk")
        {
            return Value::object(vec![(
                "error",
                Value::string(
                    "Refusing to read secret/credential file contents; inspect filename only",
                ),
            )])
            .json();
        }
        if let Err(error) = self.authorize_read(&target) {
            return self.block_tool(error);
        }
        let start_line = domain::safe_integer(args.get("start_line"))
            .unwrap_or(1)
            .max(1) as usize;
        let max_lines = domain::safe_integer(args.get("max_lines"))
            .unwrap_or(300)
            .clamp(1, 400) as usize;
        let Ok(raw_text) = fs::read_to_string(&target) else {
            return Value::object(vec![(
                "error",
                Value::string(&format!("Cannot read file: {}", target.display())),
            )])
            .json();
        };
        let redacted = match self.redact_text(&raw_text) {
            Ok(text) => text,
            Err(error) => return self.block_tool(error),
        };
        let lines = redacted
            .lines()
            .enumerate()
            .skip(start_line - 1)
            .take(max_lines)
            .map(|(i, l)| format!("{}: {l}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let clipped: String = lines.chars().take(24_000).collect();
        let mut fields = vec![
            ("path", Value::string(&target.display().to_string())),
            ("excerpt", Value::string(&clipped)),
        ];
        if let Some(hint) = self.collect_subdirectory_context_hint(&target, repos) {
            fields.push(("context_hint", Value::string(&hint)));
        }
        Value::object(fields).json()
    }

    pub(super) fn tool_edit_file(
        &mut self,
        args: &Value,
        repos: &[RepoEntry],
        wrote_files: &mut Vec<PathBuf>,
    ) -> String {
        let raw_path = str_arg(args, "path");
        let old_str = args
            .get("old_str")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let new_str = args
            .get("new_str")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        if raw_path.is_empty() || old_str.is_empty() {
            return Value::object(vec![(
                "error",
                Value::string("edit_file requires non-empty path and old_str"),
            )])
            .json();
        }
        let target = resolve_agent_path(&raw_path, &self.cwd, repos, &self.environment);
        if let Err(error) = self.authorize_write(&target) {
            return self.block_tool(error);
        }
        match apply_surgical_file_edit(&target, &old_str, &new_str, self) {
            Ok((old_lines, new_lines)) => {
                if !wrote_files.contains(&target) {
                    wrote_files.push(target.clone());
                }
                let mut fields = vec![
                    ("edited", Value::string(&target.display().to_string())),
                    ("replaced_lines", Value::Number(old_lines as f64)),
                    ("inserted_lines", Value::Number(new_lines as f64)),
                ];
                if let Some(syn_err) = check_written_file_syntax(&target) {
                    fields.push(("syntax_error", Value::string(&syn_err)));
                }
                if let Some(hint) = self.collect_subdirectory_context_hint(&target, repos) {
                    fields.push(("context_hint", Value::string(&hint)));
                }
                Value::object(fields).json()
            }
            Err(err_msg) => Value::object(vec![("error", Value::string(&err_msg))]).json(),
        }
    }

    pub(super) fn tool_search_text(&mut self, args: &Value, repos: &[RepoEntry]) -> String {
        let raw_path = str_arg(args, "path");
        let pattern = str_arg(args, "pattern");
        if pattern.is_empty() {
            return Value::object(vec![("error", Value::string("Missing pattern"))]).json();
        }
        let target = resolve_agent_path(
            if raw_path.is_empty() { "." } else { &raw_path },
            &self.cwd,
            repos,
            &self.environment,
        );
        if let Err(error) = self.authorize_read(&target) {
            return self.block_tool(error);
        }
        let re = regex_lite::Regex::new(&format!("(?i){pattern}"))
            .or_else(|_| regex_lite::Regex::new(&format!("(?i){}", regex_lite::escape(&pattern))));
        let Ok(re) = re else {
            return Value::object(vec![("error", Value::string("Invalid search pattern"))]).json();
        };
        let mut matches = Vec::new();
        let mut files_scanned = 0_usize;
        fn search_walk(
            base: &Path,
            dir: &Path,
            depth: usize,
            re: &regex_lite::Regex,
            files_scanned: &mut usize,
            matches: &mut Vec<String>,
            authorize: &mut dyn FnMut(&Path) -> Result<(), crate::Error>,
        ) -> Result<(), crate::Error> {
            if *files_scanned >= 150 || matches.len() >= 40 || depth > 4 {
                return Ok(());
            }
            let Ok(rd) = fs::read_dir(dir) else {
                return Ok(());
            };
            for entry in rd.flatten() {
                if *files_scanned >= 150 || matches.len() >= 40 {
                    break;
                }
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.')
                    || matches!(
                        name.as_str(),
                        "node_modules" | "target" | "vendor" | "bin" | "obj" | "dist"
                    )
                {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if secure::linked(&meta) {
                    continue;
                }
                if meta.is_dir() {
                    search_walk(base, &p, depth + 1, re, files_scanned, matches, authorize)?;
                } else if meta.is_file() && meta.len() <= 262_144 {
                    *files_scanned += 1;
                    authorize(&p)?;
                    if let Ok(content) = fs::read_to_string(&p) {
                        let rel = p.strip_prefix(base).unwrap_or(&p).display().to_string();
                        for (idx, line) in content.lines().enumerate() {
                            if re.is_match(line) {
                                let snip: String = line.trim().chars().take(160).collect();
                                matches.push(format!("{rel}:{}: {snip}", idx + 1));
                                if matches.len() >= 40 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        if let Err(error) = search_walk(
            &target,
            &target,
            0,
            &re,
            &mut files_scanned,
            &mut matches,
            &mut |path| self.authorize_read(path),
        ) {
            return self.block_tool(error);
        }
        let redacted = match self.redact_text(&matches.join("\n")) {
            Ok(text) => text,
            Err(error) => return self.block_tool(error),
        };
        Value::object(vec![
            ("root", Value::string(&target.display().to_string())),
            ("matches", Value::string(&redacted)),
        ])
        .json()
    }

    pub(super) fn tool_write_file(
        &mut self,
        args: &Value,
        repos: &[RepoEntry],
        wrote_files: &mut Vec<PathBuf>,
    ) -> String {
        let raw_path = str_arg(args, "path");
        let content = args
            .get("content")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        if raw_path.is_empty() || content.is_empty() {
            return Value::object(vec![(
                "error",
                Value::string("write_file requires non-empty path and content"),
            )])
            .json();
        }
        let target_path = resolve_agent_path(&raw_path, &self.cwd, repos, &self.environment);
        self.write_tool_output(target_path, &content, wrote_files, true)
    }

    pub(super) fn tool_write_report(
        &mut self,
        args: &Value,
        input: &TurnInput<'_>,
        wrote_files: &mut Vec<PathBuf>,
    ) -> String {
        let repos = &input.repos;
        let matched_repos = &input.matched_repos;
        let user_text = input.user_text;
        let raw_path = str_arg(args, "path");
        let content = str_arg(args, "content");
        if content.is_empty() {
            return Value::object(vec![("error", Value::string("Empty content"))]).json();
        }
        let target_path = if raw_path.is_empty() {
            resolve_inventory_target_path(user_text, &self.cwd, &self.environment)
        } else {
            resolve_agent_path(&raw_path, &self.cwd, repos, &self.environment)
        };
        let target_path =
            in_requested_directory(target_path, user_text, matched_repos, "REPORT.md");
        let formatted_content = if target_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
        {
            let repo_label = matched_repos
                .first()
                .map(|r| r.name.as_str())
                .unwrap_or("Repository");
            render_markdown_as_html_report(repo_label, &content, "")
        } else {
            content
        };
        self.write_tool_output(target_path, &formatted_content, wrote_files, false)
    }

    fn write_tool_output(
        &mut self,
        target: PathBuf,
        content: &str,
        files: &mut Vec<PathBuf>,
        check_syntax: bool,
    ) -> String {
        let body = match self.write_text_output(&target, content) {
            Ok(body) => body,
            Err(error) => return self.block_tool(error),
        };
        let mut fields = vec![
            ("written", Value::string(&target.display().to_string())),
            ("bytes", Value::Number(body.len() as f64)),
        ];
        if check_syntax {
            if let Some(error) = check_written_file_syntax(&target) {
                fields.push(("syntax_error", Value::string(&error)));
            }
        }
        if !files.contains(&target) {
            files.push(target);
        }
        Value::object(fields).json()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn read_rules_gate_list_search_and_preserve_secret_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "roster-read-permissions-{}",
            crate::state::files::nonce()?
        ));
        let project = root.join("project");
        let source = project.join("src");
        crate::state::files::create_private_directories(&source)?;
        fs::write(source.join("lib.rs"), "permission proof")?;
        fs::write(project.join("agent-policy.yml"), "policy body")?;
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        let mut session = ShellSession::new(&project, &root, &env, false)?;
        let args = |path: &str| Value::object(vec![("path", Value::string(path))]);
        assert!(
            session
                .tool_read_file(&args(".env"), &[])
                .contains("Refusing to read secret/credential file contents")
        );
        assert!(session.blocked_tool.is_none());
        let policy = session.tool_read_file(
            &args(&project.join("agent-policy.yml").to_string_lossy()),
            &[],
        );
        assert!(
            policy.contains("policy body"),
            "{policy} {:?}",
            session.blocked_tool
        );
        session.handle_permissions_command("deny Read(src/**) --scope session")?;
        assert!(session.tool_list_dir(&args("src"), &[]).is_empty());
        assert!(
            session
                .blocked_tool
                .as_ref()
                .is_some_and(|error| error.message.contains("Denied"))
        );
        session.blocked_tool = None;
        let search = Value::object(vec![
            ("path", Value::string(".")),
            ("pattern", Value::string("permission")),
        ]);
        assert!(session.tool_search_text(&search, &[]).is_empty());
        assert!(
            session
                .blocked_tool
                .as_ref()
                .is_some_and(|error| error.message.contains("Denied"))
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
