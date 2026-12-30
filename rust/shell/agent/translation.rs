use crate::json::Value;
use crate::shell::chat::{TextTask, text_request};
use crate::shell::configuration::model_settings_explain;
use crate::shell::workspace::wants_html_report;
use crate::shell::{ShellSession, commands};
use crate::state::secure;
use crate::text::Text;
use crate::{Error, domain};
use std::fs;
use std::path::Path;

impl ShellSession {
    pub(in crate::shell) async fn translate_natural_language_with_llm(
        &mut self,
        text: &str,
        root: &Path,
    ) -> Result<Option<NaturalLanguageTranslation>, Error> {
        if !self.has_configured_endpoint() {
            return Ok(None);
        }
        let has_git = root.join(".git").exists();
        let repo_files = collect_workspace_file_map(root);
        let prompt = Value::object(vec![
            ("user_input", Value::string(text)),
            ("cwd", Value::string(&root.display().to_string())),
            ("is_git_repo", Value::Boolean(has_git)),
            (
                "workspace_files",
                Value::Array(repo_files.iter().map(|f| Value::string(f)).collect()),
            ),
        ])
        .json();
        let request = text_request(
            "Translate the user's natural-language request into a single JSON object (no markdown fences) with keys:\n- \"intent\": one of \"command\", \"workspace_inventory\", \"direct_file_task\", \"question\", or \"delivery_task\"\n- \"command\": read-only slash command if intent==\"command\" (\"/fleet list\", \"/doctor\", \"/status\", \"/usage\", \"/recap\", \"/agents\", \"/settings\", \"/settings explain KEY\")\n- \"outcome\": concise single-sentence imperative software delivery outcome\n- \"target_file\": relative filename (e.g. \"SUMMARY.md\") if creating/writing a file\n- \"files\": array of 1 to 6 relative file paths in scope\n- \"checks\": array of 1 to 3 concrete observable acceptance checks",
            &prompt,
        );
        let response = self.complete_text(TextTask::Translation, &request).await?;
        Ok(response.and_then(|content| {
            parse_natural_language_translation_json(&content, text, has_git, &repo_files)
        }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NaturalLanguageTranslation {
    ShellCommand {
        command: String,
        reason: String,
    },
    WorkspaceInventory,
    DirectFileTask {
        target_file: String,
        summary: String,
    },
    Question {
        question: String,
        files: Vec<String>,
    },
    DeliveryTask {
        structured_ask: String,
        outcome: String,
        files: Vec<String>,
        checks: Vec<String>,
    },
}

pub(in crate::shell) fn model_read_only_command(command: &str) -> bool {
    if model_settings_explain(command) {
        return true;
    }
    if matches!(
        command,
        "/status"
            | "/session"
            | "/session status"
            | "/session --json"
            | "/session status --json"
            | "/session --json status"
            | "/usage"
            | "/context"
            | "/help"
            | "/recap"
            | "/worktrees"
            | "/checkpoints"
            | "/permissions"
            | "/fleet list"
            | "/queue list"
            | "/steer list"
            | "/doctor"
            | "/model"
            | "/agents"
            | "/agents status"
            | "/agents tree"
            | "/agents --json"
            | "/agents status --json"
            | "/agents tree --json"
            | "/processes"
            | "/processes --json"
            | "/settings"
            | "/settings status"
            | "/settings list"
            | "/settings list --json"
            | "/settings path"
            | "/settings --json"
            | "/settings status --json"
            | "/history"
            | "/queue list --json"
            | "/steer list --json"
    ) {
        return true;
    }
    if let Some(query) = command.strip_prefix("/history search ") {
        return !query.trim().is_empty()
            && query.len() <= 120
            && !query.chars().any(char::is_control);
    }
    if let Some(args) = command
        .strip_prefix("/agents show ")
        .or_else(|| command.strip_prefix("/processes show "))
    {
        if command.chars().any(char::is_control) {
            return false;
        }
        let mut words = args.split_ascii_whitespace();
        return words
            .next()
            .is_some_and(|number| crate::start::parse_issue_number(number).is_ok())
            && matches!(words.next(), None | Some("--json"))
            && words.next().is_none();
    }
    let mut words = command.split_whitespace();
    match (words.next(), words.next(), words.next()) {
        (Some("/queue" | "/steer"), Some("show"), Some(number)) => {
            number
                .parse::<usize>()
                .is_ok_and(|number| (1..=16).contains(&number))
                && words.next().is_none()
        }
        _ => false,
    }
}

pub(in crate::shell) fn is_direct_file_creation_request(text: &str) -> bool {
    let has_verb = regex_lite::Regex::new(
        r"(?i)\b(?:make|write|create|generate|save|place|put|produce|export|draft)\b",
    )
    .is_ok_and(|re| re.is_match(text));
    let has_noun = regex_lite::Regex::new(
        r"(?i)\b(?:markdown|\.md\b|file|report|document|checklist|guide|summary|notes?|txt|json|yaml|yml)\b",
    )
    .is_ok_and(|re| re.is_match(text));
    has_verb && has_noun
}

pub(in crate::shell) fn collect_workspace_file_map(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let skip_dirs = [
        ".git",
        ".roster",
        ".roster-state",
        ".worktrees",
        "target",
        "node_modules",
        "vendor",
        "AppData",
        "Application Data",
        "Local Settings",
        "3D Objects",
        "Contacts",
        "Desktop",
        "Documents",
        "Downloads",
        "Favorites",
        "Links",
        "Music",
        "OneDrive",
        "Pictures",
        "Saved Games",
        "Searches",
        "Videos",
        ".cargo",
        ".rustup",
        ".nvm",
    ];
    fn walk_rel(base: &Path, dir: &Path, depth: usize, skip_dirs: &[&str], out: &mut Vec<String>) {
        if out.len() >= 48 || depth > 2 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
        entries.sort();
        for p in entries {
            if out.len() >= 48 {
                break;
            }
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with('.') || skip_dirs.iter().any(|s| s.eq_ignore_ascii_case(name)) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if secure::linked(&meta) {
                continue;
            }
            if meta.is_file() {
                if let Ok(rel) = p.strip_prefix(base) {
                    let norm = rel.to_string_lossy().replace('\\', "/");
                    if !crate::planning::forbidden_read(&norm)
                        && !crate::execution::policy::managed(&norm)
                        && crate::execution::policy::scope_expansion_file(&norm)
                        && crate::planning::task::allowed_file(&Value::string(&norm)).is_ok()
                    {
                        out.push(norm);
                    }
                }
            } else if meta.is_dir() {
                walk_rel(base, &p, depth + 1, skip_dirs, out);
            }
        }
    }
    walk_rel(root, root, 0, &skip_dirs, &mut files);
    files
}

pub fn parse_natural_language_translation_json(
    raw: &str,
    original_ask: &str,
    has_git: bool,
    workspace_files: &[String],
) -> Option<NaturalLanguageTranslation> {
    let trimmed = raw.trim();
    let json_slice = if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            &trimmed[start..=end]
        } else {
            return None;
        }
    } else {
        return None;
    };
    let parsed = crate::json::parse(&Text::from(json_slice)).ok()?;
    let intent = parsed
        .get("intent")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .unwrap_or_default();
    match intent.as_str() {
        "command" => {
            let cmd = parsed
                .get("command")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())?
                .trim()
                .to_owned();
            if !cmd.starts_with('/') {
                return None;
            }
            let cmd_name = cmd[1..].split_whitespace().next().unwrap_or("");
            let known = commands()
                .iter()
                .any(|c| c.name == cmd_name || c.aliases.contains(&cmd_name));
            if !known {
                return None;
            }
            Some(NaturalLanguageTranslation::ShellCommand {
                command: cmd,
                reason: "LLM command translation".to_owned(),
            })
        }
        "workspace_inventory" => Some(NaturalLanguageTranslation::WorkspaceInventory),
        "direct_file_task" if !has_git => {
            let target_file = parsed
                .get("target_file")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "OUTPUT.md".to_owned());
            let summary = parsed
                .get("outcome")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| original_ask.to_owned());
            Some(NaturalLanguageTranslation::DirectFileTask {
                target_file,
                summary,
            })
        }
        "question" => {
            let mut files = parsed
                .get("files")
                .and_then(domain::items)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_string()?.to_utf8().ok())
                        .filter(|f| {
                            crate::planning::task::allowed_file(&Value::string(f)).is_ok()
                                && !crate::planning::forbidden_read(f)
                                && !crate::execution::policy::managed(f)
                        })
                        .take(6)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if files.is_empty() {
                files = workspace_files.iter().take(4).cloned().collect();
            }
            if files.is_empty() {
                return None;
            }
            Some(NaturalLanguageTranslation::Question {
                question: original_ask.to_owned(),
                files,
            })
        }
        "delivery_task" | "task" | "direct_file_task" => {
            let outcome = parsed
                .get("outcome")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    original_ask
                        .lines()
                        .next()
                        .unwrap_or(original_ask)
                        .to_owned()
                });
            let target_file = parsed
                .get("target_file")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.trim().is_empty());
            if !has_git {
                return Some(NaturalLanguageTranslation::DirectFileTask {
                    target_file: target_file.unwrap_or_else(|| "OUTPUT.md".to_owned()),
                    summary: outcome,
                });
            }
            let mut files = parsed
                .get("files")
                .and_then(domain::items)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_string()?.to_utf8().ok())
                        .filter_map(|f| {
                            crate::planning::task::allowed_file(&Value::string(&f)).ok()
                        })
                        .take(8)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if wants_html_report(original_ask) {
                let html_file = target_file
                    .as_deref()
                    .filter(|f| f.to_lowercase().ends_with(".html"))
                    .and_then(|f| crate::planning::task::allowed_file(&Value::string(f)).ok())
                    .or_else(|| {
                        files
                            .iter()
                            .find(|f| f.to_lowercase().ends_with(".html"))
                            .cloned()
                    })
                    .unwrap_or_else(|| "REPOSITORY_REPORT.html".to_owned());
                files = vec![html_file];
            }
            if files.is_empty() {
                if let Some(ref tf) = target_file {
                    if let Ok(valid) = crate::planning::task::allowed_file(&Value::string(tf)) {
                        files.push(valid);
                    }
                }
            }
            if files.is_empty() {
                if workspace_files.iter().any(|f| f == "README.md") {
                    files.push("README.md".to_owned());
                } else if let Some(first) = workspace_files.first() {
                    files.push(first.clone());
                }
            }
            if files.is_empty() {
                return None;
            }
            let mut checks = parsed
                .get("checks")
                .and_then(domain::items)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_string()?.to_utf8().ok())
                        .map(|c| c.replace('`', ""))
                        .filter(|c| !c.trim().is_empty())
                        .take(4)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if checks.is_empty() {
                checks.push(format!("{} is updated to satisfy: {}", files[0], outcome));
            }
            let file_bullets = files
                .iter()
                .map(|f| format!("- `{f}`"))
                .collect::<Vec<_>>()
                .join("\n");
            let check_bullets = checks
                .iter()
                .map(|c| format!("- {c}"))
                .collect::<Vec<_>>()
                .join("\n");
            let structured_ask = format!(
                "{outcome}\n\nOriginal request: {original_ask}\n\n## Allowed Files\n{file_bullets}\n\n## Acceptance checks\n{check_bullets}"
            );
            Some(NaturalLanguageTranslation::DeliveryTask {
                structured_ask,
                outcome,
                files,
                checks,
            })
        }
        _ => None,
    }
}
