use crate::domain;
use crate::json::Value;
use crate::shell::{ConversationTurn, RepoEntry, ShellSession};
use crate::state::secure;
use std::fs;
use std::path::{Path, PathBuf};

impl ShellSession {
    pub fn compact_conversation_history(&mut self, aggressive: bool) -> (usize, usize, usize) {
        let before_count = self.conversation_turns.len();
        let before_chars: usize = self
            .conversation_turns
            .iter()
            .map(|t| t.user.len() + t.tool_summary.len() + t.assistant.len())
            .sum();
        if before_count <= 1 && !aggressive {
            return (before_count, before_count, 0);
        }
        if before_count == 0 {
            return (0, 0, 0);
        }
        let keep_recent = if aggressive {
            0
        } else {
            2.min(before_count - 1)
        };
        let split_at = before_count.saturating_sub(keep_recent);
        let older = &self.conversation_turns[..split_at];
        if older.is_empty() {
            return (before_count, before_count, 0);
        }
        let last_repo = older
            .iter()
            .rev()
            .find_map(|t| t.target_repo.clone())
            .or_else(|| {
                self.conversation_turns
                    .iter()
                    .rev()
                    .find_map(|t| t.target_repo.clone())
            });
        let mut digest_lines = Vec::new();
        for (idx, turn) in older.iter().enumerate() {
            let u_snip: String = turn
                .user
                .lines()
                .next()
                .unwrap_or(&turn.user)
                .chars()
                .take(120)
                .collect();
            let a_snip: String = turn
                .assistant
                .lines()
                .filter(|l| !l.trim().is_empty())
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(180)
                .collect();
            digest_lines.push(format!("{}. Ask: {} -> {}", idx + 1, u_snip, a_snip));
        }
        let digest_turn = ConversationTurn {
            user: format!("[Compacted prior {} turn(s)]", older.len()),
            tool_summary: "context_compacted".to_owned(),
            assistant: digest_lines.join("\n"),
            target_repo: last_repo,
        };
        let mut next_turns = vec![digest_turn];
        next_turns.extend_from_slice(&self.conversation_turns[split_at..]);
        let after_chars: usize = next_turns
            .iter()
            .map(|t| t.user.len() + t.tool_summary.len() + t.assistant.len())
            .sum();
        self.conversation_turns = next_turns;
        let after_count = self.conversation_turns.len();
        (
            before_count,
            after_count,
            before_chars.saturating_sub(after_chars),
        )
    }

    pub(in crate::shell) fn collect_subdirectory_context_hint(
        &mut self,
        accessed_path: &Path,
        repos: &[RepoEntry],
    ) -> Option<String> {
        let base_dir = if accessed_path.is_dir() {
            accessed_path.to_path_buf()
        } else {
            accessed_path.parent()?.to_path_buf()
        };
        let mut candidate_dirs = vec![base_dir.clone()];
        if let Some(repo) = repos
            .iter()
            .find(|r| base_dir.starts_with(Path::new(&r.path)))
        {
            let repo_root = PathBuf::from(&repo.path);
            if repo_root != base_dir {
                candidate_dirs.insert(0, repo_root);
            }
        }
        let mut collected = Vec::new();
        for dir in candidate_dirs {
            if self.loaded_context_hint_dirs.contains(&dir) {
                continue;
            }
            for hint_file in ["AGENTS.md", "CLAUDE.md", ".cursorrules"] {
                let p = dir.join(hint_file);
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if !meta.is_file() || secure::linked(&meta) || meta.len() > 262_144 {
                    continue;
                }
                if let Ok(raw) = fs::read_to_string(&p) {
                    let redacted = match self.redact_text(&raw) {
                        Ok(text) => text,
                        Err(error) => {
                            eprintln!("Skipping context hint: {}", error.message);
                            continue;
                        }
                    };
                    let snippet: String = redacted
                        .lines()
                        .take(24)
                        .collect::<Vec<_>>()
                        .join("\n")
                        .chars()
                        .take(1400)
                        .collect();
                    if !snippet.trim().is_empty() {
                        collected.push(format!(
                            "[Context Hint from {}]\n{}",
                            p.display(),
                            snippet.trim()
                        ));
                        self.loaded_context_hint_dirs.insert(dir.clone());
                        break;
                    }
                }
            }
        }
        if collected.is_empty() {
            None
        } else {
            Some(collected.join("\n\n"))
        }
    }
}

pub(in crate::shell) const NLP_ORCHESTRATOR_SYSTEM_PROMPT: &str = "You are Roster, an autonomous, high-assurance software engineering and repository orchestrator.\n\
You have direct access to native workspace, file-delivery, verification, and GitHub Project v2 Kanban board tools:\n\
- `list_dir`: list files and subdirectories in any workspace path or repository name.\n\
- `read_file`: read line-numbered source/config/doc excerpts from any file.\n\
- `write_file`: create or write any non-protected project file (`index.html`, `css/styles.css`, `js/app.js`, `staticwebapp.config.json`, `infra/main.bicep`, `tests/site.test.mjs`, `HUMAN_ACTION_CHECKLIST.md`, `SECURITY.md`, `README.md`, etc.) directly to disk.\n\
- `edit_file`: surgically replace an exact unique `old_str` with `new_str` in an existing non-protected file.\n\
- `search_text`: search across files in a repository or directory for a pattern.\n\
- `git_inspect`: run read-only Git inspections (`status`, `log`, `branches`, `worktrees`, `ls_files`, `deep_audit`) on any repository.\n\
- `run_check`: read `git_status` or request approval for `node_build`, `node_test`, `cargo_test` or `pytest`. Inspect exit code and output. A request to finish work does not authorize publishing or closing issues.\n\
- `workspace_action`: perform permissioned local Git setup (`git_init`, `git_worktree_add`), filesystem CRUD (`read`, `create`, `write`, `edit`, `delete`), directory management (`mkdir`, `copy`, `move`) and Git inspection (`git_status`). Use `elevated=true` only when the operator explicitly asks for OS elevation; Roster still requests approval, then Windows UAC or Linux/macOS sudo. Never claim Roster is read-only or that a coding seat is required for these local operations.\n\
- `manage_project_board`: inspect a GitHub Project (`list`), or request operator approval for `plan_board`, `create_card` or `move_card`. Moving a card never closes the issue.\n\
- `write_report`: write a Markdown report or file to disk when the user asks to generate, save, or place a report/file.\n\
- `run_roster_command`: run read-only Roster commands (`/fleet list`, `/doctor`, `/status`, `/session`, `/usage`, `/recap`, `/agents show N`, `/settings explain KEY`). For changes, guide the operator to `/settings assist REQUEST` or the dedicated setup command. Do not submit changes or credentials.\n\
- `start_sdlc_delivery`: trigger Roster's 3-seat isolated worktree SDLC pipeline (`planner -> coder -> reviewer`) when the user wants full worktree-isolated code delivery and test verification inside a Git repository.\n\n\
Guidelines:\n\
1. Ground every answer and report in real discovered repository files, manifests, workflows, and git state. Never invent placeholder templates.\n\
2. Use `read_file`, `list_dir`, `search_text`, or `git_inspect` whenever you need file-level evidence before answering, editing, or writing a report. Do not repeat identical tool calls.\n\
3. When asked to build or create files in a repository (such as a website, infrastructure config, test suite, or `HUMAN_ACTION_CHECKLIST.md`), ALWAYS call `write_file` to write the real files to disk on the filesystem rather than only printing code blocks in chat.\n\
4. A GitHub Project reference permits inspection, not changes. Request board changes only when explicitly asked.\n\
5. For a local copy, move, Git initialization or worktree/branch request, call `workspace_action` or let the native dispatcher execute it; never hand the operator shell commands instead of using the available tool. An explicit `for the next ask` scopes setup only; do not start that future implementation. Never claim a write, Git action or test passed unless its tool result confirms it.\n\
6. Treat the active session workspace as authoritative for follow-up Asks unless the operator explicitly names another repository or absolute path. Resolve relative paths and `.` against the selected worktree, not the launch directory. A preserved requested-path alias redirects to the selected worktree; never overwrite the preserved path. Use `list_dir` for directories, not file-read tools.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NlpComplexity {
    Fast,
    Standard,
    Deep,
}

pub fn classify_nlp_complexity(text: &str) -> NlpComplexity {
    let lower = text.trim().to_lowercase();
    let is_deep = regex_lite::Regex::new(
        r"(?i)\b(?:deep\s+architecture\s+review|cryptographic\s+audit|multi-repository\s+security\s+audit|formal\s+verification|--deep\b)\b",
    )
    .is_ok_and(|re| re.is_match(&lower));
    if is_deep {
        return NlpComplexity::Deep;
    }
    let is_standard = lower.len() > 140
        || regex_lite::Regex::new(
            r"(?i)\b(?:edit_file|refactor|implement|compliance|security|sdlc|specification|analyze|analysis|audit|report|design)\b",
        )
        .is_ok_and(|re| re.is_match(&lower));
    if is_standard {
        NlpComplexity::Standard
    } else {
        NlpComplexity::Fast
    }
}

pub fn canonical_tool_call_signature(call_name: &str, args: &Value) -> String {
    let mut pairs = Vec::new();
    if let Some(entries) = domain::members(args) {
        for (k, v) in entries {
            if let Ok(ks) = k.to_utf8() {
                pairs.push((ks, v.json()));
            }
        }
    }
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let joined = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    format!("{}({joined})", call_name.trim().to_lowercase())
}

pub fn extract_requested_deliverable_files(user_text: &str) -> Vec<String> {
    let Ok(re) = regex_lite::Regex::new(
        r"\b((?:[A-Za-z0-9_.-]+/)*[A-Za-z0-9_.-]+\.(?:mjs|js|json|html|css|svg|txt|xml|bicep|md))\b",
    ) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for cap in re.captures_iter(user_text) {
        let Some(m) = cap.get(1) else {
            continue;
        };
        let cand = m
            .as_str()
            .trim_matches(['.', ',', ';', ':', '\'', '"', '`']);
        let lower = cand.to_lowercase();
        if lower.starts_with("dist/")
            || lower.starts_with("http")
            || lower.starts_with("www.")
            || lower.contains("..")
            || lower.ends_with(".com")
            || lower.ends_with(".co.uk")
            || lower.ends_with(".io")
            || lower.ends_with(".net")
            || lower.ends_with(".org")
            || lower.ends_with(".xyz")
            || lower.ends_with(".dev")
            || lower.ends_with(".app")
            || matches!(
                lower.as_str(),
                "agent-policy.yml"
                    | "roster-policy-note.md"
                    | "roster.config.example.yml"
                    | "namecheap.com"
            )
            || crate::planning::forbidden_write(cand)
        {
            continue;
        }
        if !files.contains(&cand.to_owned()) {
            files.push(cand.to_owned());
        }
    }
    files
}

pub fn extract_referenced_project_number(user_text: &str) -> Option<u64> {
    if let Ok(re) =
        regex_lite::Regex::new(r"(?i)(?:project\s*#?\s*|project_number\s*=\s*)([1-9][0-9]*)")
    {
        if let Some(cap) = re.captures(user_text) {
            if let Some(m) = cap.get(1) {
                if let Ok(n) = m.as_str().parse::<u64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

pub fn estimate_messages_tokens(messages: &[Value]) -> u64 {
    let total_chars: usize = messages.iter().map(|m| m.json().len()).sum();
    (total_chars as u64).div_ceil(4)
}

pub fn compact_nlp_messages(messages: &mut [Value], context_max: u64) -> usize {
    let tool_indices = messages
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| domain::is_text(m.get("role"), "tool").then_some(idx))
        .collect::<Vec<_>>();
    let (threshold, max_tools, keep_recent_cap) = if context_max <= 16_384 {
        ((context_max / 2).clamp(4096, 20_000), 4_usize, 2_usize)
    } else {
        ((context_max / 3).clamp(24_000, 72_000), 16_usize, 12_usize)
    };
    if tool_indices.len() <= keep_recent_cap
        || (tool_indices.len() <= max_tools && estimate_messages_tokens(messages) <= threshold)
    {
        return 0;
    }
    let prune_slice = &tool_indices[..tool_indices.len() - keep_recent_cap];
    let mut pruned_count = 0_usize;
    for &idx in prune_slice {
        if let Some(msg) = messages.get_mut(idx) {
            if let Some(content) = msg
                .get("content")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
            {
                if content.len() > 600 && !content.starts_with("[Pruned tool output") {
                    let head: String = content.chars().take(240).collect();
                    let summary = format!(
                        "[Pruned tool output ({} chars): {} ...]",
                        content.len(),
                        head.replace('\n', " ")
                    );
                    let _ = domain::put(msg, "content", Value::string(&summary));
                    pruned_count += 1;
                }
            }
        }
    }
    pruned_count
}
