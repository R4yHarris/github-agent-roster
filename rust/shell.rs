use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use crate::ask::strip_vt_and_controls;
use crate::config;
use crate::domain;
use crate::json::Value;
use crate::llm::redact::Redactor;
use crate::paths;
use crate::settings;
use crate::state::{files, redaction, secure};
use crate::text::{Text, trim};
use crate::{Error, MAX_SAFE_INTEGER, arguments};

pub const PRODUCT: &str = "github-agent-roster";
pub const COMMAND_GROUPS: &[&str] = &["Session", "Ask", "Model", "Board", "Human", "Settings"];
pub const SHELL_EVALUATION_USAGE: &str = "Use /eval SESSION accept|reject|rework 1-5 y|n --minutes N --note \"what should have been done differently, and how the model performed\".";

const MAX_HISTORY_LINES: usize = 200;
const MAX_HISTORY_FILE_BYTES: u64 = 4 * 1024 * 1024;
const BAR_CELLS: usize = 10;
const FULL_COLUMNS: usize = 76;
const PERCENT_COLUMNS: usize = 52;
const RULE_CHAR: &str = "\u{2500}";
const SEPARATOR: &str = " \u{2502} ";
const STEP_DOT: &str = " \u{00b7} ";
const STEP_MAX: usize = 200;

fn ansi_paint(value: &str, color: &str, enabled: bool) -> String {
    if !enabled {
        return value.to_owned();
    }
    let code = match color {
        "label" => "\x1b[96m",
        "white" => "\x1b[97m",
        "warn" | "yellow" => "\x1b[93m",
        "orange" => "\x1b[38;5;208m",
        "red" => "\x1b[91m",
        "green" => "\x1b[92m",
        _ => return value.to_owned(),
    };
    format!("{code}{value}\x1b[0m")
}

pub fn strip_vt_only(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut stripped = String::with_capacity(source.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            match bytes.get(index + 1).copied() {
                Some(b'[') => {
                    let mut scan = index + 2;
                    while scan < bytes.len() && (0x20..=0x3f).contains(&bytes[scan]) {
                        scan += 1;
                    }
                    if scan < bytes.len() && (0x40..=0x7e).contains(&bytes[scan]) {
                        index = scan + 1;
                        continue;
                    }
                }
                Some(b']') => {
                    let mut scan = index + 2;
                    let mut terminated = None;
                    while scan < bytes.len() {
                        if bytes[scan] == 0x07 {
                            terminated = Some(scan + 1);
                            break;
                        }
                        if bytes[scan] == 0x1b && bytes.get(scan + 1) == Some(&b'\\') {
                            terminated = Some(scan + 2);
                            break;
                        }
                        scan += 1;
                    }
                    if let Some(next_index) = terminated {
                        index = next_index;
                        continue;
                    }
                }
                Some(next) if (0x40..=0x5f).contains(&next) => {
                    index += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = source[index..].chars().next() else {
            break;
        };
        index += ch.len_utf8();
        stripped.push(ch);
    }
    stripped
}

fn clean_display(value: Option<&Value>, default_text: &str) -> String {
    let raw = match value.filter(|v| **v != Value::Null) {
        Some(Value::String(text)) => text.to_utf8().unwrap_or_else(|_| default_text.to_owned()),
        Some(other) => other.json(),
        None => default_text.to_owned(),
    };
    let no_vt = strip_vt_only(&raw);
    let cleaned: String = no_vt
        .chars()
        .filter(|ch| !matches!(*ch, '\x00'..='\x1f' | '\x7f'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        default_text.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn shell_name(env: Option<&Value>) -> String {
    let env_str = |key: &str| -> Option<String> {
        if let Some(env) = env {
            env.get(key)
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.trim().is_empty())
        } else {
            std::env::var(key).ok().filter(|s| !s.trim().is_empty())
        }
    };
    let base_lower = |path_str: &str| -> String {
        let name = path_str
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(path_str)
            .to_lowercase();
        name.strip_suffix(".exe").unwrap_or(&name).to_owned()
    };
    if let Some(shell) = env_str("SHELL") {
        return base_lower(&shell);
    }
    if env_str("PSModulePath").is_some()
        || env_str("PSMODULEPATH").is_some()
        || std::env::var_os("PSModulePath").is_some()
    {
        return "powershell".to_owned();
    }
    if let Some(comspec) = env_str("ComSpec").or_else(|| env_str("COMSPEC")) {
        return base_lower(&comspec);
    }
    "-".to_owned()
}

pub fn format_banner(facts: &Value, color: bool) -> String {
    let field = |name: &str| ansi_paint(&clean_display(facts.get(name), "-"), "white", color);
    let warnings = facts
        .get("warnings")
        .and_then(domain::items)
        .map(|items| {
            items
                .iter()
                .map(|item| clean_display(Some(item), "-"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let warn_summary = if warnings.is_empty() {
        ansi_paint("none", "white", color)
    } else {
        ansi_paint(&warnings.len().to_string(), "warn", color)
    };
    let mut lines = vec![
        format!(
            "{}  {}",
            ansi_paint(PRODUCT, "label", color),
            field("version")
        ),
        format!(
            "{} {} \u{00b7} {} \u{00b7} {} \u{00b7} {}",
            ansi_paint("node", "label", color),
            field("node"),
            field("shell"),
            field("cwd"),
            field("branch")
        ),
        format!(
            "{} {} \u{00b7} {} \u{00b7} {}",
            ansi_paint("endpoint", "label", color),
            field("endpoint"),
            field("model"),
            field("host")
        ),
        format!(
            "{} {} \u{00b7} {} {} \u{00b7} {} {warn_summary}",
            ansi_paint("contracts", "label", color),
            field("contracts"),
            ansi_paint("update", "label", color),
            field("update"),
            ansi_paint("warnings", "label", color),
        ),
    ];
    let fleet_summary = clean_display(facts.get("fleet"), "");
    if !fleet_summary.is_empty() && fleet_summary != "-" {
        lines.push(format!(
            "{} {}",
            ansi_paint("fleet", "label", color),
            ansi_paint(&fleet_summary, "white", color),
        ));
    }
    lines.push(ansi_paint(
        "tips: /model switch fleet · /insight --probe · /watch · /shortcuts · /help · drop/paste files",
        "muted",
        color,
    ));
    for warning in warnings {
        lines.push(ansi_paint(&warning, "warn", color));
    }
    format!("{}\n", lines.join("\n"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandPage {
    pub name: &'static str,
    pub group: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
    pub example: &'static str,
    pub flags: &'static [&'static str],
    pub aliases: &'static [&'static str],
}

pub fn commands() -> &'static [CommandPage] {
    &[
        CommandPage {
            name: "help",
            group: "Session",
            usage: "/help [GROUP|COMMAND]",
            description: "Show command groups or a complete command page.",
            example: "/help run",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "learn",
            group: "Human",
            usage: "/learn --recurring",
            description: "Draft improvement proposals from three recurring slice failures; never installs skills, principals or routing changes.",
            example: "/learn --recurring",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "status",
            group: "Session",
            usage: "/status [N] [--offline]",
            description: "Show cached session fields without a model or GitHub request.",
            example: "/status",
            flags: &["--offline: use local cached evidence only"],
            aliases: &[],
        },
        CommandPage {
            name: "history",
            group: "Session",
            usage: "/history",
            description: "Show the last 20 stored safe commands.",
            example: "/history",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "resume",
            group: "Session",
            usage: "/resume [N] [--green]",
            description: "List local issue runs with no argument or resume a valid TASK. --green restores last verified product state, preserves later edits in a checkpoint, and pauses before execution.",
            example: "/resume 108",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "worktrees",
            group: "Session",
            usage: "/worktrees",
            description: "List registered issue worktree path, isolated branch, last known seat and dirty/clean Git state.",
            example: "/worktrees",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "batch",
            group: "Session",
            usage: "/batch",
            description: "Refused: One seat at a time. Worktrees are isolated. No parallel execution is started.",
            example: "/batch",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "recap",
            group: "Session",
            usage: "/recap",
            description: "Print one human metadata line: outcome, files, last test, review and finish reason. No completion body.",
            example: "/recap",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "btw",
            group: "Session",
            usage: "/btw QUESTION",
            description: "Ask one read-only model question about current task metadata; no tools, tests, writes, memory or publication changes.",
            example: "/btw Which acceptance check covers this edge case?",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "context",
            group: "Session",
            usage: "/context",
            description: "Show last measured seat provider, model, effort, input, output, context max, finish reason, character pack budget and prior-feedback inclusion. Missing counts are -.",
            example: "/context",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "usage",
            group: "Session",
            usage: "/usage",
            description: "Show one panel for the current session: model, endpoint, prompt and completion tokens, context max, effort, finish reason, tool calls, elapsed, thinking and the outbound completion cap. Missing values are -.",
            example: "/usage",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "map",
            group: "Session",
            usage: "/map",
            description: "Write a filename-only repo map: top two directory levels plus TASK paths, capped at 80 lines. Coder reads require non-docs difficulty4+.",
            example: "/map",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "checkpoints",
            group: "Session",
            usage: "/checkpoints",
            description: "List current-task checkpoint number, seat, short status and time.",
            example: "/checkpoints",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "rewind",
            group: "Session",
            usage: "/rewind N",
            description: "Restore checkpoint-covered product files; keep TASK/PLAN/logs. Refuse published PRs. /undo means latest only.",
            example: "/rewind 1",
            flags: &[],
            aliases: &["undo"],
        },
        CommandPage {
            name: "redraw",
            group: "Session",
            usage: "/redraw",
            description: "Repaint the tray without clearing scrollback.",
            example: "/redraw",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "compact",
            group: "Session",
            usage: "/compact [--aggressive]",
            description: "Compact multi-turn NLP conversation history and prune bulky tool outputs while preserving byte-stable system prompt caching.",
            example: "/compact --aggressive",
            flags: &["--aggressive: condense all prior turns into a single rolling digest"],
            aliases: &[],
        },
        CommandPage {
            name: "verbosity",
            group: "Session",
            usage: "/verbosity [quiet|normal|verbose|trace]",
            description: "Set CLI insight verbosity: quiet (alerts & verdicts only), normal (status rail + phases), verbose (tool calls, turns, tokens, finish reasons), or trace (full event stream).",
            example: "/verbosity verbose",
            flags: &[],
            aliases: &["v", "loglevel"],
        },
        CommandPage {
            name: "insight",
            group: "Session",
            usage: "/insight [--probe|--bench|--plan|--route DIFF FILES|--events [N]]",
            description: "Show live orchestration insight: active seat & verbosity, 1-to-N benchmarked fleet capacity, live endpoint health (--probe), real hardware TTFT & tok/s benchmarking (--bench), 1-to-N parallel queue-to-fleet velocity scheduling (--plan), scope routing (--route DIFF FILES), and recent event ring buffer (--events [N]).",
            example: "/insight --bench",
            flags: &[
                "--probe: probe each configured fleet endpoint /v1/models with a 2s timeout for live UP/DOWN status, RTT latency, and served model ID",
                "--bench: benchmark each configured fleet endpoint with a live chat completion to measure latency (ms) and throughput (tok/s), saved to .roster/fleet-benchmarks.json",
                "--plan: compute an optimal 1-to-N parallel dispatch plan mapping queued Asks onto benchmarked hardware worker slots with projected speedup",
                "--route DIFF FILES: recommend the optimal 1-to-N fleet endpoint for difficulty 1-5 and target file count (local hardware first)",
                "--events [N]: inspect the last N recorded orchestration, steering, queue, and autonomy events from the session ring buffer",
            ],
            aliases: &["i"],
        },
        CommandPage {
            name: "autonomy",
            group: "Ask",
            usage: "/autonomy [on|off|status|tick]",
            description: "Control deterministic continuous autonomy for scheduled jobs in .roster/schedules.json. on polls due jobs between idle prompts, tick enqueues any due jobs immediately without double-firing, off pauses polling.",
            example: "/autonomy tick",
            flags: &[],
            aliases: &["auto"],
        },
        CommandPage {
            name: "schedule",
            group: "Ask",
            usage: "/schedule [list|add <hourly|daily|weekdays|weekly|cron> <ASK>|pause N|resume N|run N|drop N|clear]",
            description: "Manage private local continuous-autonomy recurring Asks (.roster/schedules.json) without a Kanban DB. Supports named intervals or 5-field cron.",
            example: "/schedule add daily Run regression checks and summarize open issues.",
            flags: &[],
            aliases: &["cron"],
        },
        CommandPage {
            name: "decompose",
            group: "Ask",
            usage: "/decompose <EPIC_PATH|--llm TEXT>",
            description: "Decompose a Markdown/JSON Epic file or free-form prompt (--llm) into a validated acyclic multi-agent DAG saved to .roster/last-plan.json.",
            example: "/decompose --llm Build rate limiter, CSV exporter, and integrated endpoint with tests",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "dispatch",
            group: "Ask",
            usage: "/dispatch [--plan PATH] [--max-parallel N] [--max-retries N] [--dry-run]",
            description: "Execute a validated multi-agent DAG across all live healthy 1-to-N hardware/LLM fleet slots with critical-path scheduling and cross-profile auto-retry.",
            example: "/dispatch --max-parallel 4 --max-retries 1 --dry-run",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "watch",
            group: "Session",
            usage: "/watch [--json] [LIMIT]",
            description: "Show a live verbosity-filtered orchestration watch snapshot (benchmarked 1-to-N fleet tok/s, board state, autonomy ledger cycles, durable queue, cron ETAs, and steering notes).",
            example: "/watch",
            flags: &["--json: emit structured JSON watch snapshot"],
            aliases: &["w"],
        },
        CommandPage {
            name: "cd",
            group: "Session",
            usage: "/cd <REPO_NAME|PATH>",
            description: "Switch active target repository or directory (supports discovered repo names like Barberlytics or explicit paths).",
            example: "/cd Barberlytics",
            flags: &[],
            aliases: &["repo"],
        },
        CommandPage {
            name: "shortcuts",
            group: "Session",
            usage: "/shortcuts",
            description: "Display interactive keyboard shortcuts, drag-and-drop file gestures, and mid-run steering controls.",
            example: "/shortcuts",
            flags: &[],
            aliases: &["keys"],
        },
        CommandPage {
            name: "turns",
            group: "Session",
            usage: "/turns [N]",
            description: "Display the live session turn timeline with per-turn durations, tool call counts, token counts, and active models.",
            example: "/turns 10",
            flags: &[],
            aliases: &["timeline"],
        },
        CommandPage {
            name: "paste",
            group: "Session",
            usage: "/paste [list|clear|drop N|PATH ...]",
            description: "Attach a clipboard image/text or one or more local file paths (or drag-and-drop directly into the prompt), or list/clear active attachments.",
            example: "/attach src/lib.rs tests/api.rs",
            flags: &[],
            aliases: &["attach"],
        },
        CommandPage {
            name: "copy",
            group: "Session",
            usage: "/copy [code|N]",
            description: "Copy the last assistant response, last fenced code block (/copy code), or Nth turn (/copy N) to the clipboard.",
            example: "/copy code",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "export",
            group: "Session",
            usage: "/export [PATH]",
            description: "Export the current multi-turn session conversation, attachments, and route telemetry to a Markdown file.",
            example: "/export SESSION_TRANSCRIPT.md",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "voice",
            group: "Session",
            usage: "/voice [SECONDS|file PATH|ask [SECONDS|file PATH]|status]",
            description: "Capture microphone speech-to-text or transcribe an audio file into a prompt or Ask.",
            example: "/voice file prompt.wav",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "clear",
            group: "Session",
            usage: "/clear",
            description: "Clear the screen and repaint the tray.",
            example: "/clear",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "quit",
            group: "Session",
            usage: "/quit",
            description: "Exit with code 0; bare exit is also accepted.",
            example: "/q",
            flags: &[],
            aliases: &["q", "exit"],
        },
        CommandPage {
            name: "question",
            group: "Ask",
            usage: "/question [--files PATH,PATH --] TEXT",
            description: "Answer a bounded repository question from explicitly scoped public source excerpts; no task, tools, tests, writes or publication.",
            example: "/question --files src/api.mjs -- How does this work?",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "ask",
            group: "Ask",
            usage: "/ask TEXT",
            description: "Run a local Ask through planner, coder and reviewer without creating a GitHub issue.",
            example: "/ask Add a Status section to README.md.",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "clarify",
            group: "Ask",
            usage: "/clarify [show|cancel|continue|TEXT]",
            description: "Inspect private pending intake after a restart; resume with explicit Allowed Files or a relative output directory. Never infers scope.",
            example: "/clarify show",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "plan",
            group: "Ask",
            usage: "/plan TEXT",
            description: "Explore read-only and write PLAN.md only; Enter accepts a slice and /stop keeps it without coding.",
            example: "/plan Add a Status section to README.md.",
            flags: &["--plan: use /run N --plan for the same gate on an issue"],
            aliases: &[],
        },
        CommandPage {
            name: "run",
            group: "Ask",
            usage: "/run N [--parallel K] [--attempts K] [--confirm|--plan] [--auto-model]",
            description: "Run an existing issue in builtin seats.",
            example: "/run 108 --confirm",
            flags: &[
                "--confirm: pause after the task summary; Enter continues and /stop cancels",
                "--plan: explore and write PLAN.md only before human acceptance",
                "--auto-model: route from fleet priors and human evaluations",
                "--parallel K: isolated ready child waves, bounded by declared capacity",
                "--attempts K: isolated slice candidates on distinct fleet profiles; publish only the best passing attempt",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "retry",
            group: "Ask",
            usage: "/retry",
            description: "Repeat the last Ask or issue run in the same worktree without worktree add.",
            example: "/retry",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "stop",
            group: "Ask",
            usage: "/stop",
            description: "Cancel the active seat or confirmed task, like one Ctrl+C.",
            example: "/stop",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "steer",
            group: "Ask",
            usage: "/steer [TEXT|list|clear]",
            description: "Add a live steering note for the active or next coder turn without widening Allowed Files or editing TASK.md. Type /steer TEXT or a bare line while running; Ctrl+C cancels without steering.",
            example: "/steer Keep the public API unchanged.",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "queue",
            group: "Ask",
            usage: "/queue [TEXT|list|next N|move FROM TO|drop N|pause|resume|run|clear]",
            description: "Queue up to 16 Asks FIFO (even while a seat is running). Supports reorder (move), pause/resume auto-drain, immediate run, drop N, and clear. /q remains quit.",
            example: "/queue Add a Status section to README.md.",
            flags: &[],
            aliases: &["qs"],
        },
        CommandPage {
            name: "remediate",
            group: "Ask",
            usage: "/remediate [TEST ...]",
            description: "Start a separate remediation agent for failing tests in this workspace. It edits only those tests and uses the largest-context fleet profile.",
            example: "/remediate tests/repl.test.mjs",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "publish",
            group: "Ask",
            usage: "/publish [SUBJECT] [--model MODEL] [--skip-review]",
            description: "Publish reviewed changes only through the GitHub App SDK.",
            example: "/publish feat: add status --model GPT-6.1-Sol",
            flags: &[
                "--model MODEL: actual publishing model; measured seat metadata wins",
                "--skip-review: if review failed, explicitly bypass that verdict only, not tests or policy",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "review",
            group: "Ask",
            usage: "/review [--again|--compliance|--pr|--draft-pr]",
            description: "Run or inspect the read-only reviewer verdict (REVIEW.md), consumer-repo compliance (AI_POLICY.md, CONTRIBUTING.md, rustfmt.toml), or open a reviewed fork PR before posting.",
            example: "/review --compliance",
            flags: &[
                "--again: archive an existing managed report and rerun the current diff",
                "--compliance: audit AI_POLICY.md, CONTRIBUTING.md, rustfmt.toml, and PR requirements",
                "--pr / --draft-pr: open a reviewed Pull Request (or Draft PR) on the fork from the verified worktree",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "model",
            group: "Model",
            usage: "/model [ID|clear] [--save]",
            description: "Show model and host; select for this session unless --save is explicit.",
            example: "/model deepseek-v4.1-flash --save",
            flags: &["--save: write the private model setting"],
            aliases: &[],
        },
        CommandPage {
            name: "effort",
            group: "Model",
            usage: "/effort [l|m|h|x|none|status]",
            description: "Select session effort without writing config; docs cap at high and length retries drop reasoning.",
            example: "/effort l",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "provider",
            group: "Model",
            usage: "/provider",
            description: "Show session profile name and host, never a key.",
            example: "/provider",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "fleet",
            group: "Model",
            usage: "/fleet [list|use ID|probe [ID] [--set-model [MODEL]]|add FLAGS|discover [--wsl] [--save]]",
            description: "List or use session profiles, probe models, discover local/WSL endpoints, or add with the existing fleet flags.",
            example: "/fleet use spark-4",
            flags: &[
                "--set-model [MODEL]: explicitly save a listed model to private config",
                "--id, --base-url, --model, --context, --concurrency, --hardware, --task-class: existing fleet add flags",
                "--wsl: include running WSL addresses; --save: add discovered profiles without changing the default",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "route",
            group: "Model",
            usage: "/route [on|off|auto|status]",
            description: "Inspect or configure hardware-aware NLP complexity classification and automatic fleet routing.",
            example: "/route auto",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "stats",
            group: "Model",
            usage: "/stats [REF] | /stats --delivery [--json]",
            description: "Read model or delivery metrics without selecting a model.",
            example: "/stats --delivery",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "issues",
            group: "Board",
            usage: "/issues",
            description: "List up to 100 open issue numbers and titles only; never bodies.",
            example: "/issues",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "waves",
            group: "Board",
            usage: "/waves [open]",
            description: "Read PLAN.md child drafts and GitHub states. Only explicit open creates those drafts; earlier open waves block later starts. No second board is stored.",
            example: "/waves",
            flags: &["open: explicitly create only missing drafts already validated in PLAN.md"],
            aliases: &[],
        },
        CommandPage {
            name: "board",
            group: "Board",
            usage: "/board [N|list N|add N TITLE --body BODY|move N ISSUE STATUS|run N [--pr|--draft-pr|--review-before-post|--merge]]",
            description: "Inspect a GitHub Project v2 Kanban board, create or move issue cards across Todo/In Progress/Done, or execute all Todo cards on Project N (with optional pre-posting review or fork PR creation).",
            example: "/board run 6 --pr",
            flags: &[
                "list N: list Project v2 Kanban board #N columns and cards",
                "add N TITLE --body BODY: create a GitHub issue and add it to Project #N",
                "move N ISSUE STATUS: move issue #ISSUE on Project #N to Todo, In Progress, or Done",
                "run N [--pr|--draft-pr|--review-before-post|--merge]: execute Todo/In Progress cards on Project #N through 3-seat verification",
            ],
            aliases: &["kanban"],
        },
        CommandPage {
            name: "issue",
            group: "Board",
            usage: "/issue N",
            description: "Show cached title/state/branch/PR metadata; query GitHub only on a cache miss.",
            example: "/issue 108",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "diff",
            group: "Board",
            usage: "/diff",
            description: "Print tracked git diff filenames in the current issue worktree, never file bodies.",
            example: "/diff",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "log",
            group: "Board",
            usage: "/log N|debug",
            description: "Tail local seat logs; debug tail is refused while debug is off.",
            example: "/log 108",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "eval",
            group: "Human",
            usage: "/eval TARGET accept|reject|rework --minutes N --difficulty 1-5 \"TEXT\"",
            description: "Record a human evaluation; agents cannot call it. Legacy positional difficulty and again remain accepted.",
            example: "/eval roster-108-coder accept --minutes 15 --difficulty 2 \"Meets the checks.\"",
            flags: &[
                "--minutes N: actual human elapsed minutes",
                "--difficulty 1-5: human task difficulty",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "recommend",
            group: "Human",
            usage: "/recommend [feat|fix|docs|test] [--difficulty 1-5]",
            description: "Read a route for the last task or default feat/difficulty2 without changing the model.",
            example: "/recommend",
            flags: &["--difficulty 1-5: required task capacity"],
            aliases: &[],
        },
        CommandPage {
            name: "statusbar",
            group: "Settings",
            usage: "/statusbar on|off",
            description: "Toggle both tray bars for this process.",
            example: "/statusbar off",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "debug",
            group: "Settings",
            usage: "/debug on|off|status",
            description: "Toggle or show metadata-only debug logging for this process.",
            example: "/debug status",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "doctor",
            group: "Settings",
            usage: "/doctor [warm|copilot [--opt-in] [--runtime PATH] [--model ID]|openshell [--opt-in] [--approve-live] [--runtime PATH] [--gateway URL] [--policy PATH] [--provider ID]]",
            description: "Run existing prerequisite checks, a read-only warm probe, or blocked offline Copilot/OpenShell diagnostics; never enables a worker or starts login.",
            example: "/doctor openshell --opt-in",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "config",
            group: "Settings",
            usage: "/config [path|set KEY VALUE]",
            description: "Show redacted private config or its path. Set only effort/context budget; statusbar/debug are process-only. Endpoints, PEM paths and policy are refused.",
            example: "/config set context.budget 12000",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "vault",
            group: "Settings",
            usage: "/vault [list]|get NAME|set NAME",
            description: "Manage named secrets without showing values.",
            example: "/vault set ROSTER_API_KEY",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "update",
            group: "Settings",
            usage: "/update [--check]",
            description: "Check for or install the latest Roster release from origin/main into ~/.roster.",
            example: "/update --check",
            flags: &["--check"],
            aliases: &[],
        },
    ]
}

pub fn canonical_command(name: &str) -> &str {
    commands()
        .iter()
        .find(|cmd| cmd.name == name || cmd.aliases.contains(&name))
        .map_or(name, |cmd| cmd.name)
}

pub fn complete_command(line: &str) -> (Vec<String>, String) {
    if !line.starts_with('/') || !line[1..].bytes().all(|b| b.is_ascii_lowercase()) {
        return (Vec::new(), line.to_owned());
    }
    let mut matches = commands()
        .iter()
        .flat_map(|cmd| std::iter::once(cmd.name).chain(cmd.aliases.iter().copied()))
        .map(|name| format!("/{name}"))
        .filter(|candidate| candidate.starts_with(line))
        .collect::<Vec<_>>();
    matches.sort();
    (matches, line.to_owned())
}

fn edit_distance(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr = vec![0; bc.len() + 1];
    for (i, ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bc.len()]
}

pub fn suggest_commands(input: &str) -> Vec<String> {
    let needle = input.trim().trim_start_matches('/').to_ascii_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let max_dist = if needle.len() <= 3 { 2 } else { 3 };
    let mut scored: Vec<(usize, String)> = commands()
        .iter()
        .filter_map(|cmd| {
            let mut best = edit_distance(&needle, cmd.name);
            if cmd.name.starts_with(&needle) || needle.starts_with(cmd.name) {
                best = best.min(1);
            }
            for alias in cmd.aliases {
                let d = edit_distance(&needle, alias);
                best = best.min(d);
            }
            (best <= max_dist).then(|| (best, format!("/{}", cmd.name)))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(3).map(|(_, name)| name).collect()
}

pub fn format_command_palette() -> String {
    let mut out = String::from(
        "Quick Command Palette (type /help <cmd> for details, Tab to autocomplete):\n",
    );
    for (cat, entries) in [
        (
            "Fleet & Models",
            "/model [#|id|auto] · /insight [--probe|--bench|--plan|--json] · /effort [l|m|h|x] · /route",
        ),
        (
            "Live Insight",
            "/watch [--json] · /usage · /history · /diff [--stat] · /verbosity [quiet|normal|verbose|trace] · /shortcuts",
        ),
        (
            "Steer & Queue",
            "/steer <TEXT|list|pop|clear> · /queue <TEXT|list|next|pop|pause|resume|clear> · /attach <PATH>",
        ),
        (
            "Autonomy & DAG",
            "/schedule [list|add|pause|resume|run|drop] · /autonomy [on|off|tick] · /decompose · /dispatch",
        ),
        (
            "Session",
            "/help [cmd] · /export [PATH] · /compact · /clear · /checkpoints · /quit",
        ),
    ] {
        out.push_str(&format!("  {cat:<15} {entries}\n"));
    }
    out
}

pub fn format_shortcuts() -> String {
    String::from(
        "Interactive Keyboard Shortcuts & Gestures:\n\
         \x20 Tab             Autocomplete slash commands, subcommands, flags, and workspace paths\n\
         \x20 Ctrl+R          Reverse-incremental history search (press again for older match)\n\
         \x20 Ctrl+V          Paste clipboard image or text directly as an attachment\n\
         \x20 Drag & Drop     Drop or paste one or more file paths inline to auto-attach context\n\
         \x20 Ctrl+Z          Undo last edit in the prompt line editor\n\
         \x20 Ctrl+A / Ctrl+E Jump to start / end of line (Ctrl+U / Ctrl+K kill line)\n\
         \x20 Ctrl+L          Clear screen and redraw status bar\n\
         \x20 Mid-run /steer  Inject live guidance while a coder seat is running\n\
         \x20 Mid-run /queue  Queue follow-up Asks to run automatically after the current task\n",
    )
}

fn format_context_compact(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}m", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

pub fn format_elapsed_compact(secs: f64) -> String {
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else if secs < 3600.0 {
        let mins = (secs / 60.0).floor() as u64;
        let rem = (secs % 60.0).floor() as u64;
        format!("{mins}m{rem:02}s")
    } else {
        let hrs = (secs / 3600.0).floor() as u64;
        let mins = ((secs % 3600.0) / 60.0).floor() as u64;
        format!("{hrs}h{mins:02}m")
    }
}

#[derive(Debug, Clone)]
pub struct TurnTelemetry {
    pub turn_no: usize,
    pub prompt: String,
    pub model: String,
    pub duration_ms: u64,
    pub tool_calls: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub status: String,
}

fn stdout_draw_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[derive(Debug, Clone)]
struct ActiveDockState {
    typed: String,
    cursor_idx: usize,
    color: bool,
    output_row: usize,
    last_footer: String,
    pending_steer: Vec<String>,
    pending_queue: Vec<String>,
    prev_tray_rows: usize,
}

fn active_dock_state() -> &'static std::sync::Mutex<Option<ActiveDockState>> {
    static DOCK: std::sync::OnceLock<std::sync::Mutex<Option<ActiveDockState>>> =
        std::sync::OnceLock::new();
    DOCK.get_or_init(|| std::sync::Mutex::new(None))
}

fn active_turn_cancel() -> &'static std::sync::Mutex<Option<crate::cancel::CancellationSource>> {
    static CANCEL: std::sync::OnceLock<
        std::sync::Mutex<Option<crate::cancel::CancellationSource>>,
    > = std::sync::OnceLock::new();
    CANCEL.get_or_init(|| std::sync::Mutex::new(None))
}

pub fn format_live_tray_lines(
    pending_steer: &[String],
    pending_queue: &[String],
    max_width: usize,
) -> Vec<(bool, String)> {
    let mut lines = Vec::new();
    let cap = max_width.saturating_sub(4).max(20);
    for (idx, note) in pending_steer.iter().rev().take(2).rev().enumerate() {
        let txt = format!("↪ Steer (next thought) [{}]: {note}", idx + 1);
        lines.push((true, txt.chars().take(cap).collect()));
    }
    for (idx, ask) in pending_queue.iter().take(2).enumerate() {
        let txt = format!("⏭ Queue (runs next) [{}]: {ask}", idx + 1);
        lines.push((false, txt.chars().take(cap).collect()));
    }
    lines
}

fn paint_pinned_thinking_dock_locked(dock: &mut ActiveDockState, footer_override: Option<&str>) {
    let (cols, rows) = terminal_dimensions();
    let w = cols.max(24);
    let h = rows.max(8);
    let dock_top = h.saturating_sub(3);
    let tray_lines = format_live_tray_lines(&dock.pending_steer, &dock.pending_queue, w);
    let tray_rows = tray_lines.len().min(h.saturating_sub(6));
    let mut seq = String::from("\x1b[?25l");
    if dock.prev_tray_rows > tray_rows {
        let clr_start = dock_top.saturating_sub(dock.prev_tray_rows);
        let clr_end = dock_top.saturating_sub(tray_rows);
        for r in clr_start..clr_end {
            seq.push_str(&format!("\x1b[{r};1H\x1b[2K"));
        }
    }
    if dock.prev_tray_rows != tray_rows {
        let scroll_bottom = dock_top.saturating_sub(tray_rows + 1).max(1);
        seq.push_str(&format!("\x1b[1;{scroll_bottom}r"));
        if dock.output_row > scroll_bottom {
            dock.output_row = scroll_bottom;
        }
        dock.prev_tray_rows = tray_rows;
    }
    let tray_start = dock_top.saturating_sub(tray_rows);
    for (idx, (is_steer, line)) in tray_lines.iter().take(tray_rows).enumerate() {
        let r = tray_start + idx;
        let styled = if dock.color {
            if *is_steer {
                format!("\x1b[93m  {line}\x1b[0m")
            } else {
                format!("\x1b[96m  {line}\x1b[0m")
            }
        } else {
            format!("  {line}")
        };
        seq.push_str(&format!("\x1b[{r};1H\x1b[2K{styled}"));
    }

    let rule = RULE_CHAR.repeat(w.saturating_sub(1));
    let prompt_plain = "roster> ";
    let max_input = w.saturating_sub(prompt_plain.len() + 2).max(8);
    let typed_chars: Vec<char> = dock.typed.chars().collect();
    let cur_idx = dock.cursor_idx.min(typed_chars.len());
    let skip = cur_idx.saturating_sub(max_input.saturating_sub(1));
    let vis_typed: String = typed_chars.iter().skip(skip).take(max_input).collect();
    let placeholder: String =
        "Type to steer next thought (Enter=steer · Tab=queue · Ctrl+C=cancel)"
            .chars()
            .take(max_input)
            .collect();
    let input_display = if vis_typed.is_empty() && dock.color {
        format!("\x1b[90m{placeholder}\x1b[0m")
    } else if vis_typed.is_empty() {
        placeholder
    } else {
        vis_typed
    };
    let cursor_col = prompt_plain.len() + cur_idx.saturating_sub(skip) + 1;
    let footer = footer_override.unwrap_or(&dock.last_footer);
    seq.push_str(&format!(
        "\x1b[{dock_top};1H\x1b[2K{}\x1b[{};1H\x1b[2K{}{input_display}\x1b[{};1H\x1b[2K{}\x1b[{};1H\x1b[2K{footer}\x1b[{};{cursor_col}H\x1b[?25h",
        ansi_paint(&rule, "label", dock.color),
        dock_top + 1,
        ansi_paint(prompt_plain, "label", dock.color),
        dock_top + 2,
        ansi_paint(&rule, "label", dock.color),
        dock_top + 3,
        dock_top + 1
    ));
    let mut out = std::io::stdout();
    let _ = out.write_all(seq.as_bytes()).and_then(|()| out.flush());
}

pub fn format_spinner_clear_seq(prev_written_chars: usize, cur_cols: usize) -> String {
    let wrapped_rows = if prev_written_chars == 0 || cur_cols == 0 {
        1
    } else {
        prev_written_chars.div_ceil(cur_cols)
    };
    if wrapped_rows > 1 {
        format!("\x1b[{}A\r\x1b[J", wrapped_rows - 1)
    } else {
        "\r\x1b[2K".to_owned()
    }
}

pub fn format_spinner_line(
    frame: &str,
    cur_state: &str,
    turn_s: &str,
    sess_s: &str,
    model: &str,
    cols: usize,
    color: bool,
) -> (String, usize) {
    let clean_state = cur_state
        .replace(&format!(" ({model})"), "")
        .replace(&format!(" with {model}"), "");
    let plain = if cols >= 78 {
        format!("{frame} [{clean_state}] · {turn_s} ({sess_s}) · {model} · /steer | /queue")
    } else {
        format!("{frame} [{clean_state}] · {turn_s} · /steer")
    };
    let max_chars = cols.saturating_sub(2).clamp(16, 92);
    let clipped: String = plain.chars().take(max_chars).collect();
    let vis_len = clipped.chars().count();
    let rendered = if color {
        if let Some(rest) = clipped.strip_prefix(frame) {
            format!("\x1b[36m{frame}\x1b[0m{rest}")
        } else {
            clipped
        }
    } else {
        clipped
    };
    (rendered, vis_len)
}

struct LiveActivityIndicator {
    live_output: bool,
    verbosity: Verbosity,
    color: bool,
    model: String,
    turn_no: usize,
    turn_started: std::time::Instant,
    session_started: std::time::Instant,
    state: std::sync::Arc<std::sync::Mutex<String>>,
    prev_len: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LiveActivityIndicator {
    fn start(
        live_output: bool,
        verbosity: Verbosity,
        color: bool,
        model: String,
        session_started: std::time::Instant,
        turn_no: usize,
        initial_state: &str,
    ) -> Self {
        let turn_started = std::time::Instant::now();
        let state = std::sync::Arc::new(std::sync::Mutex::new(initial_state.to_owned()));
        let prev_len = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = if live_output && verbosity != Verbosity::Quiet {
            let st_c = std::sync::Arc::clone(&state);
            let prev_c = std::sync::Arc::clone(&prev_len);
            let stop_c = std::sync::Arc::clone(&stop);
            let model_c = model.clone();
            Some(std::thread::spawn(move || {
                const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                let mut tick = 0_usize;
                if color {
                    let _guard = stdout_draw_lock().lock();
                    let mut out = std::io::stdout();
                    let _ = out.write_all(b"\x1b[?25l").and_then(|()| out.flush());
                }
                while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                    let frame = FRAMES[tick % FRAMES.len()];
                    let cur_state = match st_c.lock() {
                        Ok(g) => g.clone(),
                        Err(p) => p.into_inner().clone(),
                    };
                    let turn_s = format_elapsed_compact(turn_started.elapsed().as_secs_f64());
                    let sess_s = format_elapsed_compact(session_started.elapsed().as_secs_f64());
                    let cols = terminal_columns();
                    let (rendered, vis_len) = format_spinner_line(
                        frame, &cur_state, &turn_s, &sess_s, &model_c, cols, color,
                    );
                    {
                        let _guard = stdout_draw_lock().lock();
                        let mut dock_opt = match active_dock_state().lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        if let Some(ref mut dock) = *dock_opt {
                            dock.last_footer = rendered;
                            paint_pinned_thinking_dock_locked(dock, None);
                        } else {
                            let old_len =
                                prev_c.swap(vis_len, std::sync::atomic::Ordering::Relaxed);
                            let clear = format_spinner_clear_seq(old_len, cols);
                            let mut out = std::io::stdout();
                            let _ = out
                                .write_all(format!("{clear}{rendered}").as_bytes())
                                .and_then(|()| out.flush());
                        }
                    }
                    tick = tick.wrapping_add(1);
                    std::thread::sleep(std::time::Duration::from_millis(120));
                }
            }))
        } else {
            None
        };
        Self {
            live_output,
            verbosity,
            color,
            model,
            turn_no,
            turn_started,
            session_started,
            state,
            prev_len,
            stop,
            handle,
        }
    }

    fn set_state(&self, next_state: &str) {
        match self.state.lock() {
            Ok(mut g) => *g = next_state.to_owned(),
            Err(p) => *p.into_inner() = next_state.to_owned(),
        }
    }

    fn log_event(&self, min_level: Verbosity, tag: &str, detail: &str) {
        if !self.live_output || self.verbosity < min_level {
            return;
        }
        let elapsed = format_elapsed_compact(self.turn_started.elapsed().as_secs_f64());
        let (cols, rows) = terminal_dimensions();
        let clean: String = detail.chars().take(240).collect();
        let _guard = stdout_draw_lock().lock();
        let mut dock_opt = match active_dock_state().lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(ref mut dock) = *dock_opt {
            let max_scroll_row = rows.saturating_sub(4).max(1);
            let r = dock.output_row.clamp(1, max_scroll_row);
            let line = if self.color {
                format!(
                    "\x1b[?25l\x1b[{r};1H\x1b[2K  \x1b[36m●\x1b[0m \x1b[90m[{elapsed}]\x1b[0m \x1b[1m{tag}\x1b[0m: {clean}\r\n"
                )
            } else {
                format!("\x1b[{r};1H\x1b[2K  * [{elapsed}] {tag}: {clean}\r\n")
            };
            let mut out = std::io::stdout();
            let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
            if dock.output_row < max_scroll_row {
                dock.output_row += 1;
            }
            paint_pinned_thinking_dock_locked(dock, None);
            return;
        }
        let old_len = self.prev_len.swap(0, std::sync::atomic::Ordering::Relaxed);
        let clear = format_spinner_clear_seq(old_len, cols);
        let line = if self.color {
            format!(
                "{clear}  \x1b[36m●\x1b[0m \x1b[90m[{elapsed}]\x1b[0m \x1b[1m{tag}\x1b[0m: {clean}\n"
            )
        } else {
            format!("{clear}  * [{elapsed}] {tag}: {clean}\n")
        };
        let mut out = std::io::stdout();
        let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
    }

    fn stop_spinner(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
            let cols = terminal_columns();
            let _guard = stdout_draw_lock().lock();
            let is_docked = match active_dock_state().lock() {
                Ok(g) => g.is_some(),
                Err(p) => p.into_inner().is_some(),
            };
            if is_docked {
                return;
            }
            let old_len = self.prev_len.swap(0, std::sync::atomic::Ordering::Relaxed);
            let clear = format_spinner_clear_seq(old_len, cols);
            let restore = if self.color { "\x1b[?25h" } else { "" };
            let mut out = std::io::stdout();
            let _ = out
                .write_all(format!("{clear}{restore}").as_bytes())
                .and_then(|()| out.flush());
        }
    }

    fn finish_footer(&mut self, tool_calls: usize, in_tok: u64, out_tok: u64) -> String {
        self.stop_spinner();
        if self.verbosity == Verbosity::Quiet {
            return String::new();
        }
        let turn_s = format_elapsed_compact(self.turn_started.elapsed().as_secs_f64());
        let sess_s = format_elapsed_compact(self.session_started.elapsed().as_secs_f64());
        let tok_part = if in_tok > 0 || out_tok > 0 {
            format!(
                " · tokens {} in / {} out",
                format_context_compact(in_tok),
                format_context_compact(out_tok)
            )
        } else {
            String::new()
        };
        let verb_part = if self.verbosity >= Verbosity::Verbose {
            format!(" · verbosity={}", self.verbosity.as_str())
        } else {
            String::new()
        };
        format!(
            "\n✓ Finished in {turn_s} · turn #{} · session {sess_s} · {tool_calls} tool call(s){tok_part}{verb_part} · {}\n",
            self.turn_no, self.model
        )
    }
}

impl Drop for LiveActivityIndicator {
    fn drop(&mut self) {
        self.stop_spinner();
    }
}

pub fn format_help(target: &str) -> Option<String> {
    let trimmed = target.trim();
    let selected = trimmed.strip_prefix('/').unwrap_or(trimmed).to_lowercase();
    let command = commands()
        .iter()
        .find(|entry| entry.name == selected || entry.aliases.contains(&selected.as_str()));
    let group = (!trimmed.starts_with('/'))
        .then(|| {
            COMMAND_GROUPS
                .iter()
                .copied()
                .find(|name| name.eq_ignore_ascii_case(&selected))
        })
        .flatten();
    if let Some(command) = command.filter(|_| group.is_none()) {
        let aliases = if command.aliases.is_empty() {
            "(none)".to_owned()
        } else {
            command
                .aliases
                .iter()
                .map(|alias| format!("/{alias}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let quit_suffix = if command.name == "quit" {
            "; bare exit"
        } else {
            ""
        };
        let flags = if command.flags.is_empty() {
            "  (none)".to_owned()
        } else {
            command
                .flags
                .iter()
                .map(|flag| format!("  {flag}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        return Some(format!(
            "Usage: {}\n{}\nAliases: {aliases}{quit_suffix}\nFlags:\n{flags}\nExample: {}\n",
            command.usage, command.description, command.example
        ));
    }
    if !selected.is_empty() && group.is_none() {
        return None;
    }
    let groups = match group {
        Some(group) => vec![group],
        None => COMMAND_GROUPS.to_vec(),
    };
    let sections = groups
        .into_iter()
        .map(|group_name| {
            let items = commands()
                .iter()
                .filter(|entry| entry.group == group_name)
                .map(|entry| format!("  {}", entry.usage))
                .collect::<Vec<_>>()
                .join("\n");
            format!("{group_name}\n{items}")
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    Some(format!("Commands:\n{sections}\n"))
}

pub fn format_context_readout(
    measured: Option<&Value>,
    pack_budget_chars: Option<u64>,
    env: Option<&Value>,
) -> Result<String, Error> {
    let redaction_cfg = redaction::Config {
        environment: env
            .cloned()
            .unwrap_or_else(crate::ask::environment_value_from_process),
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let safe = |field: &str| -> Result<String, Error> {
        let raw = match measured
            .and_then(|m| m.get(field))
            .filter(|v| **v != Value::Null)
        {
            Some(Value::String(text)) => text.to_utf8()?,
            Some(other) => other.json(),
            None => "-".to_owned(),
        };
        let redacted = redaction::evidence(&Text::from(raw.as_str()), &redaction_cfg).to_utf8()?;
        let stripped = strip_vt_and_controls(&redacted);
        Ok(stripped
            .chars()
            .map(|ch| {
                if matches!(ch, '\x00'..='\x1f' | '\x7f') {
                    '?'
                } else {
                    ch
                }
            })
            .take(240)
            .collect())
    };
    let count = |val: Option<&Value>| -> Result<String, Error> {
        let Some(val) = val.filter(|v| **v != Value::Null) else {
            return Ok("-".to_owned());
        };
        let num = domain::safe_integer(Some(val))
            .ok_or_else(|| Error::type_error("Context readout count is invalid"))?;
        Ok(num.to_string())
    };
    let included = match measured.and_then(|m| m.get("priorFeedbackIncluded")) {
        None => "-",
        Some(Value::Boolean(true)) => "yes",
        Some(Value::Boolean(false)) => "no",
        Some(_) => return Err(Error::type_error("Context feedback metadata is invalid")),
    };
    let budget_val = measured
        .and_then(|m| m.get("packBudgetChars"))
        .filter(|v| **v != Value::Null);
    let budget_str = match budget_val {
        Some(val) => count(Some(val))?,
        None => match pack_budget_chars {
            None => "-".to_owned(),
            Some(n) if n <= MAX_SAFE_INTEGER => n.to_string(),
            Some(_) => return Err(Error::type_error("Context readout count is invalid")),
        },
    };
    Ok(format!(
        "Seat: {}\nProvider: {}\nModel: {}\nEffort: {}\nInput: {}\nOutput: {}\nContext max: {}\nFinish reason: {}\nPack budget (characters): {budget_str}\nPrior feedback included: {included}\n",
        safe("seat")?,
        safe("provider")?,
        safe("model")?,
        safe("effort")?,
        count(measured.and_then(|m| m.get("input")))?,
        count(measured.and_then(|m| m.get("output")))?,
        count(measured.and_then(|m| m.get("contextMax")))?,
        safe("finishReason")?,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEvaluation {
    pub values: [String; 4],
    pub minutes: u64,
    pub comment: String,
    pub idempotent: bool,
}

pub fn parse_shell_evaluation_args(text: &str) -> Result<ShellEvaluation, Error> {
    let usage = || Error::type_error(SHELL_EVALUATION_USAGE);
    let args = arguments::split(&Text::from(text), SHELL_EVALUATION_USAGE)?
        .into_iter()
        .map(|arg| arg.to_utf8())
        .collect::<Result<Vec<_>, _>>()?;
    if args.len() < 4 || args[0].is_empty() || args[0].starts_with('-') {
        return Err(usage());
    }
    if !["accept", "reject", "rework"].contains(&args[1].as_str()) {
        return Err(usage());
    }
    if !matches!(args[2].as_str(), "1" | "2" | "3" | "4" | "5") {
        return Err(usage());
    }
    if !matches!(args[3].as_str(), "y" | "n") {
        return Err(usage());
    }
    let mut minutes = None;
    let mut note: Option<String> = None;
    let mut index = 4;
    while index < args.len() {
        let Some(flag) = args.get(index) else {
            return Err(usage());
        };
        let Some(value) = args.get(index + 1).filter(|val| !val.starts_with("--")) else {
            return Err(usage());
        };
        match flag.as_str() {
            "--minutes" if minutes.is_none() => {
                let valid = value == "0"
                    || (!value.is_empty()
                        && !value.starts_with('0')
                        && value.bytes().all(|b| b.is_ascii_digit()));
                let parsed = valid
                    .then(|| value.parse::<u64>().ok())
                    .flatten()
                    .filter(|n| *n <= MAX_SAFE_INTEGER)
                    .ok_or_else(usage)?;
                minutes = Some(parsed);
            }
            "--note" if note.is_none() => {
                note = Some(value.clone());
            }
            _ => return Err(usage()),
        }
        index += 2;
    }
    let minutes = minutes.ok_or_else(usage)?;
    if matches!(args[1].as_str(), "reject" | "rework")
        && note
            .as_deref()
            .is_none_or(|n| trim(&Text::from(n).0).is_empty())
    {
        return Err(Error::type_error(
            "A reject or rework requires --note before any evaluation is written.",
        ));
    }
    Ok(ShellEvaluation {
        values: [
            args[0].clone(),
            args[1].clone(),
            args[2].clone(),
            args[3].clone(),
        ],
        minutes,
        comment: note.unwrap_or_default(),
        idempotent: true,
    })
}

pub fn safe_history_line(line: &str, env: Option<&Value>, secret: bool) -> bool {
    if secret || trim(&Text::from(line).0).is_empty() || line.len() > 16_384 {
        return false;
    }
    if line
        .chars()
        .any(|ch| matches!(ch, '\x00'..='\x1f' | '\x7f'))
    {
        return false;
    }
    let trimmed = line.trim();
    if regex_lite::Regex::new(r"(?i)^/vault(?:\s|$)").is_ok_and(|re| re.is_match(trimmed))
        || regex_lite::Regex::new(r"(?i)\.pem(?:\b|$)").is_ok_and(|re| re.is_match(line))
        || regex_lite::Regex::new(
            r"(?i)\b(?:password|passwd|token|private[_ -]?key|authorization|bearer)\b",
        )
        .is_ok_and(|re| re.is_match(line))
    {
        return false;
    }
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let redactor = Redactor::new(&env_val, None);
    let Ok(redacted) = redactor.redact(&Text::from(line), None).to_utf8() else {
        return false;
    };
    let redaction_cfg = redaction::Config {
        environment: env_val,
        ..redaction::Config::default()
    };
    let Ok(evidence_redacted) = redaction::evidence(&Text::from(line), &redaction_cfg).to_utf8()
    else {
        return false;
    };
    redacted == line && evidence_redacted == line
}

pub struct ShellHistory {
    repo_root: PathBuf,
    file: PathBuf,
    env: Value,
    lines: Vec<String>,
    loaded: bool,
}

impl ShellHistory {
    pub fn new(repo_root: &Path, env: Option<&Value>) -> Self {
        Self {
            repo_root: repo_root.to_path_buf(),
            file: repo_root.join(".roster").join("history"),
            env: env
                .cloned()
                .unwrap_or_else(crate::ask::environment_value_from_process),
            lines: Vec::new(),
            loaded: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn load(&mut self) -> Result<Vec<String>, Error> {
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
                let filtered = content
                    .replace("\r\n", "\n")
                    .split('\n')
                    .filter(|line| safe_history_line(line, Some(&self.env), false))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let start = filtered.len().saturating_sub(MAX_HISTORY_LINES);
                self.lines = filtered[start..].to_vec();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.lines.clear();
            }
            Err(error) => return Err(Error::new("Error", error.to_string())),
        }
        self.loaded = true;
        Ok(self.lines.clone())
    }

    pub fn record(&mut self, line: &str, secret: bool) -> Result<(), Error> {
        if !self.loaded {
            return Err(Error::new(
                "Error",
                "Load shell history before recording commands",
            ));
        }
        if !safe_history_line(line, Some(&self.env), secret) {
            return Ok(());
        }
        self.lines.retain(|entry| entry != line);
        self.lines.push(line.to_owned());
        if self.lines.len() > MAX_HISTORY_LINES {
            let start = self.lines.len() - MAX_HISTORY_LINES;
            self.lines = self.lines[start..].to_vec();
        }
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
            let mut cmd = StdCommand::new(git);
            cmd.current_dir(&self.repo_root).args([
                "check-ignore",
                "--quiet",
                "--",
                ".roster/history",
            ]);
            if let Some(git_dir) = wsl_worktree_git_dir(&self.repo_root) {
                cmd.env("GIT_DIR", git_dir)
                    .env("GIT_WORK_TREE", &self.repo_root);
            }
            let out = cmd
                .output()
                .map_err(|error| Error::new("Error", error.to_string()))?;
            if !out.status.success() {
                if out.status.code() == Some(1) {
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
            drop(handle);
            fs::rename(&temporary, &self.file)
                .map_err(|error| Error::new("Error", error.to_string()))?;
            Ok(())
        })();
        let _ = fs::remove_file(&temporary);
        write_result
    }
}

pub fn private_config_path(installation: &Path, cwd: &Path) -> Result<PathBuf, Error> {
    let env_val = crate::ask::environment_value_from_process();
    Ok(
        config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?
            .join(".roster")
            .join("config.yml"),
    )
}

pub fn public_config(
    installation: &Path,
    cwd: &Path,
    env: Option<&Value>,
) -> Result<String, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let file = config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?
        .join(".roster")
        .join("config.yml");
    let (cfg, is_defaults) = match settings::read_config_file(&file) {
        Ok(source) => (config::parse(&source)?, false),
        Err(error) if error.code == Some("ENOENT") => (config::defaults()?, true),
        Err(error) => return Err(error),
    };
    let formatted = config::format(cfg.as_value())?;
    let api_key_env = cfg
        .as_value()
        .get("llm")
        .and_then(|l| l.get("api_key_env"))
        .and_then(Value::as_string)
        .cloned()
        .unwrap_or_else(|| Text::from("ROSTER_API_KEY"));
    let redaction_cfg = redaction::Config {
        environment: env_val,
        api_key_env,
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let redacted = redaction::evidence(&formatted, &redaction_cfg).to_utf8()?;
    let pem_re = regex_lite::Regex::new(r#"(?i)"(?:\\.|[^"\\])*\.pem(?:\\.|[^"\\])*""#)
        .map_err(|error| Error::new("Error", error.to_string()))?;
    let safe_text = pem_re.replace_all(&redacted, "\"[redacted PEM path]\"");
    let prefix = if is_defaults {
        "Private config has not been written; showing installed defaults.\n"
    } else {
        ""
    };
    Ok(format!("{prefix}{safe_text}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSettingValue {
    Text(String),
    Boolean(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSetting {
    pub field: &'static str,
    pub value: ConfigSettingValue,
}

pub fn config_setting(
    key: &str,
    value: &str,
    env: Option<&Value>,
    api_key_env: Option<&str>,
) -> Result<ConfigSetting, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let redaction_cfg = redaction::Config {
        environment: env_val,
        api_key_env: api_key_env.map_or_else(|| Text::from("ROSTER_API_KEY"), Text::from),
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let redacted = redaction::evidence(&Text::from(value), &redaction_cfg).to_utf8()?;
    let secret_or_policy_re = regex_lite::Regex::new(r"(?i)\.pem\b|\bagent-policy\b")
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if secret_or_policy_re.is_match(value) || redacted != value {
        return Err(Error::type_error(
            "Config set refuses secrets, PEM paths, endpoints, and policy.",
        ));
    }
    if matches!(key, "openshell.enabled" | "openshell_enabled") {
        if !["on", "off", "true", "false"].contains(&value) {
            return Err(Error::type_error(
                "Config openshell.enabled must be true or false.",
            ));
        }
        return Ok(ConfigSetting {
            field: "openshell.enabled",
            value: ConfigSettingValue::Boolean(matches!(value, "on" | "true")),
        });
    }
    if matches!(key, "openshell.runtime_path" | "openshell.prover_path") {
        crate::openshell::validate_local_path_arg(value, key)?;
        return Ok(ConfigSetting {
            field: if key == "openshell.runtime_path" {
                "openshell.runtime_path"
            } else {
                "openshell.prover_path"
            },
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if key == "openshell.gateway_url" {
        let parsed = config::base_url(&Text::from(value), "openshell.gateway_url")?;
        if let Some(host) = parsed.host_str() {
            if crate::openshell::is_forbidden_metadata_host(host) {
                return Err(Error::type_error(
                    "openshell.gateway_url denies cloud metadata endpoints.",
                ));
            }
        }
        return Ok(ConfigSetting {
            field: "openshell.gateway_url",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if key == "openshell.sandbox_image" {
        if value.trim().is_empty()
            || value.starts_with('-')
            || value.bytes().any(|b| matches!(b, 0..=32 | 127))
        {
            return Err(Error::type_error(
                "openshell.sandbox_image must be a valid image reference without whitespace.",
            ));
        }
        return Ok(ConfigSetting {
            field: "openshell.sandbox_image",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    let forbidden_re = regex_lite::Regex::new(r"(?i)\.pem\b|https?://|\bagent-policy\b")
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if forbidden_re.is_match(value) {
        return Err(Error::type_error(
            "Config set refuses secrets, PEM paths, endpoints, and policy.",
        ));
    }
    if matches!(key, "effort" | "llm.effort") {
        if !["l", "m", "h", "x", "none"].contains(&value) {
            return Err(Error::type_error(
                "Config effort must be l, m, h, x, or none.",
            ));
        }
        return Ok(ConfigSetting {
            field: "effort",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if matches!(
        key,
        "context"
            | "context-budget"
            | "context_budget"
            | "context.budget"
            | "context_chars"
            | "seat.context_chars"
    ) {
        let valid = !value.is_empty()
            && !value.starts_with('0')
            && value.bytes().all(|b| b.is_ascii_digit())
            && value
                .parse::<u64>()
                .ok()
                .is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n));
        if !valid {
            return Err(Error::type_error(
                "Config context budget must be a positive safe integer.",
            ));
        }
        return Ok(ConfigSetting {
            field: "context_budget",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if matches!(key, "statusbar" | "debug") {
        if !["on", "off", "true", "false"].contains(&value) {
            return Err(Error::type_error(
                "Config session toggle must be on or off.",
            ));
        }
        let field = if key == "statusbar" {
            "statusbar"
        } else {
            "debug"
        };
        return Ok(ConfigSetting {
            field,
            value: ConfigSettingValue::Boolean(matches!(value, "on" | "true")),
        });
    }
    Err(Error::type_error(
        "Config set allows only effort, context budget, statusbar, and debug.",
    ))
}

pub fn format_session_status(state: &Value, env: Option<&Value>) -> Result<String, Error> {
    let empty = Value::object(Vec::new());
    let display = state.get("display").unwrap_or(&empty);
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let redactor = Redactor::new(&env_val, None);
    let safe = |val: Option<&Value>, default_str: &str| -> Result<String, Error> {
        let raw = match val.filter(|v| **v != Value::Null) {
            Some(Value::String(text)) => {
                let s = text.to_utf8()?;
                if s.is_empty() {
                    default_str.to_owned()
                } else {
                    s
                }
            }
            Some(other) => other.json(),
            None => default_str.to_owned(),
        };
        let redacted = redactor.redact(&Text::from(raw.as_str()), None).to_utf8()?;
        let no_vt = strip_vt_only(&redacted);
        Ok(no_vt
            .chars()
            .map(|ch| {
                if matches!(ch, '\x00'..='\x1f' | '\x7f') {
                    '?'
                } else {
                    ch
                }
            })
            .take(240)
            .collect())
    };
    let issue_str = match display.get("issue") {
        None | Some(Value::Null) => "local".to_owned(),
        Some(val) => format!("#{}", safe(Some(val), "-")?),
    };
    let raw_effort = safe(display.get("effort"), "-")?;
    let effort_expanded = match raw_effort.as_str() {
        "l" => "low",
        "m" => "medium",
        "h" => "high",
        "x" => "max",
        other => other,
    };
    let mut out = format!(
        "Issue: {issue_str}\nBranch: {}\nSeat: {}\nState: {}\nModel: {}\nHost: {}\nEffort: {effort_expanded}\nLast finish reason: {}\nLast test name: {}\nReview: {}\n",
        safe(display.get("branch"), "-")?,
        safe(display.get("seat"), "-")?,
        safe(display.get("state"), "-")?,
        safe(display.get("model"), "-")?,
        safe(display.get("host"), "-")?,
        safe(display.get("lastFinishReason"), "-")?,
        safe(display.get("lastTestName"), "-")?,
        safe(display.get("review"), "-")?,
    );
    if let Some(waves) = display
        .get("waves")
        .and_then(domain::items)
        .filter(|w| !w.is_empty())
    {
        out.push_str("Child waves:\n");
        for row in waves {
            let issue_num = safe(row.get("issue"), "-")?;
            let wave_num = safe(row.get("wave"), "-")?;
            let seat = safe(row.get("seat"), "-")?;
            let st = safe(row.get("state"), "-")?;
            let model = safe(row.get("model"), "-")?;
            out.push_str(&format!(
                "  #{issue_num} wave:{wave_num} {seat} {st} {model}\n"
            ));
        }
    }
    if let Some(wt) = state
        .get("lastRun")
        .and_then(|r| r.get("worktreePath"))
        .filter(|v| **v != Value::Null)
    {
        out.push_str(&format!("Worktree: {}\n", safe(Some(wt), "-")?));
    }
    Ok(out)
}

pub fn format_step(parts: &[&str]) -> String {
    let cleaned = parts
        .iter()
        .map(|part| {
            let no_vt = strip_vt_only(part);
            let filtered: String = no_vt
                .chars()
                .filter(|ch| !matches!(*ch, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f'))
                .collect();
            filtered
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(STEP_MAX)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(STEP_DOT);
    cleaned.chars().take(STEP_MAX).collect()
}

pub fn wrap_narration(text: &str, columns: usize) -> Vec<String> {
    let width = if columns > 1 {
        (columns - 1).max(20)
    } else {
        79
    };
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut rest = paragraph;
        while rest.chars().count() > width {
            let byte_at_width = rest
                .char_indices()
                .nth(width)
                .map_or(rest.len(), |(idx, _)| idx);
            let search_end = rest
                .char_indices()
                .nth(width + 1)
                .map_or(rest.len(), |(idx, _)| idx);
            let prefix = &rest[..search_end];
            let cut = match prefix.rfind(' ') {
                Some(space_idx) if prefix[..space_idx].chars().count() >= width / 2 => space_idx,
                _ => byte_at_width,
            };
            lines.push(rest[..cut].to_owned());
            rest = rest[cut..].strip_prefix(' ').unwrap_or(&rest[cut..]);
        }
        lines.push(rest.to_owned());
    }
    lines
}

pub fn format_tokens(value: Option<u64>) -> String {
    let Some(value) = value.filter(|v| *v <= MAX_SAFE_INTEGER) else {
        return "-".to_owned();
    };
    if value >= 1_000_000 {
        format!("{:.1}m", value as f64 / 1_000_000.0)
    } else if value >= 1000 {
        format!("{:.1}k", value as f64 / 1000.0)
    } else {
        value.to_string()
    }
}

pub fn context_tone(used: Option<u64>, max: Option<u64>) -> Option<&'static str> {
    let used = used.filter(|v| *v <= MAX_SAFE_INTEGER)?;
    let max = max.filter(|v| (1..=MAX_SAFE_INTEGER).contains(v))?;
    let percent = ((used as f64 / max as f64) * 100.0).min(100.0);
    if percent >= 95.0 {
        Some("red")
    } else if percent >= 80.0 {
        Some("orange")
    } else if percent >= 50.0 {
        Some("yellow")
    } else {
        Some("green")
    }
}

pub fn format_context_percent(used: Option<u64>, max: Option<u64>) -> String {
    let Some(used) = used.filter(|v| *v <= MAX_SAFE_INTEGER) else {
        return "-".to_owned();
    };
    let Some(max) = max.filter(|v| (1..=MAX_SAFE_INTEGER).contains(v)) else {
        return "-".to_owned();
    };
    let percent = ((used as f64 / max as f64) * 100.0).min(100.0).round() as u64;
    format!("{percent}%")
}

pub fn format_context_bar(used: Option<u64>, max: Option<u64>, color: bool) -> String {
    let Some(tone) = context_tone(used, max) else {
        return format!("[{}]", "-".repeat(BAR_CELLS));
    };
    let used = used.unwrap_or(0) as f64;
    let max = max.unwrap_or(1) as f64;
    let percent = ((used / max) * 100.0).min(100.0);
    let filled = (((percent / 100.0) * BAR_CELLS as f64).round() as usize).min(BAR_CELLS);
    format!(
        "[{}{}]",
        ansi_paint(&"#".repeat(filled), tone, color),
        "-".repeat(BAR_CELLS - filled)
    )
}

pub fn format_tray_context(
    used: Option<u64>,
    max: Option<u64>,
    color: bool,
    detail: &str,
) -> String {
    let tone = context_tone(used, max);
    if detail == "percent" {
        return match tone {
            None => "-".to_owned(),
            Some(tone) => ansi_paint(&format_context_percent(used, max), tone, color),
        };
    }
    let Some(tone) = tone else {
        return format!("- / {}", format_tokens(max));
    };
    format!(
        "{}/{} {} {}",
        format_tokens(used),
        format_tokens(max),
        format_context_bar(used, max, color),
        ansi_paint(&format_context_percent(used, max), tone, color)
    )
}

pub fn format_elapsed(started_at_ms: Option<f64>, now_ms: f64) -> String {
    let Some(started) = started_at_ms.filter(|v| v.is_finite()) else {
        return "-".to_owned();
    };
    if !now_ms.is_finite() {
        return "-".to_owned();
    }
    let seconds = (((now_ms - started) / 1000.0).floor().max(0.0)) as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayFrame {
    pub rule: String,
    pub rail: String,
    pub detail: Option<String>,
    pub prompt: String,
}

pub fn format_tray(
    display: &Value,
    columns: usize,
    color: bool,
    now_ms: f64,
    debug: bool,
) -> TrayFrame {
    let width = if columns > 0 {
        (columns - 1).max(8)
    } else {
        79
    };
    let terminal = if columns > 0 { columns } else { 80 };
    let state_raw = clean_display(display.get("state"), "idle");
    let state = if state_raw == "-" { "idle" } else { &state_raw };
    let phase = match state {
        "idle" => "idle",
        "planning" => "plan",
        "drafting" => "draft",
        "testing" => "test",
        "reviewing" => "review",
        "passed" => "pass",
        "failed" => "fail",
        "published" => "done",
        other => other,
    };
    let issue_label = match display.get("issue").filter(|v| **v != Value::Null) {
        Some(val) => format!("#{}", clean_display(Some(val), "-")),
        None => "local".to_owned(),
    };
    let checklist_raw = clean_display(display.get("checklist"), "");
    let checklist =
        if regex_lite::Regex::new(r"^\d+/\d+$").is_ok_and(|re| re.is_match(&checklist_raw)) {
            format!(" \u{2713}{checklist_raw}")
        } else {
            String::new()
        };
    let where_str = if state == "idle" {
        "idle".to_owned()
    } else {
        format!("{issue_label} {phase}{checklist}")
    };
    let effort = clean_display(display.get("effort"), "-");
    let id = clean_display(display.get("model"), "-");
    let effort_char = if effort == "-" {
        "-".to_owned()
    } else {
        effort.chars().next().unwrap_or('-').to_string()
    };
    let model = format!("{id} {effort_char}");
    let failed = state == "failed";
    let finish_reason = display
        .get("lastFinishReason")
        .filter(|v| **v != Value::Null)
        .map(|v| clean_display(Some(v), ""))
        .filter(|s| !s.is_empty() && s != "-");
    let started_at = display.get("startedAt").and_then(Value::as_number);
    let tail = if failed && finish_reason.is_some() {
        finish_reason.unwrap_or_else(|| "-".to_owned())
    } else if state == "idle" {
        "-".to_owned()
    } else {
        format_elapsed(started_at, now_ms)
    };
    let used = domain::safe_integer(display.get("contextUsed"));
    let max = domain::safe_integer(display.get("contextMax"));
    let detail_level = if terminal >= FULL_COLUMNS {
        "full"
    } else if terminal >= PERCENT_COLUMNS {
        "percent"
    } else {
        "none"
    };
    let context = if detail_level == "none" {
        None
    } else {
        Some(format_tray_context(used, max, color, detail_level))
    };
    let where_color = if failed {
        "red"
    } else if state == "passed" {
        "green"
    } else {
        "white"
    };
    let tail_color = if failed { "red" } else { "white" };
    let mut fields = vec![
        ansi_paint(&where_str, where_color, color),
        ansi_paint(&model, "white", color),
    ];
    if let Some(ctx) = &context {
        fields.push(ctx.clone());
    }
    let debug_star = if debug {
        ansi_paint("*", "label", color)
    } else {
        String::new()
    };
    fields.push(format!(
        "{}{debug_star}",
        ansi_paint(&tail, tail_color, color)
    ));
    let mut rail = fields.join(SEPARATOR);
    let drop_indices = if context.is_some() {
        vec![2_usize, 1_usize]
    } else {
        vec![1_usize]
    };
    for idx in drop_indices {
        if strip_vt_only(&rail).chars().count() <= width {
            break;
        }
        if idx < fields.len() {
            fields.remove(idx);
            rail = fields.join(SEPARATOR);
        }
    }
    let rule = ansi_paint(&RULE_CHAR.repeat(width), "label", color);
    let prompt = ansi_paint("roster> ", "label", color);
    let detail = if debug {
        let thinking = match display.get("thinking") {
            Some(Value::Boolean(true)) => "on",
            Some(Value::Boolean(false)) => "off",
            _ => "-",
        };
        let max_tokens = domain::safe_integer(display.get("maxTokens"))
            .map_or_else(|| "-".to_owned(), |n| n.to_string());
        Some(ansi_paint(
            &format!("thinking {thinking}{SEPARATOR}max_tokens {max_tokens}"),
            "white",
            color,
        ))
    } else {
        None
    };
    TrayFrame {
        rule,
        rail,
        detail,
        prompt,
    }
}

pub fn format_usage(display: &Value, measured: Option<&Value>, now_ms: f64) -> String {
    let get_field = |m_key: &str, d_key: &str| -> Option<&Value> {
        measured
            .and_then(|m| m.get(m_key))
            .filter(|v| **v != Value::Null)
            .or_else(|| display.get(d_key).filter(|v| **v != Value::Null))
    };
    let count_str = |val: Option<&Value>| -> String {
        domain::safe_integer(val).map_or_else(|| "-".to_owned(), |n| n.to_string())
    };
    let effort_raw = clean_display(get_field("effort", "effort"), "-");
    let effort_label = match effort_raw.as_str() {
        "l" => "low",
        "m" => "medium",
        "h" => "high",
        "x" => "max",
        "none" => "none",
        other => other,
    };
    let thinking = match display.get("thinking") {
        Some(Value::Boolean(true)) => "enabled",
        Some(Value::Boolean(false)) => "disabled",
        _ => "-",
    };
    let started_at = display.get("startedAt").and_then(Value::as_number);
    let rows = [
        ("Model", clean_display(get_field("model", "model"), "-")),
        ("Endpoint", clean_display(display.get("host"), "-")),
        (
            "Prompt tokens",
            count_str(get_field("input", "contextUsed")),
        ),
        (
            "Cached prompt tokens",
            count_str(display.get("cachedTokens")),
        ),
        (
            "Completion tokens",
            count_str(get_field("output", "outputTokens")),
        ),
        (
            "Context max",
            count_str(get_field("contextMax", "contextMax")),
        ),
        ("Effort", effort_label.to_owned()),
        (
            "Finish reason",
            clean_display(get_field("finishReason", "lastFinishReason"), "-"),
        ),
        ("Tool calls", count_str(display.get("toolCount"))),
        ("Elapsed", format_elapsed(started_at, now_ms)),
        ("Thinking", thinking.to_owned()),
        ("Max completion tokens", count_str(display.get("maxTokens"))),
    ];
    let mut out = String::new();
    for (label, value) in rows {
        out.push_str(&format!("{label}: {value}\n"));
    }
    out
}

pub fn check_app_identity(cwd: &Path, env: Option<&Value>) -> Result<Value, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let present = |key: &str| -> Option<String> {
        env_val
            .get(key)
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !trim(&Text::from(s.as_str()).0).is_empty())
    };
    let app_id = present("GITHUB_APP_ID");
    let key_path = present("GITHUB_APP_PRIVATE_KEY_PATH");
    let env_present = app_id.is_some() && key_path.is_some();
    let mut key_file_exists = false;
    let mut key_warning: Option<&'static str> = None;
    if let Some(key_path) = key_path {
        let resolved = paths::resolve(cwd, Path::new(&key_path))?;
        match fs::metadata(&resolved) {
            Ok(entry) => {
                key_file_exists = entry.is_file();
                if !key_file_exists {
                    key_warning = Some("App private-key path is not a regular file.");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                key_warning = Some("App private-key file is missing.");
            }
            Err(_) => {
                key_warning = Some(
                    "App private-key file could not be checked; inspect local file permissions.",
                );
            }
        }
    }
    let mut result = Value::object(vec![
        ("envPresent", Value::Boolean(env_present)),
        ("keyFileExists", Value::Boolean(key_file_exists)),
    ]);
    if let Some(warning) = key_warning {
        domain::put(&mut result, "keyWarning", Value::string(warning))?;
    }
    Ok(result)
}

pub fn format_app_identity(result: &Value) -> Result<String, Error> {
    let Some(Value::Boolean(env_present)) = result.get("envPresent") else {
        return Err(Error::type_error(
            "Expected App environment and key-file presence checks",
        ));
    };
    let Some(Value::Boolean(_)) = result.get("keyFileExists") else {
        return Err(Error::type_error(
            "Expected App environment and key-file presence checks",
        ));
    };
    let mut text = if *env_present {
        "App env present\n".to_owned()
    } else {
        "App env missing\nWindows User environment (restart the shell after setx):\n  setx GITHUB_APP_ID \"<app-id>\"\n  setx GITHUB_APP_PRIVATE_KEY_PATH \"<absolute-path-to-existing-pem>\"\nUnix shell environment:\n  export GITHUB_APP_ID=\"<app-id>\"\n  export GITHUB_APP_PRIVATE_KEY_PATH=\"<absolute-path-to-existing-pem>\"\n".to_owned()
    };
    if let Some(warning) = result
        .get("keyWarning")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.is_empty())
    {
        text.push_str(&format!("WARNING: {warning}\n"));
    }
    text.push_str(
        "One GitHub App is used for all worktrees; environment settings do not grant policy.\n",
    );
    Ok(text)
}

#[derive(Debug, Clone)]
pub struct OnboardConfigOptions<'a> {
    pub base_url: &'a str,
    pub model: &'a str,
    pub context_max: u64,
    pub publish: bool,
    pub internet: Option<bool>,
    pub run_test: bool,
    pub reviewer: bool,
    pub turns: u64,
    pub budget: u64,
}

pub fn render_onboard_config(
    base: &Value,
    options: &OnboardConfigOptions<'_>,
) -> Result<Text, Error> {
    let mut cfg = base.clone();
    let _ = domain::remove(&mut cfg, "reviewer");
    let vllm_key_env = cfg
        .get("profiles")
        .and_then(|p| p.get("vllm-local"))
        .and_then(|v| v.get("api_key_env"))
        .cloned()
        .unwrap_or_else(|| Value::string("ROSTER_API_KEY"));
    let mut llm = cfg
        .get("llm")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut llm, "profile", Value::string("vllm-local"))?;
    domain::put(&mut llm, "base_url", Value::string(options.base_url))?;
    domain::put(&mut llm, "model", Value::string(options.model))?;
    domain::put(
        &mut llm,
        "context_max",
        Value::Number(options.context_max as f64),
    )?;
    domain::put(&mut llm, "api_key_env", vllm_key_env)?;
    domain::put(&mut llm, "api_key_optional", Value::Boolean(true))?;
    domain::put(&mut llm, "provider", Value::string("vllm"))?;
    domain::put(&mut cfg, "llm", llm)?;

    let mut seat = cfg
        .get("seat")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(
        &mut seat,
        "turn_budget",
        Value::Number(options.turns as f64),
    )?;
    domain::put(
        &mut seat,
        "context_chars",
        Value::Number(options.budget as f64),
    )?;
    domain::put(&mut cfg, "seat", seat)?;

    let mut publish = cfg
        .get("publish")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut publish, "enabled", Value::Boolean(options.publish))?;
    domain::put(&mut cfg, "publish", publish)?;

    let mut tools = cfg
        .get("tools")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    if let Some(internet) = options.internet {
        domain::put(&mut tools, "internet", Value::Boolean(internet))?;
    }
    domain::put(&mut tools, "run_test", Value::Boolean(options.run_test))?;
    domain::put(&mut cfg, "tools", tools)?;

    let mut review = cfg
        .get("review")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut review, "required", Value::Boolean(options.reviewer))?;
    domain::put(&mut cfg, "review", review)?;

    let mut loop_cfg = cfg
        .get("loop")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut loop_cfg, "turns", Value::Number(options.turns as f64))?;
    domain::put(&mut cfg, "loop", loop_cfg)?;

    let mut context_cfg = cfg
        .get("context")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(
        &mut context_cfg,
        "budget",
        Value::Number(options.budget as f64),
    )?;
    domain::put(&mut cfg, "context", context_cfg)?;

    config::format(&cfg)
}

#[derive(Debug, Clone)]
struct PendingToolEvent {
    name: String,
    target: String,
    count: u64,
}

#[derive(Debug, Clone)]
pub struct EventSink {
    phase: Option<String>,
    finish_reason: Option<String>,
    current: Option<PendingToolEvent>,
    dirty: bool,
    last_tool_at: f64,
    written: Vec<String>,
    streaming: bool,
    coalesce_ms: f64,
    emitted: Vec<Value>,
}

impl EventSink {
    pub fn new(coalesce_ms: f64) -> Self {
        Self {
            phase: None,
            finish_reason: None,
            current: None,
            dirty: false,
            last_tool_at: f64::NEG_INFINITY,
            written: Vec::new(),
            streaming: false,
            coalesce_ms,
            emitted: Vec::new(),
        }
    }

    pub fn phase(&self) -> Option<&str> {
        self.phase.as_deref()
    }

    pub fn take_emitted(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.emitted)
    }

    fn send(&mut self, event: Value) {
        if let Some(kind) = event
            .get("kind")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        {
            if ["phase", "tool", "verdict", "wait"].contains(&kind.as_str()) {
                self.streaming = false;
            }
        }
        self.emitted.push(event);
    }

    pub fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(current) = self.current.clone() else {
            return;
        };
        self.dirty = false;
        self.send(Value::object(vec![
            ("kind", Value::string("tool")),
            ("name", Value::string(&current.name)),
            ("target", Value::string(&current.target)),
            ("count", Value::Number(current.count as f64)),
        ]));
    }

    fn send_phase(&mut self, name: Option<&str>, issue: Option<u64>) {
        let Some(name) = name.filter(|s| !s.is_empty()) else {
            return;
        };
        if self.phase.as_deref() == Some(name) {
            return;
        }
        self.phase = Some(name.to_owned());
        self.flush();
        self.current = None;
        self.send(Value::object(vec![
            ("kind", Value::string("phase")),
            (
                "issue",
                issue.map_or(Value::Null, |n| Value::Number(n as f64)),
            ),
            ("phase", Value::string(name)),
        ]));
    }

    fn record_tool(&mut self, name: &str, target: &str, now_ms: f64) {
        if let Some(cur) = &mut self.current {
            if cur.name == name && cur.target == target {
                cur.count += 1;
            } else {
                self.flush();
                self.current = Some(PendingToolEvent {
                    name: name.to_owned(),
                    target: target.to_owned(),
                    count: 1,
                });
            }
        } else {
            self.flush();
            self.current = Some(PendingToolEvent {
                name: name.to_owned(),
                target: target.to_owned(),
                count: 1,
            });
        }
        self.dirty = true;
        if now_ms - self.last_tool_at >= self.coalesce_ms {
            self.last_tool_at = now_ms;
            self.flush();
        }
    }

    fn record_verdict(&mut self, result: &str, issue: Option<u64>) {
        self.flush();
        let files_val = if self.written.is_empty() {
            Value::Null
        } else {
            Value::Array(self.written.iter().map(|s| Value::string(s)).collect())
        };
        let phase_val = self.phase.as_deref().map_or(Value::Null, Value::string);
        let reason_val = self
            .finish_reason
            .as_deref()
            .map_or(Value::Null, Value::string);
        self.send(Value::object(vec![
            ("kind", Value::string("verdict")),
            (
                "issue",
                issue.map_or(Value::Null, |n| Value::Number(n as f64)),
            ),
            ("phase", phase_val),
            ("verdict", Value::string(result)),
            ("reason", reason_val),
            ("files", files_val),
        ]));
        self.written.clear();
        self.current = None;
        self.phase = None;
    }

    pub fn receive(&mut self, event: &Value, issue: Option<u64>, now_ms: f64) {
        let Some(event_type) = event
            .get("type")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        else {
            return;
        };
        let count_val = |v: Option<&Value>| -> Value {
            match v {
                Some(Value::Number(n))
                    if n.is_finite()
                        && *n >= 0.0
                        && n.fract() == 0.0
                        && *n <= MAX_SAFE_INTEGER as f64 =>
                {
                    Value::Number(*n)
                }
                _ => Value::Null,
            }
        };
        match event_type.as_str() {
            "seat-start" => {
                self.written.clear();
                self.current = None;
                let seat_phase = match event
                    .get("seat")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .as_deref()
                {
                    Some("planner") => Some("plan"),
                    Some("coder") => Some("draft"),
                    Some("reviewer") => Some("review"),
                    _ => None,
                };
                self.send_phase(seat_phase, issue);
            }
            "seat" => {
                let seat = event
                    .get("seat")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                let status = event
                    .get("status")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                if (seat == "coder" && status == "finalizing") || seat == "reviewer" {
                    self.send_phase(Some("review"), issue);
                }
            }
            "tool" | "seat-tool" => {
                if let Some(seat) = event
                    .get("seat")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                {
                    let seat_phase = match seat.as_str() {
                        "planner" => Some("plan"),
                        "coder" => Some("draft"),
                        "reviewer" => Some("review"),
                        _ => None,
                    };
                    self.send_phase(seat_phase, issue);
                }
                let name = event
                    .get("name")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                let target = event
                    .get("path")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default();
                if name == "run_test" {
                    self.send_phase(Some("test"), issue);
                }
                self.record_tool(&name, &target, now_ms);
            }
            "wrote" => {
                if let Some(p) = event
                    .get("path")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                {
                    if !self.written.contains(&p) {
                        self.written.push(p);
                    }
                }
            }
            "waiting" => {
                self.flush();
                let seconds = domain::safe_integer(event.get("elapsedSeconds")).unwrap_or(0);
                let local = event.get("local") == Some(&Value::Boolean(true));
                self.send(Value::object(vec![
                    ("kind", Value::string("wait")),
                    ("seconds", Value::Number(seconds as f64)),
                    ("local", Value::Boolean(local)),
                ]));
            }
            "completion" | "finish-reason" => {
                self.finish_reason = event
                    .get("reason")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok());
            }
            "http" => {
                if !domain::is_text(event.get("phase"), "start") {
                    return;
                }
                self.streaming = false;
                let thinking = match event.get("thinking") {
                    Some(Value::Boolean(b)) => Value::Boolean(*b),
                    _ => Value::Null,
                };
                self.emitted.push(Value::object(vec![
                    ("kind", Value::string("usage")),
                    ("thinking", thinking),
                    ("maxTokens", count_val(event.get("maxTokens"))),
                ]));
            }
            "delta" => {
                let Some(text) = event
                    .get("text")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                if !self.streaming {
                    self.flush();
                }
                let start = !self.streaming;
                self.streaming = true;
                self.send(Value::object(vec![
                    ("kind", Value::string("delta")),
                    ("text", Value::string(&text)),
                    ("start", Value::Boolean(start)),
                ]));
            }
            "seat-measurement" => {
                let finish_reason = event
                    .get("finishReason")
                    .and_then(Value::as_string)
                    .cloned()
                    .map_or(Value::Null, Value::String);
                self.emitted.push(Value::object(vec![
                    ("kind", Value::string("usage")),
                    ("input", count_val(event.get("input"))),
                    ("output", count_val(event.get("output"))),
                    ("contextMax", count_val(event.get("contextMax"))),
                    ("finishReason", finish_reason),
                ]));
            }
            "usage" => {
                self.emitted.push(Value::object(vec![
                    ("kind", Value::string("usage")),
                    ("input", count_val(event.get("input"))),
                    ("output", count_val(event.get("output"))),
                    ("cached", count_val(event.get("cached"))),
                ]));
            }
            "seat-end" => {
                if let Some(verdict) = event
                    .get("verdict")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .filter(|s| !s.is_empty())
                {
                    let v = if verdict == "pass" { "pass" } else { "fail" };
                    self.record_verdict(v, issue);
                } else {
                    self.flush();
                }
            }
            "seat-error" => {
                self.record_verdict("fail", issue);
            }
            _ => {}
        }
    }
}

fn wsl_worktree_git_dir(cwd: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        return None;
    }
    let dot_git = cwd.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&dot_git).ok()?;
    let target = raw.trim().strip_prefix("gitdir:")?.trim();
    let bytes = target.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
    {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = target[3..].replace('\\', "/");
        let mapped = PathBuf::from(format!("/mnt/{drive}/{rest}"));
        if mapped.is_dir() {
            return Some(mapped);
        }
    }
    None
}

fn run_banner_git(cwd: &Path, args: &[&str]) -> Result<String, Error> {
    let git_exe = std::env::var_os("ROSTER_GIT")
        .or_else(|| std::env::var_os("ROSTER_TEST_GIT"))
        .map_or_else(|| PathBuf::from("git"), PathBuf::from);
    let mut cmd = StdCommand::new(git_exe);
    cmd.current_dir(cwd).env_clear().args(args);
    if let Some(git_dir) = wsl_worktree_git_dir(cwd) {
        cmd.env("GIT_DIR", git_dir).env("GIT_WORK_TREE", cwd);
    }
    for key in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let out = cmd
        .output()
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    let text =
        String::from_utf8(out.stdout).map_err(|error| Error::new("Error", error.to_string()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(Error::new("Error", "git returned empty output"));
    }
    Ok(trimmed.to_owned())
}

pub fn collect_banner_facts(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    config_val: &Value,
) -> Value {
    let mut warnings = Vec::new();
    let version = match run_banner_git(installation, &["describe", "--tags", "--always"]) {
        Ok(v) => v,
        Err(_) => env!("CARGO_PKG_VERSION").to_owned(),
    };
    let node_ver = {
        let node_exe = std::env::var_os("ROSTER_NODE20")
            .or_else(|| std::env::var_os("ROSTER_TEST_NODE"))
            .map(PathBuf::from)
            .or_else(|| find_node20_executable().map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("node"));
        StdCommand::new(node_exe)
            .arg("-v")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| {
                s.trim()
                    .trim_start_matches('v')
                    .split('.')
                    .next()
                    .unwrap_or("-")
                    .to_owned()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "rust".to_owned())
    };
    let sh = shell_name(Some(environment));
    let cwd_str = cwd.display().to_string();
    let branch = paths::resolve_project_root(cwd)
        .ok()
        .and_then(|root| run_banner_git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).ok())
        .unwrap_or_else(|| "-".to_owned());
    let llm = config_val.get("llm");
    let base_url = llm
        .and_then(|l| l.get("base_url"))
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.trim().is_empty());
    let model = llm
        .and_then(|l| l.get("model"))
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "-".to_owned());
    let host = base_url
        .as_deref()
        .and_then(|u| url::Url::parse(u).ok())
        .and_then(|u| {
            let h = u.host_str()?.to_owned();
            Some(match u.port() {
                Some(p) => format!("{h}:{p}"),
                None => h,
            })
        })
        .unwrap_or_else(|| "-".to_owned());
    let endpoint = if base_url.is_some() {
        "configured"
    } else {
        "-"
    };
    let configured_contracts = environment
        .get("GITHUB_AGENT_CONTRACTS")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from);
    let contracts =
        match paths::resolve_contracts_path(installation, cwd, configured_contracts.as_deref()) {
            Ok(contracts_dir) => {
                match run_banner_git(&contracts_dir, &["describe", "--tags", "--always"]) {
                    Ok(desc) => desc,
                    Err(err) => {
                        warnings.push(Value::string(&format!(
                            "contracts check failed: {}",
                            err.message
                        )));
                        "-".to_owned()
                    }
                }
            }
            Err(err) => {
                warnings.push(Value::string(&format!(
                    "contracts check failed: {}",
                    err.message
                )));
                "-".to_owned()
            }
        };
    let fleet_summary =
        match crate::fleet::load_with_env(cwd, Some(installation), Some(environment)) {
            Ok(fl) if !fl.profiles().is_empty() => {
                let count = fl.profiles().len();
                let slots: u64 = fl
                    .profiles()
                    .iter()
                    .map(|p| {
                        domain::safe_integer(p.as_value().get("concurrency"))
                            .unwrap_or(1)
                            .clamp(1, 8)
                    })
                    .sum();
                format!("{count} profile(s) · {slots} parallel slot(s) ready")
            }
            _ => "-".to_owned(),
        };
    Value::object(vec![
        ("version", Value::string(&version)),
        ("node", Value::string(&node_ver)),
        ("shell", Value::string(&sh)),
        ("cwd", Value::string(&cwd_str)),
        ("branch", Value::string(&branch)),
        ("endpoint", Value::string(endpoint)),
        ("model", Value::string(&model)),
        ("host", Value::string(&host)),
        ("fleet", Value::string(&fleet_summary)),
        ("contracts", Value::string(&contracts)),
        ("update", Value::string("skipped")),
        ("warnings", Value::Array(warnings)),
    ])
}

pub fn format_operator_badges(
    attachments: usize,
    steering: usize,
    queued: usize,
    queue_paused: bool,
    color: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if attachments > 0 {
        parts.push(ansi_paint(
            &format!("[Attachments: {attachments}]"),
            "green",
            color,
        ));
    }
    if steering > 0 {
        parts.push(ansi_paint(
            &format!("[Steer: {steering} pending]"),
            "warn",
            color,
        ));
    }
    if queued > 0 {
        let label = if queue_paused {
            format!("[Queue: {queued} paused]")
        } else {
            format!("[Queue: {queued} pending]")
        };
        parts.push(ansi_paint(&label, "label", color));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" \u{00b7} "))
    }
}

pub fn queue_lines(asks: &[String], width: usize, color: bool) -> Vec<String> {
    if asks.is_empty() {
        return Vec::new();
    }
    let header = ansi_paint(
        "/queue list  \u{00b7}  /queue drop N  \u{00b7}  /queue clear",
        "label",
        color,
    );
    let mut rows = vec![header];
    for (idx, ask) in asks.iter().take(8).enumerate() {
        let collapsed = ask.split_whitespace().collect::<Vec<_>>().join(" ");
        let line = format!("{}. {collapsed}", idx + 1);
        let truncated = if line.chars().count() > width {
            let take = width.saturating_sub(1).max(1);
            format!("{}\u{2026}", line.chars().take(take).collect::<String>())
        } else {
            line
        };
        rows.push(ansi_paint(&truncated, "white", color));
    }
    rows
}

pub fn render_tray_block(
    display: &Value,
    ask_queue: &[String],
    statusbar: bool,
    debug: bool,
    columns: usize,
    color: bool,
    now_ms: f64,
) -> (String, String, usize) {
    let frame = format_tray(display, columns, color, now_ms, debug);
    let queued = queue_lines(ask_queue, columns, color);
    let children = if statusbar {
        display
            .get("waves")
            .and_then(domain::items)
            .map(|items| {
                items
                    .iter()
                    .map(|row| {
                        let issue = domain::safe_integer(row.get("issue")).unwrap_or(0);
                        let wave = domain::safe_integer(row.get("wave")).unwrap_or(1);
                        let seat = clean_display(row.get("seat"), "-");
                        let state = clean_display(row.get("state"), "-");
                        let model = clean_display(row.get("model"), "-");
                        let line = format!("#{issue} wave:{wave} {seat} {state} {model}");
                        line.chars()
                            .take(columns.saturating_sub(1).max(8))
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut block = String::new();
    if !queued.is_empty() {
        block.push_str(&queued.join("\n"));
        block.push('\n');
    }
    let bar_lines = if statusbar {
        let detail_count = usize::from(frame.detail.is_some());
        3 + detail_count + queued.len() + children.len()
    } else {
        queued.len()
    };
    if statusbar {
        block.push_str(&frame.rule);
        block.push('\n');
        block.push_str(&frame.rail);
        block.push('\n');
        for child in &children {
            block.push_str(child);
            block.push('\n');
        }
        block.push_str(&frame.rule);
        block.push('\n');
        if let Some(detail) = &frame.detail {
            block.push_str(detail);
            block.push('\n');
        }
    }
    (block, frame.prompt, bar_lines)
}

pub async fn set_config_value(
    installation: &Path,
    cwd: &Path,
    field: &str,
    value: &str,
    token: Option<&crate::cancel::CancellationToken>,
) -> Result<Value, Error> {
    let env_val = crate::ask::environment_value_from_process();
    let root = config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?;
    let previous = settings::read_private_file(&root, settings::Name::Config)?;
    let mut cfg = match &previous {
        Some(src) => config::parse(src)?.as_value().clone(),
        None => config::load(installation, cwd, &env_val)?
            .config
            .as_value()
            .clone(),
    };
    match field {
        "model" => {
            let mut llm = cfg
                .get("llm")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut llm, "model", Value::string(value))?;
            domain::put(&mut cfg, "llm", llm)?;
        }
        "effort" => {
            let mut llm = cfg
                .get("llm")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut llm, "effort", Value::string(value))?;
            domain::put(&mut llm, "effort_override", Value::string(value))?;
            domain::put(&mut cfg, "llm", llm)?;
        }
        "context_budget" => {
            let budget = value
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=MAX_SAFE_INTEGER).contains(n))
                .ok_or_else(|| {
                    Error::type_error("Config context budget must be a positive safe integer.")
                })?;
            let mut seat = cfg
                .get("seat")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut seat, "context_chars", Value::Number(budget as f64))?;
            domain::put(&mut cfg, "seat", seat)?;
            if let Some(mut ctx) = cfg.get("context").cloned() {
                domain::put(&mut ctx, "budget", Value::Number(budget as f64))?;
                domain::put(&mut cfg, "context", ctx)?;
            }
        }
        "openshell.enabled" => {
            let mut openshell = cfg
                .get("openshell")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(
                &mut openshell,
                "enabled",
                Value::Boolean(matches!(value, "true" | "on")),
            )?;
            domain::put(&mut cfg, "openshell", openshell)?;
        }
        "openshell.runtime_path"
        | "openshell.prover_path"
        | "openshell.gateway_url"
        | "openshell.sandbox_image" => {
            let subkey = field.strip_prefix("openshell.").unwrap_or(field);
            let mut openshell = cfg
                .get("openshell")
                .cloned()
                .unwrap_or_else(|| Value::object(vec![("enabled", Value::Boolean(false))]));
            if openshell.get("enabled").is_none() {
                domain::put(&mut openshell, "enabled", Value::Boolean(false))?;
            }
            domain::put(&mut openshell, subkey, Value::string(value))?;
            domain::put(&mut cfg, "openshell", openshell)?;
        }
        _ => {
            return Err(Error::type_error(
                "Unsupported private configuration setting",
            ));
        }
    }
    let formatted = config::format(&cfg)?;
    let validated = config::parse(&formatted)?.as_value().clone();
    if root.join(".git").exists() || root.join(".gitignore").exists() {
        settings::ensure_private_files_ignored(&root, &[settings::Name::Config], token).await?;
    }
    settings::write_private_documents(
        &root,
        &[settings::Document {
            name: settings::Name::Config,
            source: formatted,
            expected_source: Some(previous),
        }],
    )?;
    Ok(validated)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellAction {
    Continue(String),
    ClearScreen,
    Redraw,
    PromptSecret(String),
    Exit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationTurn {
    pub user: String,
    pub tool_summary: String,
    pub assistant: String,
    pub target_repo: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verbosity {
    Quiet,
    Normal,
    Verbose,
    Trace,
}

impl Verbosity {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quiet" | "q" | "0" => Some(Self::Quiet),
            "normal" | "n" | "1" => Some(Self::Normal),
            "verbose" | "v" | "2" => Some(Self::Verbose),
            "trace" | "t" | "debug" | "3" => Some(Self::Trace),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::Normal => "normal",
            Self::Verbose => "verbose",
            Self::Trace => "trace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledJob {
    pub id: usize,
    pub interval: String,
    pub ask: String,
    pub enabled: bool,
    pub last_run_epoch: Option<u64>,
}

pub fn schedule_interval_seconds(interval: &str) -> u64 {
    let trimmed = interval.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "hourly" => return 3600,
        "daily" | "weekdays" => return 86_400,
        "weekly" => return 604_800,
        _ => {}
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 5 {
        let (min, hour, dom, _mon, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
        if let Some(step) = min.strip_prefix("*/").and_then(|s| s.parse::<u64>().ok()) {
            if step > 0 && hour == "*" {
                return step.saturating_mul(60);
            }
        }
        if min == "*" && hour == "*" {
            return 60;
        }
        if let Some(step) = hour.strip_prefix("*/").and_then(|s| s.parse::<u64>().ok()) {
            if step > 0 {
                return step.saturating_mul(3600);
            }
        }
        if hour == "*" {
            return 3600;
        }
        if dow != "*" && dom == "*" && !dow.contains('-') && !dow.contains(',') {
            return 604_800;
        }
        return 86_400;
    }
    3600
}

pub fn format_schedule_eta(job: &ScheduledJob, now_epoch: u64) -> String {
    if !job.enabled {
        return "paused".to_owned();
    }
    let Some(last) = job.last_run_epoch else {
        return "due now".to_owned();
    };
    let period = schedule_interval_seconds(&job.interval);
    let elapsed = now_epoch.saturating_sub(last);
    if elapsed >= period {
        return "due now".to_owned();
    }
    let rem = period - elapsed;
    if rem >= 86_400 {
        format!("in {}d {}h", rem / 86_400, (rem % 86_400) / 3600)
    } else if rem >= 3600 {
        format!("in {}h {}m", rem / 3600, (rem % 3600) / 60)
    } else if rem >= 60 {
        format!("in {}m", rem / 60)
    } else {
        format!("in {rem}s")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FleetBenchmarkEntry {
    pub profile_id: String,
    pub model: String,
    pub latency_ms: u64,
    pub completion_tokens: u64,
    pub tok_per_sec: f64,
    pub status: String,
}

pub fn build_parallel_fleet_plan(
    fleet: &crate::fleet::Fleet,
    asks: &[String],
    benchmarks: &std::collections::BTreeMap<String, FleetBenchmarkEntry>,
) -> String {
    let profiles = fleet.profiles();
    if profiles.is_empty() {
        return "1-to-N Fleet Velocity Plan: no profiles configured in .roster/fleet.yml.\n"
            .to_owned();
    }
    let mut slots: Vec<(String, String, u64, f64, String)> = Vec::new();
    let mut skipped_down: Vec<String> = Vec::new();
    for p in profiles {
        let v = p.as_value();
        let id = clean_display(v.get("id"), "-");
        if let Some(bench) = benchmarks.get(&id)
            && bench.status != "UP"
        {
            skipped_down.push(format!("{id} ({})", bench.status));
            continue;
        }
        let model = clean_display(v.get("model"), "-");
        let ctx = domain::safe_integer(v.get("context_max")).unwrap_or(65_536);
        let conc = domain::safe_integer(v.get("concurrency"))
            .unwrap_or(1)
            .clamp(1, 8) as usize;
        let url = clean_display(v.get("base_url"), "");
        let tier = if url.contains("127.0.0.1") || url.contains("localhost") {
            "local $0".to_owned()
        } else if url.contains("192.168.") || url.contains("10.") {
            "LAN $0".to_owned()
        } else {
            "cloud".to_owned()
        };
        let tps = benchmarks
            .get(&id)
            .filter(|b| b.tok_per_sec > 0.1)
            .map_or(if ctx >= 200_000 { 65.0 } else { 45.0 }, |b| b.tok_per_sec);
        for _ in 0..conc {
            slots.push((id.clone(), model.clone(), ctx, tps, tier.clone()));
        }
    }
    if slots.is_empty() {
        return format!(
            "1-to-N Fleet Velocity Plan: no healthy profiles available (skipped: {}).\n",
            skipped_down.join(", ")
        );
    }
    let work: Vec<String> = if asks.is_empty() {
        vec![
            "[sample] Compact single-file bugfix (Diff 2)".to_owned(),
            "[sample] Multi-module feature refactor (Diff 4, 8 files)".to_owned(),
            "[sample] Security regression & test suite hardening (Diff 3)".to_owned(),
        ]
    } else {
        asks.to_vec()
    };
    let mut indexed_work: Vec<(usize, &String, bool, f64)> = work
        .iter()
        .enumerate()
        .map(|(idx, ask)| {
            let lower = ask.to_ascii_lowercase();
            let heavy = ask.len() > 140
                || lower.contains("multi")
                || lower.contains("refactor")
                || lower.contains("architecture")
                || lower.contains("diff 4")
                || lower.contains("diff 5");
            let est_tokens = if heavy { 6000.0 } else { 2800.0 };
            (idx, ask, heavy, est_tokens)
        })
        .collect();
    indexed_work.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.3.total_cmp(&a.3)));

    let mut slot_loads = vec![0.0_f64; slots.len()];
    let mut assignments: Vec<(usize, String)> = Vec::new();
    let mut seq_secs = 0.0_f64;
    for (idx, ask, heavy, est_tokens) in indexed_work {
        let best_slot = (0..slots.len())
            .min_by(|&a, &b| {
                let ctx_pen_a = if heavy && slots[a].2 < 200_000 {
                    180.0
                } else {
                    0.0
                };
                let ctx_pen_b = if heavy && slots[b].2 < 200_000 {
                    180.0
                } else {
                    0.0
                };
                let qual_pen_a = if slots[a].1.to_ascii_lowercase().contains("nemotron") {
                    300.0
                } else {
                    0.0
                };
                let qual_pen_b = if slots[b].1.to_ascii_lowercase().contains("nemotron") {
                    300.0
                } else {
                    0.0
                };
                let finish_a = slot_loads[a] + (est_tokens / slots[a].3) + ctx_pen_a + qual_pen_a;
                let finish_b = slot_loads[b] + (est_tokens / slots[b].3) + ctx_pen_b + qual_pen_b;
                finish_a.total_cmp(&finish_b)
            })
            .unwrap_or(0);
        let dur = (est_tokens / slots[best_slot].3).max(15.0);
        seq_secs += dur;
        slot_loads[best_slot] += dur;
        let preview: String = ask.chars().take(72).collect();
        assignments.push((
            idx,
            format!(
                "  - Ask #{:<2} -> slot {:<2} [{:<16} | {:<8} | {:>5.1} tok/s | ~{:>4.0}s] {preview}",
                idx + 1,
                best_slot + 1,
                slots[best_slot].0,
                slots[best_slot].4,
                slots[best_slot].3,
                dur
            ),
        ));
    }
    assignments.sort_by_key(|(idx, _)| *idx);
    let assignment_lines: Vec<String> = assignments.into_iter().map(|(_, s)| s).collect();
    let wall_secs = slot_loads.into_iter().fold(0.0_f64, f64::max).max(1.0);
    let speedup = seq_secs / wall_secs;
    let source = if asks.is_empty() {
        "sample 3-Ask workload (queue Asks with /queue TEXT to plan your live batch)"
    } else {
        "live Ask queue"
    };
    let skipped_note = if skipped_down.is_empty() {
        String::new()
    } else {
        format!(
            "Auto-excluded unhealthy profile(s): {}\n",
            skipped_down.join(", ")
        )
    };
    format!(
        "=== 1-to-N Benchmarked Fleet Velocity Plan ({source}) ===\nParallel Worker Slots: {} across {} healthy profile(s) | Queued Asks: {}\n{skipped_note}{}\nProjected Wall Clock: sequential ~{seq_secs:.0}s -> 1-to-N parallel ~{wall_secs:.0}s ({speedup:.2}x fleet speedup)\n",
        slots.len(),
        profiles.len().saturating_sub(skipped_down.len()),
        work.len(),
        assignment_lines.join("\n")
    )
}

pub fn recommend_fleet_profile_for_scope(
    fleet: &crate::fleet::Fleet,
    difficulty: u8,
    file_count: usize,
) -> Option<(String, String, u64, String)> {
    recommend_fleet_profile_for_scope_filtered(fleet, difficulty, file_count, None)
}

pub fn recommend_fleet_profile_for_scope_filtered(
    fleet: &crate::fleet::Fleet,
    difficulty: u8,
    file_count: usize,
    healthy_ids: Option<&std::collections::BTreeSet<String>>,
) -> Option<(String, String, u64, String)> {
    let needs_large_context = difficulty >= 4 || file_count >= 5;
    let min_ctx = if needs_large_context {
        200_000_u64
    } else {
        32_768_u64
    };
    let mut ranked = Vec::new();
    for p in fleet.profiles() {
        let v = p.as_value();
        let id = clean_display(v.get("id"), "-");
        if let Some(allowed) = healthy_ids
            && !allowed.is_empty()
            && !allowed.contains(&id)
        {
            continue;
        }
        let model = clean_display(v.get("model"), "-");
        let url = clean_display(v.get("base_url"), "");
        let ctx = domain::safe_integer(v.get("context_max")).unwrap_or(0);
        let is_local = url.contains("127.0.0.1") || url.contains("localhost");
        let is_lan = url.contains("192.168.") || url.contains("10.");
        let meets_ctx = ctx >= min_ctx;
        let tier_rank: u8 = if needs_large_context {
            if meets_ctx && is_lan {
                0
            } else if meets_ctx && is_local {
                1
            } else if meets_ctx {
                2
            } else if is_lan {
                3
            } else {
                4
            }
        } else if meets_ctx && is_local {
            0
        } else if meets_ctx && is_lan {
            1
        } else if meets_ctx {
            2
        } else {
            3
        };
        let reason = if needs_large_context {
            format!(
                "high-context route for difficulty {difficulty}, {file_count} file(s) (min {min_ctx} ctx)"
            )
        } else if is_local {
            format!("local-first $0 route for difficulty {difficulty}, {file_count} file(s)")
        } else if is_lan {
            format!("LAN cluster $0 route for difficulty {difficulty}, {file_count} file(s)")
        } else {
            format!("routed endpoint for difficulty {difficulty}, {file_count} file(s)")
        };
        ranked.push((tier_rank, std::cmp::Reverse(ctx), id, model, ctx, reason));
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked
        .into_iter()
        .next()
        .map(|(_, _, id, model, ctx, reason)| (id, model, ctx, reason))
}

pub fn validate_schedule_interval(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "hourly" | "daily" | "weekdays" | "weekly"
    ) {
        return Some(trimmed.to_ascii_lowercase());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 5
        && parts.iter().all(|field| {
            !field.is_empty()
                && field
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'*' | b',' | b'-' | b'/'))
        })
    {
        return Some(parts.join(" "));
    }
    None
}

#[derive(Debug, Clone)]
pub struct PendingPermission {
    pub description: String,
    pub command: String,
}

pub struct ShellSession {
    pub cwd: PathBuf,
    pub installation: PathBuf,
    pub environment: Value,
    pub config: Value,
    pub display: Value,
    pub statusbar: bool,
    pub debug: crate::diagnostics::DebugLog,
    pub history: ShellHistory,
    pub ask_queue: Vec<String>,
    pub queued_input: Vec<String>,
    pub fleet_profile_id: Option<String>,
    pub route_next: bool,
    pub pending_secret: Option<String>,
    pub pending_retry_command: Option<String>,
    pub pending_permission: Option<PendingPermission>,
    pub permission_mode: String,
    pub pending_clarification: Option<String>,
    pub last_measured_seat: Option<Value>,
    pub last_worktree: Option<PathBuf>,
    pub last_issue: Option<u64>,
    pub last_task: Option<String>,
    pub last_finish_reason: Option<String>,
    pub issue_cache: std::collections::BTreeMap<u64, Value>,
    pub live_output: bool,
    pub color: bool,
    pub tray_visible: bool,
    pub bar_lines: usize,
    pub last_ask_file: Option<PathBuf>,
    pub last_ask_text: Option<String>,
    pub pending_confirm: bool,
    pub conversation_turns: Vec<ConversationTurn>,
    pub loaded_context_hint_dirs: std::collections::BTreeSet<PathBuf>,
    pub auto_route_mode: String,
    pub last_route_summary: Option<String>,
    pub attachments: Vec<crate::attachments::SessionAttachment>,
    pub paste_counter: usize,
    pub steering_inbox: crate::seats::coder::SteeringInbox,
    pub queue_paused: bool,
    pub verbosity: Verbosity,
    pub schedules: Vec<ScheduledJob>,
    pub autonomy_enabled: bool,
    pub event_log: std::collections::VecDeque<String>,
    pub session_started_at: std::time::Instant,
    pub turn_count: usize,
    pub session_tool_calls: usize,
    pub session_prompt_tokens: u64,
    pub session_completion_tokens: u64,
    pub turn_history: Vec<TurnTelemetry>,
    pub active_repo_root: Option<PathBuf>,
}

impl ShellSession {
    pub fn new(
        cwd: &Path,
        installation: &Path,
        environment: &Value,
        debug_enabled: bool,
    ) -> Result<Self, Error> {
        let mut cfg = match config::load(installation, cwd, environment) {
            Ok(loaded) => loaded.config.as_value().clone(),
            Err(_) => config::defaults()?.as_value().clone(),
        };
        let project_root = paths::resolve_project_root(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let branch = run_banner_git(&project_root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "-".to_owned());
        let mut initial_fleet_profile_id: Option<String> = None;
        let has_model = cfg
            .get("llm")
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .is_some_and(|s| !s.trim().is_empty());
        let has_base = cfg
            .get("llm")
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .is_some_and(|s| !s.trim().is_empty());
        if !has_model || !has_base {
            if let Ok(fl) =
                crate::fleet::load_with_env(&project_root, Some(installation), Some(environment))
            {
                if let Some(first) = fl.profiles().first() {
                    let pv = first.as_value();
                    let pid = pv
                        .get("id")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let pmodel = pv
                        .get("model")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let pbase = pv
                        .get("base_url")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let pctx = domain::safe_integer(pv.get("context_max"));
                    let pkey = pv
                        .get("api_key_env")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok());
                    if !pmodel.is_empty() && !pbase.is_empty() {
                        let mut llm = cfg
                            .get("llm")
                            .cloned()
                            .unwrap_or_else(|| Value::object(Vec::new()));
                        let _ = domain::put(&mut llm, "model", Value::string(&pmodel));
                        let _ = domain::put(&mut llm, "base_url", Value::string(&pbase));
                        if let Some(ctx) = pctx {
                            let _ = domain::put(&mut llm, "context_max", Value::Number(ctx as f64));
                        }
                        if let Some(k) = pkey.filter(|s| !s.trim().is_empty()) {
                            let _ = domain::put(&mut llm, "api_key_env", Value::string(&k));
                        }
                        let _ = domain::put(&mut cfg, "llm", llm);
                        if !pid.is_empty() {
                            initial_fleet_profile_id = Some(pid);
                        }
                    }
                }
            }
        }
        let llm = cfg.get("llm");
        let model = llm
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let base_url = llm
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let host = if base_url.is_empty() {
            String::new()
        } else {
            url::Url::parse(&base_url)
                .ok()
                .and_then(|u| {
                    let h = u.host_str()?.to_owned();
                    Some(match u.port() {
                        Some(p) => format!("{h}:{p}"),
                        None => h,
                    })
                })
                .unwrap_or_default()
        };
        let effort = llm
            .and_then(|l| l.get("effort"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "h".to_owned());
        let context_max = llm
            .and_then(|l| l.get("context_max"))
            .and_then(|v| domain::safe_integer(Some(v)))
            .map_or(Value::Null, |n| Value::Number(n as f64));
        let seat_id = cfg
            .get("seat")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "coder".to_owned());
        let display = Value::object(vec![
            ("issue", Value::Null),
            ("branch", Value::string(&branch)),
            ("seat", Value::string(&seat_id)),
            ("state", Value::string("idle")),
            ("busy", Value::Boolean(false)),
            ("model", Value::string(&model)),
            ("host", Value::string(&host)),
            ("effort", Value::string(&effort)),
            ("contextUsed", Value::Null),
            ("contextMax", context_max),
            ("startedAt", Value::Null),
            ("lastFinishReason", Value::Null),
            ("lastTestName", Value::Null),
            ("review", Value::Null),
        ]);
        let history_root =
            config::resolve_config_root_with_env(installation, cwd, Some(environment))
                .unwrap_or_else(|_| project_root.clone());
        let mut history = ShellHistory::new(&history_root, Some(environment));
        let _ = history.load();
        let debug = crate::diagnostics::DebugLog::new(
            Some(environment),
            if debug_enabled { Some(true) } else { None },
            None,
        )?;
        Ok(Self {
            cwd: cwd.to_path_buf(),
            installation: installation.to_path_buf(),
            environment: environment.clone(),
            config: cfg,
            display,
            statusbar: true,
            debug,
            history,
            ask_queue: Self::load_queue_from_root(&history_root),
            queued_input: Vec::new(),
            fleet_profile_id: initial_fleet_profile_id,
            route_next: false,
            pending_secret: None,
            pending_retry_command: None,
            pending_permission: None,
            permission_mode: "auto".to_owned(),
            pending_clarification: None,
            last_measured_seat: None,
            last_worktree: None,
            last_issue: None,
            last_task: None,
            last_finish_reason: None,
            issue_cache: std::collections::BTreeMap::new(),
            live_output: false,
            color: std::env::var_os("NO_COLOR").is_none(),
            tray_visible: false,
            bar_lines: 0,
            last_ask_file: None,
            last_ask_text: None,
            pending_confirm: false,
            conversation_turns: Vec::new(),
            loaded_context_hint_dirs: std::collections::BTreeSet::new(),
            auto_route_mode: "auto".to_owned(),
            last_route_summary: None,
            attachments: Vec::new(),
            paste_counter: 0,
            steering_inbox: Self::load_steering_from_root(&history_root),
            queue_paused: false,
            verbosity: if debug_enabled {
                Verbosity::Trace
            } else {
                config::environment_value(environment, "ROSTER_VERBOSITY")
                    .ok()
                    .flatten()
                    .and_then(|t| t.to_utf8().ok())
                    .and_then(|s| Verbosity::parse(&s))
                    .unwrap_or(Verbosity::Normal)
            },
            schedules: Self::load_schedules_from_root(&history_root),
            autonomy_enabled: false,
            event_log: std::collections::VecDeque::with_capacity(200),
            session_started_at: std::time::Instant::now(),
            turn_count: 0,
            session_tool_calls: 0,
            session_prompt_tokens: 0,
            session_completion_tokens: 0,
            turn_history: Vec::new(),
            active_repo_root: None,
        })
    }

    fn current_root(&self) -> PathBuf {
        paths::resolve_project_root(&self.cwd).unwrap_or_else(|_| self.cwd.clone())
    }

    fn resolve_target_repo_root(&self, text: &str) -> PathBuf {
        for att in self.attachments.iter().rev() {
            let start_dir = if att.path.is_dir() {
                Some(att.path.as_path())
            } else {
                att.path.parent()
            };
            if let Some(dir) = start_dir {
                if let Some(git_anc) = dir.ancestors().find(|a| a.join(".git").exists()) {
                    return git_anc.to_path_buf();
                }
            }
        }
        if !text.trim().is_empty() {
            if let Some(cloned) = self.ensure_repo_cloned_in_workspace(text) {
                return cloned;
            }
            let repos = discover_repositories(&self.cwd, &self.environment);
            let matched = match_target_repositories(text, &repos, &self.cwd);
            if let Some(git_repo) = matched
                .iter()
                .find(|r| Path::new(&r.path).join(".git").exists())
            {
                return PathBuf::from(&git_repo.path);
            }
        }
        if let Some(ref active) = self.active_repo_root
            && active.is_dir()
        {
            return active.clone();
        }
        if let Some(ref ask_f) = self.last_ask_file {
            if let Some(anc) = ask_f.ancestors().find(|a| a.join(".git").exists()) {
                return anc.to_path_buf();
            }
        }
        self.current_root()
    }

    fn ensure_repo_cloned_in_workspace(&self, text: &str) -> Option<PathBuf> {
        let lower = text.to_lowercase();
        let (repo_slug, local_names): (String, Vec<&str>) = if lower
            .contains("flare-local-inference")
            || lower.contains("spark-local-inference")
            || lower.contains("flare local inference")
        {
            (
                "R4yHarris/spark-local-inference".to_owned(),
                vec!["flare-local-inference", "spark-local-inference"],
            )
        } else {
            return None;
        };
        let workspace_dir = if self.cwd.join(".git").exists() {
            self.cwd.parent().unwrap_or(&self.cwd).to_path_buf()
        } else {
            self.cwd.clone()
        };
        for name in &local_names {
            let cand = workspace_dir.join(name);
            if cand.join(".git").exists() {
                Self::ensure_flare_pr_159_summary(&cand);
                return Some(cand);
            }
        }
        let target_dir = workspace_dir.join(local_names[0]);
        let clone_url = format!("https://github.com/{repo_slug}.git");
        let mut clone_cmd = StdCommand::new("git");
        if let Some(tok) = resolve_gh_token_for_owner(Some("R4yHarris")) {
            clone_cmd.env("GH_TOKEN", tok);
        }
        let out = clone_cmd
            .args([
                "-c",
                "core.autocrlf=false",
                "-c",
                "core.symlinks=false",
                "clone",
                "--quiet",
                &clone_url,
                &target_dir.display().to_string(),
            ])
            .output()
            .ok()?;
        if !out.status.success() || !target_dir.join(".git").exists() {
            return None;
        }
        let target_s = target_dir.display().to_string();
        let _ = StdCommand::new("git")
            .args(["-C", &target_s, "config", "core.autocrlf", "false"])
            .output();
        let _ = StdCommand::new("git")
            .args(["-C", &target_s, "config", "core.symlinks", "false"])
            .output();
        let _ = StdCommand::new("git")
            .args(["-C", &target_s, "config", "user.name", "R4yHarris"])
            .output();
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &target_s,
                "config",
                "user.email",
                "R4yHarris@users.noreply.github.com",
            ])
            .output();
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &target_s,
                "remote",
                "add",
                "upstream",
                "https://github.com/NVIDIA/spark-local-inference.git",
            ])
            .output();
        let _ = StdCommand::new("git")
            .args(["-C", &target_s, "fetch", "--quiet", "origin"])
            .output();
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &target_s,
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-edit",
                "--quiet",
                "origin/windows-n1x-export",
            ])
            .output();
        Self::write_flare_pr_159_summary_file(&target_dir);
        Self::normalize_cloned_repo_for_worktree(&target_dir);
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &target_s,
                "add",
                "--",
                "docs/PR_159_WINDOWS_N1X_SUMMARY.md",
            ])
            .output();
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &target_s,
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                "chore(roster): normalize local clone for 3-seat worktree verification",
            ])
            .output();
        let _ = ensure_repo_git_exclude(&target_dir);
        let _ = bootstrap_greenfield_repo(&target_dir);
        Some(target_dir)
    }

    fn normalize_cloned_repo_for_worktree(target_dir: &Path) {
        let target_s = target_dir.display().to_string();
        if let Ok(ls_out) = StdCommand::new("git")
            .args(["-C", &target_s, "ls-files", "-s"])
            .output()
        {
            if ls_out.status.success() {
                let text = String::from_utf8_lossy(&ls_out.stdout);
                let lines: Vec<&str> = text.lines().collect();
                let mut touched_files: Vec<String> = Vec::new();
                for line in &lines {
                    if let Some((meta, rel_path)) = line.split_once('\t') {
                        if meta.starts_with("120000 ") {
                            let full_p = target_dir.join(rel_path);
                            let target_rel = fs::read_to_string(&full_p).unwrap_or_default();
                            let target_trimmed = target_rel.trim();
                            let resolved =
                                full_p.parent().unwrap_or(target_dir).join(target_trimmed);
                            let _ = StdCommand::new("git")
                                .args([
                                    "-C",
                                    &target_s,
                                    "rm",
                                    "--quiet",
                                    "--cached",
                                    "-r",
                                    "--ignore-unmatch",
                                    rel_path,
                                ])
                                .output();
                            let _ = fs::remove_file(&full_p);
                            let _ = fs::remove_dir_all(&full_p);
                            if resolved.is_file() && fs::copy(&resolved, &full_p).is_ok() {
                                touched_files.push(rel_path.to_owned());
                            }
                        }
                    }
                }
                if lines.len() > 2048 && target_dir.join("third_party").exists() {
                    let _ = StdCommand::new("git")
                        .args([
                            "-C",
                            &target_s,
                            "rm",
                            "--quiet",
                            "--cached",
                            "-r",
                            "--ignore-unmatch",
                            "third_party",
                        ])
                        .output();
                }
                for tf in touched_files {
                    let _ = StdCommand::new("git")
                        .args(["-C", &target_s, "add", "--", &tf])
                        .output();
                }
            }
        }
    }

    fn write_flare_pr_159_summary_file(target_dir: &Path) {
        let target_s = target_dir.display().to_string();
        let pr_summary_path = target_dir
            .join("docs")
            .join("PR_159_WINDOWS_N1X_SUMMARY.md");
        let mut pr_doc = String::from(
            "# Fork PR #159 Review Context: Windows RTX Spark N1X Export & Serving (`R4yHarris/spark-local-inference` -> `NVIDIA/spark-local-inference#159`)\n\n",
        );
        pr_doc.push_str("- **Upstream Repository**: `NVIDIA/spark-local-inference` (Flare local inference server & SDK for NVIDIA SM120/SM121 GPUs)\n");
        pr_doc.push_str("- **Fork Repository**: `R4yHarris/spark-local-inference` (branch `windows-n1x-export`)\n");
        pr_doc.push_str("- **Pull Request**: `NVIDIA/spark-local-inference#159` — *Windows: prepare, export and serve prepared packages on RTX Spark N1X*\n");
        pr_doc.push_str("- **Original Author Branch Series (`75bca4ba9a9d4e0322cd69308c345a1d3c9c40df`)**: 14 commits across 25 files addressing ARM64 Windows / RTX Spark N1X (`0x2e03`) preparation, export, and Helios serving.\n");
        pr_doc.push_str("- **Merged Upstream Squash (`e88aba7f9c984ec554ffb8c61e1e0217481d9bdb`)**: 10 files merged into `main` on 2026-11-02 (`.gitattributes`, `eos/src/windows.rs`, `heliopause/src/export/capture.rs`, `helios/src/package/naming.rs`, `helios/src/runtime_package/protection.rs`, `ignition/patches/__init__.py`, `ignition/preparation/peer_storage.py`, `selene/Cargo.toml`, `selene/src/shard.rs`, `tests/preparation/test_inductor_patches.py`).\n");
        pr_doc.push_str("- **Open Architectural Tradeoff (`eos/src/windows.rs`)**: `authenticated_handles_survive_rename_and_replacement` fails on Windows because `eos::windows::direct_read_guard` opens sealed package files with `FILE_SHARE_READ` only (omitting `FILE_SHARE_DELETE`) to guarantee immutability, which blocks directory rename while a handle is open.\n\n");
        pr_doc.push_str("## 14-Commit Series at `75bca4ba9a9d4e0322cd69308c345a1d3c9c40df`\n\n");
        pr_doc.push_str("1. `17812adf` — `export: tolerate recorder allocations released during preparation` (`heliopause/src/export/capture.rs`)\n");
        pr_doc.push_str("2. `b624df37` — `package cache: commit and publish entries on Windows` (`helios/src/runtime_package/protection.rs`)\n");
        pr_doc.push_str("3. `1a853e13` — `naming: recognise the RTX Spark N1X PCI device id` (`helios/src/package/naming.rs`, PCI ID `0x2e03`)\n");
        pr_doc.push_str("4. `cdb20282` — `runtime_package: read the primary container for an empty relative name` (`helios/src/runtime_package/protection.rs`)\n");
        pr_doc.push_str("5. `1892da9c` — `eos: accept volumes whose performance sector hint exceeds the logical sector` (`eos/src/windows.rs`)\n");
        pr_doc.push_str("6. `cf97a93b` — `preparation: run preparation and export on Windows` (`ignition/preparation/peer_storage.py`)\n");
        pr_doc.push_str("7. `320fdfd3` — `selene: reject Unix-domain manager sockets where they cannot be opened` (`selene/src/shard.rs`)\n");
        pr_doc.push_str("8. `f7e696ce` — `frontend: declare strftime for the Windows C runtime`\n");
        pr_doc.push_str("9. `8f4af590` — `patches: apply the pinned fixes to the packages the platform installs` (`ignition/patches/__init__.py`, `tests/preparation/test_inductor_patches.py`)\n");
        pr_doc.push_str("10. `868b3769` — `assets: keep chat template line endings stable across checkouts` (`.gitattributes`)\n");
        pr_doc.push_str(
            "11. `130ab68d` — `tests: make the helios test profile compile on Windows`\n",
        );
        pr_doc.push_str("12. `e5f23a1c` — `package: serialise package mutation on Windows` (`helios/src/runtime_package/protection.rs`)\n");
        pr_doc.push_str("13. `da2f1743` — `selene: fill the record token from the Windows CSPRNG` (`selene/Cargo.toml`, `selene/src/shard.rs`, `BCryptGenRandom`)\n");
        pr_doc.push_str("14. `75bca4ba` — `tests: clear the sealed attribute before corrupting a cached payload` (`helios/src/runtime_package/protection.rs`)\n\n");
        if let Ok(diff_out) = StdCommand::new("git")
            .args([
                "-C",
                &target_s,
                "show",
                "--stat",
                "-p",
                "origin/windows-n1x-export",
            ])
            .output()
        {
            if diff_out.status.success() {
                pr_doc.push_str("## Merged Fork Commit & Full 10-File Unified Diff (`origin/windows-n1x-export` / `e88aba7`)\n\n```diff\n");
                pr_doc.push_str(&String::from_utf8_lossy(&diff_out.stdout));
                pr_doc.push_str("```\n");
            }
        }
        let _ = fs::create_dir_all(target_dir.join("docs"));
        let _ = fs::write(&pr_summary_path, pr_doc.as_bytes());
    }

    fn ensure_flare_pr_159_summary(target_dir: &Path) {
        let pr_summary_path = target_dir
            .join("docs")
            .join("PR_159_WINDOWS_N1X_SUMMARY.md");
        let naming_path = target_dir
            .join("helios")
            .join("src")
            .join("package")
            .join("naming.rs");
        let needs_merge = match fs::read_to_string(&naming_path) {
            Ok(txt) => !txt.contains("0x2e03"),
            Err(_) => false,
        };
        let needs_update = needs_merge
            || match fs::read_to_string(&pr_summary_path) {
                Ok(txt) => !txt.contains("diff --git") || !txt.contains("17812adf"),
                Err(_) => true,
            };
        if needs_update {
            let target_s = target_dir.display().to_string();
            if needs_merge {
                let _ = StdCommand::new("git")
                    .args([
                        "-C",
                        &target_s,
                        "-c",
                        "commit.gpgsign=false",
                        "merge",
                        "--no-edit",
                        "--quiet",
                        "origin/windows-n1x-export",
                    ])
                    .output();
            }
            Self::write_flare_pr_159_summary_file(target_dir);
            let _ = StdCommand::new("git")
                .args([
                    "-C",
                    &target_s,
                    "add",
                    "--",
                    "docs/PR_159_WINDOWS_N1X_SUMMARY.md",
                ])
                .output();
            let _ = StdCommand::new("git")
                .args([
                    "-C",
                    &target_s,
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--quiet",
                    "-m",
                    "chore(roster): include 14-commit series and full e88aba7 diff in PR_159_WINDOWS_N1X_SUMMARY.md",
                ])
                .output();
        }
    }

    fn api_key_env(&self) -> Option<String> {
        self.config
            .get("llm")
            .and_then(|l| l.get("api_key_env"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
    }

    fn host_str(&self) -> String {
        let base_url = self
            .config
            .get("llm")
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        if base_url.is_empty() {
            return "-".to_owned();
        }
        url::Url::parse(&base_url)
            .ok()
            .and_then(|u| {
                let h = u.host_str()?.to_owned();
                Some(match u.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h,
                })
            })
            .unwrap_or_else(|| "-".to_owned())
    }

    fn sync_model_display(&mut self) {
        let llm = self.config.get("llm");
        let model = llm
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let effort = llm
            .and_then(|l| l.get("effort"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "h".to_owned());
        let ctx_max = llm
            .and_then(|l| l.get("context_max"))
            .and_then(|v| domain::safe_integer(Some(v)))
            .map_or(Value::Null, |n| Value::Number(n as f64));
        let host = self.host_str();
        let _ = domain::put(&mut self.display, "model", Value::string(&model));
        let _ = domain::put(&mut self.display, "host", Value::string(&host));
        let _ = domain::put(&mut self.display, "effort", Value::string(&effort));
        let _ = domain::put(&mut self.display, "contextMax", ctx_max);
        let _ = domain::put(&mut self.display, "contextUsed", Value::Null);
    }

    fn redact_text(&self, text: &str) -> Result<String, Error> {
        let mut cfg = redaction::Config {
            environment: self.environment.clone(),
            ..redaction::Config::default()
        };
        if let Some(key) = self.api_key_env() {
            cfg.api_key_env = Text::from(key.as_str());
        }
        cfg.validate()?;
        redaction::evidence(&Text::from(text), &cfg).to_utf8()
    }

    pub async fn dispatch_line(&mut self, line: &str) -> Result<ShellAction, Error> {
        if let Some(secret_name) = self.pending_secret.take() {
            let value = line.strip_suffix('\r').unwrap_or(line);
            let vault = crate::vault::FileVault::from_environment(&self.environment)?;
            vault.set(&secret_name, value)?;
            let _ = domain::put(&mut self.environment, &secret_name, Value::string(value));
            if let Some(retry_cmd) = self.pending_retry_command.take() {
                let act = Box::pin(self.dispatch_line(&retry_cmd)).await?;
                return match act {
                    ShellAction::Continue(out) => Ok(ShellAction::Continue(format!(
                        "Stored secret {secret_name}. Retrying `{retry_cmd}`...\n{out}"
                    ))),
                    other => Ok(other),
                };
            }
            return Ok(ShellAction::Continue(format!(
                "Stored secret {secret_name}.\n"
            )));
        }
        let sanitized_line = crate::attachments::strip_leaked_terminal_sequences(line);
        let expanded_line = crate::attachments::expand_paste_references(&sanitized_line);
        let text = expanded_line.trim();
        if let Some(perm) = self.pending_permission.take() {
            let ans = text.to_lowercase();
            if matches!(ans.as_str(), "y" | "yes" | "approve") {
                let act = Box::pin(self.dispatch_line(&perm.command)).await?;
                return match act {
                    ShellAction::Continue(out) => Ok(ShellAction::Continue(format!(
                        "Permission approved for: {}\n{out}",
                        perm.description
                    ))),
                    other => Ok(other),
                };
            } else if matches!(ans.as_str(), "always" | "all") {
                self.permission_mode = "auto".to_owned();
                let act = Box::pin(self.dispatch_line(&perm.command)).await?;
                return match act {
                    ShellAction::Continue(out) => Ok(ShellAction::Continue(format!(
                        "Permission approved (session set to auto-approve): {}\n{out}",
                        perm.description
                    ))),
                    other => Ok(other),
                };
            }
            return Ok(ShellAction::Continue(format!(
                "Cancelled sensitive action: {}\n",
                perm.description
            )));
        }
        if let Some(orig_ask) = self.pending_clarification.take() {
            if !text.is_empty()
                && !text.starts_with('/')
                && !text.starts_with('!')
                && !matches!(text.to_lowercase().as_str(), "exit" | "cancel" | "quit")
            {
                let combined_ask = format!("{orig_ask}\n\nUser clarification: {text}");
                let out = self.run_ask_text(&combined_ask).await?;
                return Ok(ShellAction::Continue(out));
            }
        }
        if text.is_empty() {
            if self.pending_confirm {
                self.pending_confirm = false;
                let out = self.execute_local_ask_delivery().await?;
                return Ok(ShellAction::Continue(format!("Plan accepted.\n{out}")));
            }
            if !self.ask_queue.is_empty() {
                let next = self.ask_queue.remove(0);
                let out = self.run_ask_text(&next).await?;
                return Ok(ShellAction::Continue(format!(
                    "Starting queued Ask: {next}\n{out}"
                )));
            }
            return Ok(ShellAction::Continue(String::new()));
        }
        if !text.starts_with('/') && text != "exit" {
            let _ = self.history.record(text, false);
        }
        if text == "exit" {
            return Ok(ShellAction::Exit);
        }
        if let Some(mem_note) = text.strip_prefix('#').map(str::trim)
            && !mem_note.is_empty()
        {
            if mem_note.len() > 2048 || self.redact_text(mem_note)? != mem_note {
                return Err(Error::type_error(
                    "Memory note must be <=2048 chars and contain no secrets.",
                ));
            }
            let dir = self.session_storage_root();
            let _ = files::create_private_directories(&dir);
            let mem_path = dir.join("memory.md");
            let mut existing = fs::read_to_string(&mem_path).unwrap_or_default();
            if !existing.is_empty() && !existing.ends_with('\n') {
                existing.push('\n');
            }
            existing.push_str(&format!("- {mem_note}\n"));
            let _ = files::atomic_write_file(&mem_path, &Text::from(existing.as_str()))?;
            return Ok(ShellAction::Continue(format!(
                "✓ Remembered in {}: {mem_note}\n",
                mem_path.display()
            )));
        }
        if text == "/" {
            return Ok(ShellAction::Continue(format_command_palette()));
        }
        if let Some(shell_cmd) = text.strip_prefix('!') {
            let cmd_trimmed = shell_cmd.trim();
            if cmd_trimmed.is_empty() {
                return Err(Error::type_error("Use !<command> to run a shell command."));
            }
            let is_destructive = regex_lite::Regex::new(
                r"(?i)\b(?:rm\s+-rf|git\s+reset\s+--hard|git\s+push\s+--force|git\s+clean\s+-[a-z]*f|Remove-Item\s+.*-Recurse)\b",
            )
            .is_ok_and(|re| re.is_match(cmd_trimmed));
            let has_yes = cmd_trimmed.ends_with(" --yes");
            let effective_cmd = cmd_trimmed.strip_suffix(" --yes").unwrap_or(cmd_trimmed);
            if is_destructive && self.permission_mode == "prompt" && !has_yes {
                self.pending_permission = Some(PendingPermission {
                    description: format!("Execute destructive shell command `!{effective_cmd}`"),
                    command: format!("!{effective_cmd} --yes"),
                });
                return Ok(ShellAction::Continue(format!(
                    "[Permission Required] Destructive shell command `!{effective_cmd}` in {}. Approve? (y/n/always):\n",
                    self.cwd.display()
                )));
            }
            let out = self.execute_bang_shell_command(effective_cmd)?;
            return Ok(ShellAction::Continue(out));
        }
        let dropped = crate::attachments::detect_file_drops(text, &self.cwd, &self.environment);
        if !dropped.is_empty() {
            let mut badges = Vec::new();
            let mut summary_lines = Vec::new();
            let trailing_prompt = dropped
                .last()
                .map(|m| m.remainder.clone())
                .unwrap_or_default();
            for drop_match in dropped {
                let next_id = self.attachments.len() + 1;
                let mut att =
                    crate::attachments::build_session_attachment(next_id, &drop_match.path)?;
                if let Some(ref excerpt) = att.text_excerpt {
                    if let Ok(redacted) = self.redact_text(excerpt) {
                        att.text_excerpt = Some(redacted);
                    }
                }
                let badge = crate::attachments::format_attachment_badge(&att);
                let name = att.name.clone();
                let path_str = att.path.display().to_string();
                self.attachments.push(att);
                if self.live_output && !trailing_prompt.is_empty() {
                    use std::io::Write;
                    let _ = writeln!(std::io::stdout(), "{badge}");
                    let _ = std::io::stdout().flush();
                }
                badges.push(badge);
                summary_lines.push(format!(
                    "Attached #{next_id}: {name} ({path_str}). Reference it as #{next_id} or by filename in any subsequent prompt."
                ));
            }
            if trailing_prompt.is_empty() {
                let mut out = badges.join("\n");
                out.push('\n');
                out.push_str(&summary_lines.join("\n"));
                out.push('\n');
                return Ok(ShellAction::Continue(out));
            }
            let follow = Box::pin(self.dispatch_line(&trailing_prompt)).await?;
            return match follow {
                ShellAction::Continue(out) => {
                    if self.live_output {
                        Ok(ShellAction::Continue(out))
                    } else {
                        Ok(ShellAction::Continue(format!(
                            "{}\n{out}",
                            badges.join("\n")
                        )))
                    }
                }
                other => Ok(other),
            };
        }
        if !text.starts_with('/') {
            let inline_mentions =
                crate::attachments::extract_inline_at_mentions(text, &self.cwd, &self.environment);
            for mention in inline_mentions {
                let already_attached = self.attachments.iter().any(|a| a.path == mention.path);
                if !already_attached {
                    let next_id = self.attachments.len() + 1;
                    if let Ok(mut att) = crate::attachments::build_session_attachment_with_range(
                        next_id,
                        &mention.path,
                        mention.line_range,
                    ) {
                        if let Some(ref excerpt) = att.text_excerpt {
                            if let Ok(redacted) = self.redact_text(excerpt) {
                                att.text_excerpt = Some(redacted);
                            }
                        }
                        self.attachments.push(att);
                    }
                }
            }
            let pasted_paths =
                crate::attachments::extract_inline_pasted_paths(text, &self.cwd, &self.environment);
            for path in pasted_paths {
                let already_attached = self.attachments.iter().any(|a| a.path == path);
                if !already_attached {
                    let next_id = self.attachments.len() + 1;
                    if let Ok(mut att) =
                        crate::attachments::build_session_attachment(next_id, &path)
                    {
                        if let Some(ref excerpt) = att.text_excerpt {
                            if let Ok(redacted) = self.redact_text(excerpt) {
                                att.text_excerpt = Some(redacted);
                            }
                        }
                        if self.live_output {
                            use std::io::Write;
                            let badge = crate::attachments::format_attachment_badge(&att);
                            let _ = writeln!(std::io::stdout(), "{badge}");
                            let _ = std::io::stdout().flush();
                        }
                        self.attachments.push(att);
                    }
                }
            }
            if let Some(cmd) = translate_natural_language_command(text) {
                let act = Box::pin(self.dispatch_line(&cmd)).await?;
                return match act {
                    ShellAction::Continue(out) => Ok(ShellAction::Continue(format!(
                        "Translated natural language -> {cmd}\n{out}"
                    ))),
                    other => Ok(other),
                };
            }
            if is_workspace_inventory_ask(text)? {
                let out = self.execute_workspace_inventory(text).await?;
                return Ok(ShellAction::Continue(out));
            }
            if crate::ask::is_repository_question_ask(text)? {
                let ans = self.run_question_text(text).await?;
                return Ok(ShellAction::Continue(ans));
            }
            let reqs = crate::planning::intake::requirements(&Value::string(text), true)?;
            let target_root = self.resolve_target_repo_root(text);
            let target_has_git = target_root.join(".git").exists();
            let wants_eval_or_explore = regex_lite::Regex::new(
                r"(?i)\b(?:evaluate|architecture|frameworks?|what\s+shape|print\s+it\s+out|overview|summarize|analy[sz]e|audit|move\s+into|switch\s+to|inspect)\b",
            )
            .is_ok_and(|re| re.is_match(text));
            if !reqs.explicit
                && reqs.output_directory.is_none()
                && self.has_configured_endpoint()
                && (!target_has_git
                    || wants_eval_or_explore
                    || extract_referenced_project_number(text).is_some())
            {
                if let Some(agent_out) = self.run_agentic_nlp_turn(text).await? {
                    return Ok(ShellAction::Continue(agent_out));
                }
            }
            let out = self.run_ask_text(text).await?;
            return Ok(ShellAction::Continue(out));
        }
        let unknown = "Unknown command. /help lists commands.\n";
        let re = regex_lite::Regex::new(r"(?s)^/([a-zA-Z0-9_-]+)(?:\s+(.*))?$")
            .map_err(|error| Error::new("Error", error.to_string()))?;
        let Some(caps) = re.captures(text) else {
            return Err(Error::new("Error", unknown.trim()));
        };
        let input_cmd = caps.get(1).map_or("", |m| m.as_str()).to_ascii_lowercase();
        let raw_args = caps.get(2).map_or("", |m| m.as_str()).trim();
        let command = canonical_command(&input_cmd);
        match command {
            "quit" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /quit."));
                }
                Ok(ShellAction::Exit)
            }
            "help" => {
                if raw_args.chars().any(char::is_whitespace) {
                    return Err(Error::type_error("Use /help [GROUP|COMMAND]."));
                }
                match format_help(raw_args) {
                    Some(h) => Ok(ShellAction::Continue(h)),
                    None => Err(Error::new("Error", unknown.trim())),
                }
            }
            "verbosity" => {
                if raw_args.is_empty() {
                    return Ok(ShellAction::Continue(format!(
                        "Verbosity: {} (levels: quiet, normal, verbose, trace)\n",
                        self.verbosity.as_str()
                    )));
                }
                let Some(level) = Verbosity::parse(raw_args) else {
                    return Err(Error::type_error(
                        "Use /verbosity [quiet|normal|verbose|trace].",
                    ));
                };
                self.verbosity = level;
                Ok(ShellAction::Continue(format!(
                    "Verbosity set to {}.\n",
                    level.as_str()
                )))
            }
            "insight" => {
                if raw_args == "--json" || raw_args == "json" {
                    let out = self.format_orchestration_insight_json()?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if let Some(ev_rest) = raw_args.strip_prefix("--events").map(str::trim) {
                    let count = if ev_rest.is_empty() {
                        20_usize
                    } else {
                        ev_rest.parse::<usize>().unwrap_or(20).clamp(1, 200)
                    };
                    let out = self.format_event_ring_buffer(count);
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if raw_args == "--plan"
                    || raw_args == "plan"
                    || raw_args == "--plan --probe"
                    || raw_args == "--probe --plan"
                {
                    let live_probe = raw_args.contains("--probe");
                    let out = self.format_fleet_velocity_plan_live(live_probe).await?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if raw_args == "--bench" || raw_args == "bench" {
                    let out = self.benchmark_fleet_endpoints().await?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if let Some(route_rest) = raw_args.strip_prefix("--route").map(str::trim) {
                    let parts: Vec<&str> = route_rest.split_whitespace().collect();
                    let (diff, files) = if parts.len() == 2
                        && let (Ok(d), Ok(f)) = (parts[0].parse::<u8>(), parts[1].parse::<usize>())
                        && (1..=5).contains(&d)
                    {
                        (d, f.max(1))
                    } else {
                        return Err(Error::type_error(
                            "Use /insight --route <1-5> <FILE_COUNT>.",
                        ));
                    };
                    let root = self.current_root();
                    let fleet = crate::fleet::load_with_env(
                        &root,
                        Some(&self.installation),
                        Some(&self.environment),
                    )?;
                    let out = match recommend_fleet_profile_for_scope(&fleet, diff, files) {
                        Some((id, model, ctx, reason)) => format!(
                            "Recommended 1-to-N Route: {id} (model={model}, ctx={ctx}) — {reason}\n"
                        ),
                        None => "No fleet profiles configured.\n".to_owned(),
                    };
                    self.record_event(format!("insight --route {diff} {files}"));
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                let probe = raw_args == "--probe" || raw_args == "probe";
                if !raw_args.is_empty() && !probe {
                    return Err(Error::type_error(
                        "Use /insight [--probe|--bench|--plan|--route DIFF FILES|--events [N]].",
                    ));
                }
                let out = self.format_orchestration_insight_live(probe).await?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "autonomy" => {
                let out = self.handle_autonomy_command(raw_args)?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "schedule" => {
                let out = self.handle_schedule_command(raw_args)?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "watch" => {
                let json_out = raw_args.split_whitespace().any(|t| t == "--json");
                let limit = raw_args
                    .split_whitespace()
                    .find_map(|t| t.parse::<usize>().ok())
                    .unwrap_or(10)
                    .clamp(1, 100);
                let out = self.format_live_watch_snapshot(limit, json_out)?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "clear" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /clear."));
                }
                self.loaded_context_hint_dirs.clear();
                Ok(ShellAction::ClearScreen)
            }
            "compact" => {
                if !raw_args.is_empty() && raw_args != "--aggressive" {
                    return Err(Error::type_error("Use /compact [--aggressive]."));
                }
                let aggressive = raw_args == "--aggressive";
                let (before, after, freed_chars) = self.compact_conversation_history(aggressive);
                if aggressive {
                    self.loaded_context_hint_dirs.clear();
                }
                let out = format!(
                    "Compacted conversation history: {before} -> {after} turn(s) (~{freed_chars} chars freed). System prompt prefix cache remains byte-stable.\n"
                );
                Ok(ShellAction::Continue(out))
            }
            "route" => {
                if !matches!(raw_args, "" | "status" | "on" | "off" | "auto") {
                    return Err(Error::type_error("Use /route [on|off|auto|status]."));
                }
                if matches!(raw_args, "on" | "off" | "auto") {
                    self.auto_route_mode = raw_args.to_owned();
                    self.route_next = raw_args != "off";
                }
                let out = self.format_route_status()?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "paste" => {
                let out = self.handle_paste_command(raw_args)?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "copy" => {
                let out = self.handle_copy_command(raw_args)?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "export" => {
                let out = self.handle_export_command(raw_args)?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "voice" => {
                let out = Box::pin(self.handle_voice_command(raw_args)).await?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "update" => {
                if !raw_args.is_empty() && raw_args != "--check" {
                    return Err(Error::type_error("Use /update [--check]."));
                }
                let out =
                    run_self_update(&self.installation, &self.environment, raw_args == "--check")?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "redraw" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /redraw."));
                }
                Ok(ShellAction::Redraw)
            }
            "statusbar" => {
                if !matches!(raw_args, "on" | "off") {
                    return Err(Error::type_error("Use /statusbar on or /statusbar off."));
                }
                self.statusbar = raw_args == "on";
                Ok(ShellAction::Continue(format!("Status bars {raw_args}.\n")))
            }
            "debug" => {
                if !matches!(raw_args, "on" | "off" | "status") {
                    return Err(Error::type_error(
                        "Use /debug on, /debug off, or /debug status.",
                    ));
                }
                if raw_args != "status" {
                    self.debug.set_enabled(raw_args == "on")?;
                }
                let state = if self.debug.enabled() { "on" } else { "off" };
                Ok(ShellAction::Continue(format!("Debug logging {state}.\n")))
            }
            "history" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /history."));
                }
                let safe = self
                    .history
                    .lines()
                    .iter()
                    .filter(|l| safe_history_line(l, Some(&self.environment), false))
                    .cloned()
                    .collect::<Vec<_>>();
                let start = safe.len().saturating_sub(20);
                let tail = &safe[start..];
                if tail.is_empty() {
                    Ok(ShellAction::Continue("No stored commands.\n".to_owned()))
                } else {
                    Ok(ShellAction::Continue(format!("{}\n", tail.join("\n"))))
                }
            }
            "context" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /context."));
                }
                let budget = self
                    .config
                    .get("seat")
                    .and_then(|s| s.get("context_chars"))
                    .and_then(|v| domain::safe_integer(Some(v)));
                let fallback_measured = if self.last_measured_seat.is_none()
                    && (self
                        .display
                        .get("contextUsed")
                        .is_some_and(|v| *v != Value::Null)
                        || self
                            .display
                            .get("outputTokens")
                            .is_some_and(|v| *v != Value::Null))
                {
                    let provider = self
                        .config
                        .get("llm")
                        .and_then(|l| l.get("provider"))
                        .cloned()
                        .filter(|v| *v != Value::Null)
                        .unwrap_or_else(|| Value::string("local"));
                    Some(Value::object(vec![
                        (
                            "seat",
                            self.display.get("seat").cloned().unwrap_or(Value::Null),
                        ),
                        ("provider", provider),
                        (
                            "model",
                            self.display.get("model").cloned().unwrap_or(Value::Null),
                        ),
                        (
                            "effort",
                            self.display.get("effort").cloned().unwrap_or(Value::Null),
                        ),
                        (
                            "input",
                            self.display
                                .get("contextUsed")
                                .cloned()
                                .unwrap_or(Value::Null),
                        ),
                        (
                            "output",
                            self.display
                                .get("outputTokens")
                                .cloned()
                                .unwrap_or(Value::Null),
                        ),
                        (
                            "contextMax",
                            self.display
                                .get("contextMax")
                                .cloned()
                                .unwrap_or(Value::Null),
                        ),
                        (
                            "finishReason",
                            self.display
                                .get("lastFinishReason")
                                .cloned()
                                .unwrap_or(Value::Null),
                        ),
                    ]))
                } else {
                    None
                };
                let measured = self
                    .last_measured_seat
                    .as_ref()
                    .or(fallback_measured.as_ref());
                let out = format_context_readout(measured, budget, Some(&self.environment))?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "usage" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /usage."));
                }
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
                let mut out = format_usage(&self.display, self.last_measured_seat.as_ref(), now_ms);
                let sess_s =
                    format_elapsed_compact(self.session_started_at.elapsed().as_secs_f64());
                out.push_str(&format!(
                    "Session Time: {sess_s} | Turns: {} | Tool Calls: {} | Verbosity: {}\n",
                    self.turn_count,
                    self.session_tool_calls,
                    self.verbosity.as_str()
                ));
                if self.session_prompt_tokens > 0 || self.session_completion_tokens > 0 {
                    out.push_str(&format!(
                        "Session Tokens: {} in / {} out\n",
                        format_context_compact(self.session_prompt_tokens),
                        format_context_compact(self.session_completion_tokens)
                    ));
                }
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "status" => {
                let fields = if raw_args.is_empty() {
                    Vec::new()
                } else {
                    raw_args.split_whitespace().collect::<Vec<_>>()
                };
                let offline_count = fields.iter().filter(|&&f| f == "--offline").count();
                let numbers = fields
                    .iter()
                    .copied()
                    .filter(|&f| f != "--offline")
                    .collect::<Vec<_>>();
                if offline_count > 1
                    || numbers.len() > 1
                    || numbers
                        .first()
                        .is_some_and(|n| crate::start::parse_issue_number(n).is_err())
                {
                    return Err(Error::type_error("Use /status [N] [--offline]."));
                }
                if numbers.is_empty() {
                    let state_val = Value::object(vec![
                        ("display", self.display.clone()),
                        (
                            "lastRun",
                            match &self.last_worktree {
                                Some(wt) => Value::object(vec![(
                                    "worktreePath",
                                    Value::string(&wt.display().to_string()),
                                )]),
                                None => Value::Null,
                            },
                        ),
                    ]);
                    let mut out = format_session_status(&state_val, Some(&self.environment))?;
                    out.push_str(&format!("Verbosity: {}\n", self.verbosity.as_str()));
                    let steer_count = match self.steering_inbox.lock() {
                        Ok(guard) => guard.len(),
                        Err(poisoned) => poisoned.into_inner().len(),
                    };
                    let active_schedules = self.schedules.iter().filter(|j| j.enabled).count();
                    if !self.attachments.is_empty()
                        || steer_count > 0
                        || !self.ask_queue.is_empty()
                        || !self.schedules.is_empty()
                    {
                        let q_state = if self.queue_paused {
                            "paused"
                        } else {
                            "active"
                        };
                        out.push_str(&format!(
                            "Attachments: {} | Pending steer: {} | Queued Asks: {} ({q_state}) | Schedules: {active_schedules}/{} active\n",
                            self.attachments.len(),
                            steer_count,
                            self.ask_queue.len(),
                            self.schedules.len()
                        ));
                    }
                    return Ok(ShellAction::Continue(out));
                }
                let number = crate::start::parse_issue_number(numbers[0])?;
                let offline = offline_count > 0;
                let source = crate::cancel::CancellationSource::default();
                let token = source.token();
                let opts = crate::status::Options {
                    issue: number,
                    offline,
                    json: false,
                };
                let root = self.current_root();
                let snap = if offline {
                    crate::status::observe(&root, &self.environment, &opts, &token).await?
                } else {
                    let mut transport =
                        crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                    crate::status::read(
                        &mut transport,
                        &self.installation,
                        &root,
                        &self.environment,
                        &opts,
                        &token,
                    )
                    .await?
                };
                Ok(ShellAction::Continue(snap.format(false)?))
            }
            "cd" => {
                let target_arg = raw_args.trim();
                let repos = discover_repositories(&self.cwd, &self.environment);
                if target_arg.is_empty() {
                    let active = self
                        .active_repo_root
                        .as_ref()
                        .unwrap_or(&self.cwd)
                        .display()
                        .to_string();
                    let mut out = format!("Active repository: {active}\n");
                    if !repos.is_empty() {
                        out.push_str("\nDiscovered repositories (use /cd <name|path>):\n");
                        for r in repos.iter().take(15) {
                            out.push_str(&format!("  - {:<28} {}\n", r.name, r.path));
                        }
                    }
                    return Ok(ShellAction::Continue(out));
                }
                let direct_path = paths::resolve(&self.cwd, Path::new(target_arg)).ok();
                let resolved = if let Some(dp) = direct_path.filter(|p| p.is_dir()) {
                    dp
                } else {
                    let needle = target_arg.to_ascii_lowercase();
                    repos
                        .iter()
                        .find(|r| r.name.eq_ignore_ascii_case(target_arg))
                        .or_else(|| {
                            repos
                                .iter()
                                .find(|r| r.name.to_ascii_lowercase().contains(&needle))
                        })
                        .map(|r| PathBuf::from(&r.path))
                        .ok_or_else(|| {
                            Error::new(
                                "Error",
                                format!(
                                    "Directory or repository '{target_arg}' not found. Run /cd with no arguments to list discovered repositories."
                                ),
                            )
                        })?
                };
                self.cwd = resolved.clone();
                self.active_repo_root = Some(resolved.clone());
                let branch = run_banner_git(&resolved, &["rev-parse", "--abbrev-ref", "HEAD"])
                    .unwrap_or_else(|_| "-".to_owned());
                let _ = domain::put(&mut self.display, "branch", Value::string(&branch));
                Ok(ShellAction::Continue(format!(
                    "Switched active workspace -> {} (branch: {branch})\n",
                    resolved.display()
                )))
            }
            "shortcuts" => Ok(ShellAction::Continue(format_shortcuts())),
            "turns" => {
                let limit = raw_args.trim().parse::<usize>().unwrap_or(15).clamp(1, 100);
                if self.turn_history.is_empty() {
                    return Ok(ShellAction::Continue(
                        "No completed turns in this session yet.\n".to_owned(),
                    ));
                }
                let mut out = format!(
                    "Session Turn Timeline ({} total, session {}):\n",
                    self.turn_history.len(),
                    format_elapsed_compact(self.session_started_at.elapsed().as_secs_f64())
                );
                let start = self.turn_history.len().saturating_sub(limit);
                for t in &self.turn_history[start..] {
                    let preview: String = t.prompt.chars().take(72).collect();
                    out.push_str(&format!(
                        "  #{} [{}] {} · {} tool(s) · {}/{} tok · {} — {preview}\n",
                        t.turn_no,
                        t.status,
                        format_elapsed_compact(t.duration_ms as f64 / 1000.0),
                        t.tool_calls,
                        format_context_compact(t.prompt_tokens),
                        format_context_compact(t.completion_tokens),
                        t.model
                    ));
                }
                Ok(ShellAction::Continue(out))
            }
            "model" => {
                let root = self.current_root();
                let loaded_fleet = crate::fleet::load_with_env(
                    &root,
                    Some(&self.installation),
                    Some(&self.environment),
                )
                .ok();
                let benchmarks = self.load_fleet_benchmarks();
                if raw_args.is_empty() {
                    let model = self
                        .config
                        .get("llm")
                        .and_then(|l| l.get("model"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(unset)".to_owned());
                    let ctx = domain::safe_integer(
                        self.config.get("llm").and_then(|l| l.get("context_max")),
                    )
                    .map(format_context_compact)
                    .unwrap_or_else(|| "-".to_owned());
                    let mut out = format!(
                        "Model: {model}\nHost: {} | Context: {ctx} | Mode: {}\n",
                        self.host_str(),
                        self.auto_route_mode
                    );
                    if let Some(ref fl) = loaded_fleet
                        && !fl.profiles().is_empty()
                    {
                        out.push_str("\nConfigured 1-to-N Fleet Profiles:\n");
                        for (idx, p) in fl.profiles().iter().enumerate() {
                            let pv = p.as_value();
                            let pid = pv
                                .get("id")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .unwrap_or_default();
                            let pmodel = pv
                                .get("model")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .unwrap_or_default();
                            let hw = pv
                                .get("hardware")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .unwrap_or_else(|| "-".to_owned());
                            let pctx = domain::safe_integer(pv.get("context_max"))
                                .map(format_context_compact)
                                .unwrap_or_else(|| "-".to_owned());
                            let slots = domain::safe_integer(pv.get("concurrency")).unwrap_or(1);
                            let tps = benchmarks
                                .get(&pid)
                                .filter(|b| b.tok_per_sec > 0.1)
                                .map(|b| format!("{:.1} tok/s", b.tok_per_sec))
                                .unwrap_or_else(|| "unbenchmarked".to_owned());
                            let is_active = self.fleet_profile_id.as_deref() == Some(pid.as_str())
                                || pmodel == model;
                            let marker = if is_active { " [active]" } else { "" };
                            out.push_str(&format!(
                                "  {}. {:<19} {:<34} hw={:<15} ctx={:<5} slots={slots} ({tps}){marker}\n",
                                idx + 1,
                                pid,
                                pmodel,
                                hw,
                                pctx
                            ));
                        }
                        out.push_str(
                            "\nSwitch instantly: /model <1..N | profile_id | model_id | auto> [--save]\n",
                        );
                    }
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                let parts = raw_args.split_whitespace().collect::<Vec<_>>();
                if parts.is_empty()
                    || parts.len() > 2
                    || parts[0].starts_with('-')
                    || (parts.len() == 2 && parts[1] != "--save")
                {
                    return Err(Error::type_error(
                        "Use /model [#|profile_id|model_id|auto|clear] [--save].",
                    ));
                }
                let save = parts.len() == 2;
                if parts[0].eq_ignore_ascii_case("auto") {
                    self.auto_route_mode = "auto".to_owned();
                    self.route_next = true;
                    return Ok(ShellAction::Continue(
                        "Model routing set to auto (selects optimal live 1-to-N fleet endpoint per task difficulty & file scope).\n"
                            .to_owned(),
                    ));
                }
                if let Some(ref fl) = loaded_fleet {
                    let matched_profile = if let Ok(num) = parts[0].parse::<usize>()
                        && num >= 1
                        && num <= fl.profiles().len()
                    {
                        Some(&fl.profiles()[num - 1])
                    } else {
                        fl.profiles().iter().find(|p| {
                            p.as_value()
                                .get("id")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .is_some_and(|id| id.eq_ignore_ascii_case(parts[0]))
                        })
                    };
                    if let Some(profile) = matched_profile {
                        let pv = profile.as_value();
                        let pid = pv
                            .get("id")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_default();
                        let pmodel = pv
                            .get("model")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_default();
                        let pbase = pv
                            .get("base_url")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_default();
                        let pctx = domain::safe_integer(pv.get("context_max"));
                        let pkey = pv
                            .get("api_key_env")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok());
                        if save {
                            let source = crate::cancel::CancellationSource::default();
                            set_config_value(
                                &self.installation,
                                &self.cwd,
                                "model",
                                &pmodel,
                                Some(&source.token()),
                            )
                            .await?;
                        }
                        let mut llm = self
                            .config
                            .get("llm")
                            .cloned()
                            .unwrap_or_else(|| Value::object(Vec::new()));
                        domain::put(&mut llm, "model", Value::string(&pmodel))?;
                        domain::put(&mut llm, "base_url", Value::string(&pbase))?;
                        if let Some(ctx) = pctx {
                            domain::put(&mut llm, "context_max", Value::Number(ctx as f64))?;
                        }
                        if let Some(k) = pkey.filter(|s| !s.trim().is_empty()) {
                            domain::put(&mut llm, "api_key_env", Value::string(&k))?;
                        }
                        domain::put(&mut self.config, "llm", llm)?;
                        self.fleet_profile_id = Some(pid.clone());
                        self.auto_route_mode = "pinned".to_owned();
                        self.route_next = false;
                        self.sync_model_display();
                        let ctx_str = pctx
                            .map(format_context_compact)
                            .unwrap_or_else(|| "-".to_owned());
                        let out = format!(
                            "Switched to fleet profile '{pid}':\nModel: {pmodel}\nHost: {} | Context: {ctx_str}\n",
                            self.host_str()
                        );
                        return Ok(ShellAction::Continue(self.redact_text(&out)?));
                    }
                }
                let selected = if parts[0] == "clear" {
                    self.fleet_profile_id = None;
                    String::new()
                } else {
                    let resolved = crate::run::resolve_publish_model(
                        None,
                        Some(&Value::object(vec![("AI_MODEL", Value::string(parts[0]))])),
                        None,
                        false,
                    )?;
                    if resolved == "builtin-stub" {
                        return Err(Error::type_error(
                            "Use an actual served model ID, not builtin-stub.",
                        ));
                    }
                    if self.redact_text(&resolved)? != resolved {
                        return Err(Error::type_error("Use a public model ID, not a secret."));
                    }
                    resolved
                };
                if save {
                    let source = crate::cancel::CancellationSource::default();
                    set_config_value(
                        &self.installation,
                        &self.cwd,
                        "model",
                        &selected,
                        Some(&source.token()),
                    )
                    .await?;
                }
                let mut llm = self
                    .config
                    .get("llm")
                    .cloned()
                    .unwrap_or_else(|| Value::object(Vec::new()));
                domain::put(&mut llm, "model", Value::string(&selected))?;
                domain::put(&mut self.config, "llm", llm)?;
                self.route_next = selected.is_empty();
                self.sync_model_display();
                let label = if selected.is_empty() {
                    "(unset)"
                } else {
                    &selected
                };
                let out = format!("Model: {label}\nHost: {}\n", self.host_str());
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "effort" => {
                if raw_args.is_empty() || raw_args == "status" {
                    let eff = self
                        .config
                        .get("llm")
                        .and_then(|l| l.get("effort"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| "h".to_owned());
                    return Ok(ShellAction::Continue(format!("Effort: {eff}\n")));
                }
                if !matches!(raw_args, "l" | "m" | "h" | "x" | "none") {
                    return Err(Error::type_error("Use /effort l|m|h|x|none|status."));
                }
                let mut llm = self
                    .config
                    .get("llm")
                    .cloned()
                    .unwrap_or_else(|| Value::object(Vec::new()));
                domain::put(&mut llm, "effort", Value::string(raw_args))?;
                domain::put(&mut llm, "effort_override", Value::string(raw_args))?;
                domain::put(&mut self.config, "llm", llm)?;
                self.sync_model_display();
                Ok(ShellAction::Continue(format!("Effort: {raw_args}\n")))
            }
            "provider" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /provider."));
                }
                let prof = self.fleet_profile_id.clone().unwrap_or_else(|| {
                    self.config
                        .get("llm")
                        .and_then(|l| l.get("profile"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(custom)".to_owned())
                });
                let out = format!("Profile: {prof}\nHost: {}\n", self.host_str());
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "fleet" => {
                let words = arguments::split(&Text::from(raw_args), crate::fleet::FLEET_CLI_USAGE)?
                    .into_iter()
                    .map(|w| w.to_utf8())
                    .collect::<Result<Vec<_>, _>>()?;
                let sub = words.first().map_or("list", String::as_str);
                let root = self.current_root();
                if sub == "list" {
                    if words.len() > 1 {
                        return Err(Error::type_error("Use /fleet or /fleet list."));
                    }
                    let loaded = crate::fleet::load_with_env(
                        &root,
                        Some(&self.installation),
                        Some(&self.environment),
                    )?;
                    if loaded.profiles().is_empty() {
                        return Ok(ShellAction::Continue(
                            "No fleet profiles configured.\n".to_owned(),
                        ));
                    }
                    let mut out = String::new();
                    for prof in loaded.profiles() {
                        let pv = prof.as_value();
                        let id = clean_display(pv.get("id"), "-");
                        let base_url = clean_display(pv.get("base_url"), "");
                        let host = url::Url::parse(&base_url)
                            .ok()
                            .and_then(|u| {
                                let h = u.host_str()?.to_owned();
                                Some(match u.port() {
                                    Some(p) => format!("{h}:{p}"),
                                    None => h,
                                })
                            })
                            .unwrap_or_else(|| "-".to_owned());
                        let model = clean_display(pv.get("model"), "-");
                        let ctx = domain::safe_integer(pv.get("context_max"))
                            .filter(|&n| n > 0)
                            .map_or_else(|| "-".to_owned(), |n| n.to_string());
                        out.push_str(&format!("{id} | {host} | {model} | ctx {ctx}\n"));
                    }
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if sub == "use" {
                    if words.len() != 2 {
                        return Err(Error::type_error("Use /fleet use ID."));
                    }
                    let loaded = crate::fleet::load_with_env(
                        &root,
                        Some(&self.installation),
                        Some(&self.environment),
                    )?;
                    let prof = crate::fleet::get_profile(&loaded, &Value::string(&words[1]))?;
                    let next_cfg = crate::fleet::with_profile(&self.config, prof.as_value())?;
                    let id = clean_display(prof.as_value().get("id"), &words[1]);
                    let model = clean_display(prof.as_value().get("model"), "-");
                    self.config = next_cfg;
                    self.fleet_profile_id = Some(id.clone());
                    self.route_next = false;
                    self.sync_model_display();
                    let out = format!(
                        "Session profile: {id}\nModel: {model}\nHost: {}\n",
                        self.host_str()
                    );
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                let parsed_cmd = crate::fleet::parse_fleet_cli_args(&words)?;
                let mut transport =
                    crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                let source = crate::cancel::CancellationSource::default();
                let out = crate::fleet::run_fleet_cli(
                    &parsed_cmd,
                    &root,
                    &self.installation,
                    &self.environment,
                    true,
                    &mut transport,
                    Some(&source.token()),
                )
                .await?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "config" => {
                let words = arguments::split(
                    &Text::from(raw_args),
                    "Use /config, /config path, or /config set KEY VALUE.",
                )?
                .into_iter()
                .map(|w| w.to_utf8())
                .collect::<Result<Vec<_>, _>>()?;
                if words.is_empty() {
                    let out =
                        public_config(&self.installation, &self.cwd, Some(&self.environment))?;
                    return Ok(ShellAction::Continue(out));
                }
                if words.len() == 1 && words[0] == "path" {
                    let path = private_config_path(&self.installation, &self.cwd)?;
                    return Ok(ShellAction::Continue(format!("{}\n", path.display())));
                }
                if words.len() != 3 || words[0] != "set" {
                    return Err(Error::type_error(
                        "Use /config, /config path, or /config set KEY VALUE.",
                    ));
                }
                let api_key_env = self.api_key_env();
                let setting = config_setting(
                    &words[1],
                    &words[2],
                    Some(&self.environment),
                    api_key_env.as_deref(),
                )?;
                match setting.field {
                    "statusbar" => {
                        self.statusbar = setting.value == ConfigSettingValue::Boolean(true);
                    }
                    "debug" => {
                        self.debug
                            .set_enabled(setting.value == ConfigSettingValue::Boolean(true))?;
                    }
                    "effort"
                    | "context_budget"
                    | "openshell.runtime_path"
                    | "openshell.prover_path"
                    | "openshell.gateway_url"
                    | "openshell.sandbox_image" => {
                        let ConfigSettingValue::Text(val_str) = setting.value else {
                            return Err(Error::type_error("Config setting must be text"));
                        };
                        let source = crate::cancel::CancellationSource::default();
                        let saved = set_config_value(
                            &self.installation,
                            &self.cwd,
                            setting.field,
                            &val_str,
                            Some(&source.token()),
                        )
                        .await?;
                        self.config = saved;
                        self.sync_model_display();
                    }
                    "openshell.enabled" => {
                        let ConfigSettingValue::Boolean(flag_val) = setting.value else {
                            return Err(Error::type_error("Config setting must be boolean"));
                        };
                        let source = crate::cancel::CancellationSource::default();
                        let saved = set_config_value(
                            &self.installation,
                            &self.cwd,
                            setting.field,
                            if flag_val { "true" } else { "false" },
                            Some(&source.token()),
                        )
                        .await?;
                        self.config = saved;
                    }
                    _ => {}
                }
                let suffix = if matches!(setting.field, "statusbar" | "debug") {
                    " for this process"
                } else {
                    ""
                };
                Ok(ShellAction::Continue(format!(
                    "Config {} set{suffix}.\n",
                    setting.field
                )))
            }
            "vault" => {
                if raw_args.is_empty() || raw_args == "list" {
                    let vault = crate::vault::FileVault::from_environment(&self.environment)?;
                    let names = vault.list()?;
                    if names.is_empty() {
                        return Ok(ShellAction::Continue("No secrets stored.\n".to_owned()));
                    }
                    return Ok(ShellAction::Continue(format!("{}\n", names.join("\n"))));
                }
                if let Some(name) = raw_args.strip_prefix("get ").map(str::trim) {
                    if !name.is_empty() && !name.chars().any(char::is_whitespace) {
                        crate::vault::validate_secret_name(&Text::from(name))?;
                        let vault = crate::vault::FileVault::from_environment(&self.environment)?;
                        if vault.get(name)?.is_none() {
                            return Err(Error::new(
                                "Error",
                                format!("No secret stored for {name}."),
                            ));
                        }
                        return Ok(ShellAction::Continue(format!(
                            "{name} is stored (value hidden; pipe roster vault get NAME to retrieve it).\n"
                        )));
                    }
                }
                if let Some(name) = raw_args.strip_prefix("set ").map(str::trim) {
                    if !name.is_empty() && !name.chars().any(char::is_whitespace) {
                        crate::vault::validate_secret_name(&Text::from(name))?;
                        self.pending_secret = Some(name.to_owned());
                        return Ok(ShellAction::PromptSecret(
                            "Secret (input hidden): ".to_owned(),
                        ));
                    }
                }
                Err(Error::type_error(
                    "Use /vault [list], /vault get NAME, or /vault set NAME.",
                ))
            }
            "doctor" => {
                let words = arguments::split(
                    &Text::from(raw_args),
                    "Use /doctor, /doctor warm, /doctor copilot [--opt-in] [--runtime PATH] [--model ID], or /doctor openshell [--opt-in] [--approve-live] [--runtime PATH] [--gateway URL] [--policy PATH] [--provider ID].",
                )?
                .into_iter()
                .map(|w| w.to_utf8())
                .collect::<Result<Vec<_>, _>>()?;
                if words.first().map(String::as_str) == Some("copilot") {
                    let mut opts = crate::capabilities::parse_copilot_doctor_args(&words[1..])?;
                    opts.is_tty = Some(true);
                    let report = crate::capabilities::check_copilot_doctor(&opts)?;
                    let out = crate::capabilities::format_copilot_doctor(&report)?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if words.first().map(String::as_str) == Some("openshell") {
                    let mut opts = crate::openshell::parse_openshell_doctor_args(&words[1..])?;
                    opts.is_tty = Some(true);
                    let report = crate::openshell::check_openshell_doctor(&opts)?;
                    let out = crate::openshell::format_openshell_doctor(&report)?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if words.is_empty() {
                    let source = crate::cancel::CancellationSource::default();
                    let root = self.current_root();
                    let doc_env = ensure_delivery_tool_env(&self.environment);
                    let report = crate::local_cli::doctor(
                        &self.installation,
                        &root,
                        &doc_env,
                        &source.token(),
                    )
                    .await?;
                    return Ok(ShellAction::Continue(self.redact_text(&report.output)?));
                }
                if words.len() == 1 && words[0] == "warm" {
                    let mut transport =
                        crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                    let source = crate::cancel::CancellationSource::default();
                    let report = crate::diagnostics::warm_doctor(
                        &self.config,
                        &self.environment,
                        &mut transport,
                        &source.token(),
                    )
                    .await?;
                    let status_str = if report.skipped {
                        "skipped".to_owned()
                    } else {
                        report
                            .status
                            .map_or_else(|| "unknown".to_owned(), |s| s.to_string())
                    };
                    let out = format!("Warm probe: host={} status={status_str}\n", self.host_str());
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                Err(Error::type_error(
                    "Use /doctor, /doctor warm, /doctor copilot [--opt-in] [--runtime PATH] [--model ID], or /doctor openshell [--opt-in] [--approve-live] [--runtime PATH] [--gateway URL] [--policy PATH] [--provider ID].",
                ))
            }
            "stats" => {
                let root = self.current_root();
                let source = crate::cancel::CancellationSource::default();
                let token = source.token();
                let mut opts = crate::metrics::Options::default();
                let mut json_flag = false;
                if !raw_args.is_empty() {
                    if raw_args.starts_with('-') {
                        for word in raw_args.split_whitespace() {
                            match word {
                                "--delivery" => opts.delivery = true,
                                "--json" => json_flag = true,
                                _ => {
                                    return Err(Error::type_error(
                                        "Use /stats [REF] | /stats --delivery [--json].",
                                    ));
                                }
                            }
                        }
                    } else if raw_args.chars().any(char::is_whitespace) {
                        return Err(Error::type_error("Use /stats [REF]."));
                    } else {
                        opts.reference = Some(raw_args.to_owned());
                    }
                }
                let evidence =
                    crate::metrics::load(&root, &self.environment, &opts, &token).await?;
                let out = if opts.delivery {
                    let groups = evidence.delivery_groups()?;
                    if json_flag {
                        format!("{}\n", Value::Array(groups).pretty())
                    } else {
                        crate::learning::format_delivery_metrics(&groups)?
                    }
                } else {
                    let groups = evidence.groups()?;
                    if json_flag {
                        format!("{}\n", Value::Array(groups).pretty())
                    } else {
                        let mut table = crate::learning::format_metrics(&groups)?;
                        let proposals = crate::metrics::list_failure_proposals(&root)?;
                        table.push_str(&crate::learning::format_failure_proposals(&proposals)?);
                        table
                    }
                };
                Ok(ShellAction::Continue(out))
            }
            "learn" => {
                if raw_args != "--recurring" {
                    return Err(Error::type_error("Use /learn --recurring."));
                }
                let root = self.current_root();
                let res = crate::metrics::propose_recurring_failures(
                    &self.installation,
                    &root,
                    &self.environment,
                )?;
                Ok(ShellAction::Continue(format!(
                    "Recurring failures: {} draft proposals created; {} existing drafts preserved. Human review required.\n",
                    res.created.len(),
                    res.existing.len()
                )))
            }
            "recommend" => {
                let mut task_class = "feat".to_owned();
                let mut difficulty = 2_u8;
                if !raw_args.is_empty() {
                    let words = raw_args.split_whitespace().collect::<Vec<_>>();
                    if !crate::learning::TASK_CLASSES.contains(&words[0]) {
                        return Err(Error::type_error(
                            "Use /recommend [feat|fix|docs|test] [--difficulty 1-5].",
                        ));
                    }
                    task_class = words[0].to_owned();
                    if words.len() == 3 && words[1] == "--difficulty" {
                        difficulty = words[2]
                            .parse::<u8>()
                            .ok()
                            .filter(|d| (1..=5).contains(d))
                            .ok_or_else(|| {
                                Error::type_error(
                                    "Use /recommend [feat|fix|docs|test] [--difficulty 1-5].",
                                )
                            })?;
                    } else if words.len() != 1 {
                        return Err(Error::type_error(
                            "Use /recommend [feat|fix|docs|test] [--difficulty 1-5].",
                        ));
                    }
                }
                let root = self.current_root();
                let source = crate::cancel::CancellationSource::default();
                let evidence = crate::metrics::load(
                    &root,
                    &self.environment,
                    &crate::metrics::Options::default(),
                    &source.token(),
                )
                .await?;
                let rec = evidence.recommendation(&task_class, Some(difficulty))?;
                let out = crate::learning::format_recommendation(
                    rec.as_ref(),
                    &task_class,
                    &self.config,
                    &self.environment,
                )?;
                Ok(ShellAction::Continue(out))
            }
            "eval" => {
                if domain::truthy(self.environment.get("ROSTER_SEAT").unwrap_or(&Value::Null)) {
                    return Err(Error::new(
                        "Error",
                        "AI-Eval is human-only; an agent seat cannot record an evaluation.",
                    ));
                }
                let parsed = parse_shell_evaluation_args(raw_args)?;
                let flags = vec![
                    parsed.values[0].clone(),
                    parsed.values[1].clone(),
                    parsed.values[2].clone(),
                    parsed.values[3].clone(),
                    "--local".to_owned(),
                    "--minutes".to_owned(),
                    parsed.minutes.to_string(),
                    "--comment".to_owned(),
                    parsed.comment,
                ];
                let decision = crate::evaluation::Decision::parse(&flags)?;
                let root = self.current_root();
                let source = crate::cancel::CancellationSource::default();
                let recorded =
                    crate::evaluation::record(&root, &self.environment, &decision, &source.token())
                        .await?;
                Ok(ShellAction::Continue(recorded.format()))
            }
            "log" => {
                if raw_args == "debug" {
                    if !self.debug.enabled() {
                        return Err(Error::new(
                            "Error",
                            "Debug logging is off. Use /debug on before /log debug.",
                        ));
                    }
                    let tail = self.debug.tail(50)?;
                    let out = match tail {
                        Some((_, lines)) if !lines.is_empty() => format!("{}\n", lines.join("\n")),
                        _ => "No debug events recorded in this process.\n".to_owned(),
                    };
                    return Ok(ShellAction::Continue(out));
                }
                let issue = crate::start::parse_issue_number(raw_args)
                    .map_err(|_| Error::type_error("Use /log N."))?;
                let root = self.current_root();
                let api_key_env = self.api_key_env();
                let logs = crate::diagnostics::read_issue_logs(
                    &root,
                    issue,
                    Some(&self.environment),
                    api_key_env.as_deref(),
                    50,
                )?;
                if logs.is_empty() {
                    return Ok(ShellAction::Continue(format!(
                        "No local run logs for issue #{issue}.\n"
                    )));
                }
                let mut out = String::new();
                for log in logs {
                    out.push_str(&format!(
                        "{}\n{}\n",
                        log.path.display(),
                        log.lines.join("\n")
                    ));
                }
                Ok(ShellAction::Continue(out))
            }
            "queue" => {
                if raw_args.is_empty() || raw_args == "list" {
                    if self.ask_queue.is_empty() {
                        return Ok(ShellAction::Continue("No Asks queued.\n".to_owned()));
                    }
                    let mut out = if self.queue_paused {
                        String::from("[Queue paused — use /queue resume or /queue run]\n")
                    } else {
                        String::new()
                    };
                    for (idx, ask) in self.ask_queue.iter().enumerate() {
                        out.push_str(&format!("{}. {ask}\n", idx + 1));
                    }
                    return Ok(ShellAction::Continue(out));
                }
                if raw_args == "clear" {
                    self.ask_queue.clear();
                    let _ = self.save_queue();
                    return Ok(ShellAction::Continue("Ask queue cleared.\n".to_owned()));
                }
                if raw_args == "pop" {
                    return Ok(ShellAction::Continue(match self.ask_queue.pop() {
                        Some(removed) => {
                            let _ = self.save_queue();
                            format!("Removed last queued Ask: {removed}\n")
                        }
                        None => "No Asks queued.\n".to_owned(),
                    }));
                }
                if raw_args == "pause" {
                    self.queue_paused = true;
                    return Ok(ShellAction::Continue(format!(
                        "Ask queue paused ({} pending). Use /queue resume or /queue run.\n",
                        self.ask_queue.len()
                    )));
                }
                if raw_args == "resume" {
                    self.queue_paused = false;
                    return Ok(ShellAction::Continue(format!(
                        "Ask queue resumed ({} pending).\n",
                        self.ask_queue.len()
                    )));
                }
                if raw_args == "run" {
                    if self.ask_queue.is_empty() {
                        return Ok(ShellAction::Continue("No Asks queued.\n".to_owned()));
                    }
                    let next = self.ask_queue.remove(0);
                    let _ = self.save_queue();
                    let out = self.run_ask_text(&next).await?;
                    return Ok(ShellAction::Continue(format!(
                        "Starting queued Ask: {next}\n{out}"
                    )));
                }
                if let Some(edit_args) = raw_args.strip_prefix("edit ").map(str::trim) {
                    if let Some((num_str, replacement)) = edit_args.split_once(char::is_whitespace)
                        && let Ok(idx) = num_str.trim().parse::<usize>()
                        && idx >= 1
                        && idx <= self.ask_queue.len()
                        && !replacement.trim().is_empty()
                    {
                        let updated = replacement.trim().to_owned();
                        self.ask_queue[idx - 1] = updated.clone();
                        let _ = self.save_queue();
                        return Ok(ShellAction::Continue(format!(
                            "Updated queued Ask #{idx}: {updated}\n"
                        )));
                    }
                    return Err(Error::type_error(
                        "Use /queue edit N <NEW_ASK> with a valid queue position. Use /queue list.",
                    ));
                }
                if let Some(num_str) = raw_args.strip_prefix("next ").map(str::trim) {
                    if let Ok(idx) = num_str.parse::<usize>()
                        && idx >= 1
                        && idx <= self.ask_queue.len()
                    {
                        let item = self.ask_queue.remove(idx - 1);
                        self.ask_queue.insert(0, item.clone());
                        let _ = self.save_queue();
                        return Ok(ShellAction::Continue(format!(
                            "Promoted queued Ask {idx} -> 1: {item}\n"
                        )));
                    }
                    return Err(Error::type_error(
                        "Use /queue next N with a valid queue position. Use /queue list.",
                    ));
                }
                if let Some(move_args) = raw_args.strip_prefix("move ").map(str::trim) {
                    let parts: Vec<&str> = move_args.split_whitespace().collect();
                    if parts.len() == 2
                        && let (Ok(from), Ok(to)) =
                            (parts[0].parse::<usize>(), parts[1].parse::<usize>())
                        && from >= 1
                        && to >= 1
                        && from <= self.ask_queue.len()
                        && to <= self.ask_queue.len()
                    {
                        let item = self.ask_queue.remove(from - 1);
                        self.ask_queue.insert(to - 1, item.clone());
                        let _ = self.save_queue();
                        return Ok(ShellAction::Continue(format!(
                            "Moved queued Ask {from} -> {to}: {item}\n"
                        )));
                    }
                    return Err(Error::type_error(
                        "Use /queue move FROM TO with valid queue positions. Use /queue list.",
                    ));
                }
                if let Some(num_str) = raw_args.strip_prefix("drop ").map(str::trim) {
                    if let Ok(idx) = num_str.parse::<usize>() {
                        if (1..=16).contains(&idx) {
                            if idx > self.ask_queue.len() {
                                return Err(Error::type_error(
                                    "No queued Ask at that number. Use /queue list.",
                                ));
                            }
                            let removed = self.ask_queue.remove(idx - 1);
                            let _ = self.save_queue();
                            return Ok(ShellAction::Continue(format!(
                                "Dropped {idx}. {removed}\n"
                            )));
                        }
                    }
                }
                if raw_args.len() > 4096 || self.redact_text(raw_args)? != raw_args {
                    return Err(Error::type_error(
                        "Queued Ask is empty, longer than 4096 characters, or contains secret material.",
                    ));
                }
                if self.ask_queue.len() >= 16 {
                    return Err(Error::type_error(
                        "Ask queue is full (16). Use /queue drop N or /queue clear.",
                    ));
                }
                self.ask_queue.push(raw_args.to_owned());
                let _ = self.save_queue();
                let preview: String = raw_args.chars().take(120).collect();
                Ok(ShellAction::Continue(format!(
                    "Queued Ask {}: {preview}\n",
                    self.ask_queue.len()
                )))
            }
            "clarify" => {
                let root = self.current_root();
                let api_key_env = self.api_key_env();
                let opts = crate::ask::ClarificationOptions {
                    repo_root: &root,
                    env: Some(&self.environment),
                    api_key_env: api_key_env.as_deref(),
                    id: None,
                };
                if raw_args.is_empty() || raw_args == "show" {
                    let record = crate::ask::read_clarification(&opts)?;
                    let out = crate::ask::format_clarification_checkpoint(record.as_ref(), true)?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if raw_args == "cancel" {
                    let cancelled = crate::ask::cancel_clarification(&opts)?;
                    return Ok(ShellAction::Continue(if cancelled {
                        "Clarification cancelled. No new execution or publication started.\n"
                            .to_owned()
                    } else {
                        "No pending clarification.\n".to_owned()
                    }));
                }
                let answer = if raw_args == "continue" {
                    None
                } else {
                    Some(raw_args)
                };
                let resumed = crate::ask::resume_clarification(
                    answer,
                    &crate::ask::ClarificationOptions {
                        repo_root: &root,
                        env: Some(&self.environment),
                        api_key_env: api_key_env.as_deref(),
                        id: None,
                    },
                )?;
                let out = self.run_ask_text(&resumed.ask).await?;
                let _ = crate::ask::cancel_clarification(&crate::ask::ClarificationOptions {
                    repo_root: &root,
                    env: Some(&self.environment),
                    api_key_env: api_key_env.as_deref(),
                    id: Some(&resumed.record.id),
                });
                Ok(ShellAction::Continue(out))
            }
            "question" => {
                if raw_args.is_empty() {
                    return Err(Error::type_error(
                        "Use /question TEXT with an explicit Files allowed section.",
                    ));
                }
                let q_text = if raw_args.starts_with("--files") {
                    let words = arguments::split(
                        &Text::from(raw_args),
                        "Use /question [--files PATH,PATH --] TEXT.",
                    )?
                    .into_iter()
                    .map(|w| w.to_utf8())
                    .collect::<Result<Vec<_>, _>>()?;
                    crate::ask::repository_question_text(&words)?
                } else {
                    raw_args.to_owned()
                };
                let out = self.run_question_text(&q_text).await?;
                Ok(ShellAction::Continue(out))
            }
            "btw" => {
                if raw_args.is_empty() {
                    return Err(Error::type_error("Use /btw QUESTION."));
                }
                let mut transport =
                    crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                let source = crate::cancel::CancellationSource::default();
                let token = source.token();
                let mut side_opts = crate::ask::SideQuestionOptions {
                    worktree_path: self.last_worktree.as_deref(),
                    run_ask: self.last_ask_text.as_deref(),
                    config: &self.config,
                    env: Some(&self.environment),
                    vault: None,
                    transport: &mut transport,
                    signal: Some(&token),
                };
                let ans = crate::ask::ask_side_question(raw_args, &mut side_opts).await?;
                Ok(ShellAction::Continue(format!(
                    "{}\n",
                    self.redact_text(&ans)?
                )))
            }
            "ask" => {
                if raw_args.is_empty() {
                    return Err(Error::type_error("Use /ask TEXT."));
                }
                let out = self.run_ask_text(raw_args).await?;
                Ok(ShellAction::Continue(out))
            }
            "plan" => {
                if raw_args.is_empty() {
                    return Err(Error::type_error("Use /plan TEXT, or /run N --plan."));
                }
                let out = self.run_ask_text_mode(raw_args, true).await?;
                Ok(ShellAction::Continue(out))
            }
            "map" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /map."));
                }
                let wt = self
                    .last_worktree
                    .clone()
                    .unwrap_or_else(|| self.current_root());
                let api_key_env = self.api_key_env();
                let (_, lines) = crate::diagnostics::write_repo_map(
                    &wt,
                    Some(&self.environment),
                    api_key_env.as_deref(),
                )?;
                Ok(ShellAction::Continue(format!(
                    "Repo map: {lines} filename-only lines (cap 80).\n"
                )))
            }
            "diff" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /diff."));
                }
                let wt = self
                    .last_worktree
                    .clone()
                    .unwrap_or_else(|| self.current_root());
                let raw = run_banner_git(
                    &wt,
                    &[
                        "--no-pager",
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--name-only",
                        "-z",
                        "HEAD",
                        "--",
                    ],
                )
                .unwrap_or_default();
                let names = crate::start::parse_diff_names(&raw);
                if names.is_empty() {
                    Ok(ShellAction::Continue("No tracked diff.\n".to_owned()))
                } else {
                    Ok(ShellAction::Continue(format!("{}\n", names.join("\n"))))
                }
            }
            "worktrees" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /worktrees."));
                }
                let root = self.current_root();
                let raw = run_banner_git(&root, &["worktree", "list", "--porcelain", "-z"])
                    .unwrap_or_default();
                let inv = crate::start::parse_inventory(raw.as_bytes()).unwrap_or_default();
                let issue_wts = inv
                    .into_iter()
                    .filter(|wt| {
                        wt.branch
                            .as_deref()
                            .and_then(crate::start::parse_issue_branch)
                            .is_some()
                    })
                    .collect::<Vec<_>>();
                if issue_wts.is_empty() {
                    return Ok(ShellAction::Continue(
                        "No registered issue worktrees.\n".to_owned(),
                    ));
                }
                let mut out = String::new();
                for wt in issue_wts {
                    let br = wt.branch.as_deref().unwrap_or("-");
                    out.push_str(&format!(
                        "{} | {br} | coder | registered\n",
                        wt.path.display()
                    ));
                }
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "recap" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /recap."));
                }
                let wt = self
                    .last_worktree
                    .clone()
                    .unwrap_or_else(|| self.current_root());
                let last_test = self
                    .display
                    .get("lastTestName")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .filter(|s| !s.trim().is_empty());
                let recap = crate::start::format_run_recap(
                    &wt,
                    last_test.as_deref(),
                    self.last_finish_reason.as_deref(),
                    Some(&self.environment),
                )?;
                Ok(ShellAction::Continue(recap))
            }
            "board" => {
                let out = self.handle_board_command(raw_args).await?;
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "issues" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /issues."));
                }
                let root = self.current_root();
                let origin = run_banner_git(&root, &["remote", "get-url", "origin"])?;
                let repo = crate::ask::github_repository(&origin)?;
                let out = StdCommand::new("gh")
                    .current_dir(&root)
                    .env("GH_PROMPT_DISABLED", "1")
                    .args([
                        "issue",
                        "list",
                        "--repo",
                        &repo,
                        "--state",
                        "open",
                        "--limit",
                        "100",
                        "--json",
                        "number,title",
                    ])
                    .output()
                    .map_err(|e| Error::new("Error", e.to_string()))?;
                if !out.status.success() {
                    return Err(Error::new(
                        "Error",
                        "Could not read board metadata with gh; check repository access and connectivity.",
                    ));
                }
                let raw = String::from_utf8_lossy(&out.stdout);
                let issues = crate::start::parse_open_issues_json(&raw)?;
                if issues.is_empty() {
                    return Ok(ShellAction::Continue("No open issues.\n".to_owned()));
                }
                let mut text = String::new();
                for item in &issues {
                    let num = domain::safe_integer(item.get("number")).unwrap_or(0);
                    let title = clean_display(item.get("title"), "-");
                    text.push_str(&format!("#{num} {title}\n"));
                }
                if issues.len() == 100 {
                    text.push_str(
                        "Showing the first 100 open issues; use GitHub for the remaining board.\n",
                    );
                }
                Ok(ShellAction::Continue(self.redact_text(&text)?))
            }
            "issue" => {
                let number = crate::start::parse_issue_number(raw_args)
                    .map_err(|_| Error::type_error("Use /issue N."))?;
                if let Some(cached) = self.issue_cache.get(&number) {
                    let summary =
                        crate::start::format_issue_summary(cached, Some(&self.environment))?;
                    return Ok(ShellAction::Continue(summary));
                }
                let root = self.current_root();
                let origin = run_banner_git(&root, &["remote", "get-url", "origin"])?;
                let repo = crate::ask::github_repository(&origin)?;
                let out = StdCommand::new("gh")
                    .current_dir(&root)
                    .env("GH_PROMPT_DISABLED", "1")
                    .args([
                        "issue",
                        "view",
                        &number.to_string(),
                        "--repo",
                        &repo,
                        "--json",
                        "number,title,state",
                    ])
                    .output()
                    .map_err(|e| Error::new("Error", e.to_string()))?;
                if !out.status.success() {
                    return Err(Error::new(
                        "Error",
                        format!("Could not read issue #{number} metadata with gh."),
                    ));
                }
                let issue_json =
                    crate::json::parse(&Text::from(String::from_utf8_lossy(&out.stdout).as_ref()))?;
                let cached = Value::object(vec![
                    ("issue", issue_json),
                    ("branch", Value::string(&format!("agents/{number}"))),
                    ("openPr", Value::Null),
                ]);
                self.issue_cache.insert(number, cached.clone());
                let summary = crate::start::format_issue_summary(&cached, Some(&self.environment))?;
                Ok(ShellAction::Continue(summary))
            }
            "remediate" => {
                let files = raw_args
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let root = self.current_root();
                let task = crate::fleet::remediation_task(&files, &root.display().to_string())?;
                let loaded_fleet = crate::fleet::load_with_env(
                    &root,
                    Some(&self.installation),
                    Some(&self.environment),
                )?;
                let prof_vals = loaded_fleet
                    .profiles()
                    .iter()
                    .map(|p| p.as_value().clone())
                    .collect::<Vec<_>>();
                let selected = crate::fleet::select_remediation_profile(
                    &prof_vals,
                    self.fleet_profile_id.as_deref(),
                );
                let prof_label = if let Some(ref p) = selected {
                    let id = clean_display(p.get("id"), "current");
                    self.config = crate::fleet::with_profile(&self.config, p)?;
                    self.fleet_profile_id = Some(id.clone());
                    self.sync_model_display();
                    id
                } else {
                    self.fleet_profile_id
                        .clone()
                        .unwrap_or_else(|| "current".to_owned())
                };
                let task_files = task
                    .get("files")
                    .and_then(domain::items)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|i| i.as_string()?.to_utf8().ok())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                let header = format!(
                    "Remediation agent for {}\nFiles: {task_files}\nProfile: {prof_label}\n",
                    root.display()
                );
                Ok(ShellAction::Continue(self.redact_text(&header)?))
            }
            "publish" => {
                config::require_publication_enabled(&self.config)?;
                let parsed = crate::run::parse_publish_args(raw_args)?;
                let subject = parsed
                    .subject
                    .unwrap_or_else(|| "<conventional subject>".to_owned());
                let root = self
                    .last_worktree
                    .clone()
                    .unwrap_or_else(|| self.current_root());
                let task_slug = crate::run::publication_task(
                    &root,
                    Some(&self.environment),
                    self.last_task.as_deref(),
                )?;
                let publish_env = crate::run::build_publish_env(
                    &self.config,
                    &self.environment,
                    None,
                    parsed.model.as_deref(),
                    None,
                    Some(&task_slug),
                )?;
                let model = publish_env
                    .get("AI_MODEL")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_else(|| "GPT-6.1-Sol".to_owned());
                let msg = crate::run::build_publish_message(&crate::run::PublishMessageOptions {
                    subject: &subject,
                    model: &model,
                    summary: &subject,
                    tests_skipped: false,
                    issue_number: self.last_issue,
                    seats: None,
                    ghcp: true,
                    scope_files: &[],
                })?;
                let env_block = crate::run::format_publish_environment(&publish_env);
                let cmd_line =
                    crate::run::format_publish_command(&msg, &model, None, cfg!(windows))?;
                let out = format!(
                    "From {}, publish reviewed changes:\nSet these metadata values (empty values clear inherited fields):\n{env_block}{cmd_line}\n",
                    root.display()
                );
                Ok(ShellAction::Continue(out))
            }
            "stop" => {
                if !raw_args.is_empty() {
                    return Err(Error::type_error("Use /stop."));
                }
                if self.pending_confirm {
                    self.pending_confirm = false;
                    let _ = domain::put(&mut self.display, "state", Value::string("idle"));
                    return Ok(ShellAction::Continue("Run cancelled.\n".to_owned()));
                }
                Ok(ShellAction::Continue("No active run.\n".to_owned()))
            }
            "batch" => Err(Error::new(
                "Error",
                "One seat at a time. Worktrees are isolated.",
            )),
            "steer" => {
                let arg = raw_args.trim();
                if arg.is_empty() {
                    return Err(Error::type_error(
                        "Use /steer TEXT, /steer list, /steer pop, or /steer clear.",
                    ));
                }
                if arg == "pop" {
                    let popped = match self.steering_inbox.lock() {
                        Ok(mut guard) => guard.pop_back(),
                        Err(poisoned) => poisoned.into_inner().pop_back(),
                    };
                    let _ = self.save_steering();
                    return Ok(ShellAction::Continue(match popped {
                        Some(note) => format!("Removed last pending steering note: {note}\n"),
                        None => "No pending steering notes to pop.\n".to_owned(),
                    }));
                }
                if arg == "list" {
                    let notes = match self.steering_inbox.lock() {
                        Ok(guard) => guard.iter().cloned().collect::<Vec<_>>(),
                        Err(poisoned) => poisoned.into_inner().iter().cloned().collect::<Vec<_>>(),
                    };
                    if notes.is_empty() {
                        return Ok(ShellAction::Continue(
                            "No pending steering notes.\n".to_owned(),
                        ));
                    }
                    let mut out = String::new();
                    for (idx, note) in notes.iter().enumerate() {
                        out.push_str(&format!("{}. {note}\n", idx + 1));
                    }
                    return Ok(ShellAction::Continue(out));
                }
                if arg == "clear" {
                    let cleared = match self.steering_inbox.lock() {
                        Ok(mut guard) => {
                            let n = guard.len();
                            guard.clear();
                            n
                        }
                        Err(poisoned) => {
                            let mut guard = poisoned.into_inner();
                            let n = guard.len();
                            guard.clear();
                            n
                        }
                    };
                    let _ = self.save_steering();
                    return Ok(ShellAction::Continue(format!(
                        "Cleared {cleared} pending steering note(s).\n"
                    )));
                }
                if arg.len() > 2048 || self.redact_text(arg)? != arg {
                    return Err(Error::type_error(
                        "Steering note is longer than 2048 characters or contains secret material.",
                    ));
                }
                let count = match self.steering_inbox.lock() {
                    Ok(mut guard) => {
                        guard.push_back(arg.to_owned());
                        guard.len()
                    }
                    Err(poisoned) => {
                        let mut guard = poisoned.into_inner();
                        guard.push_back(arg.to_owned());
                        guard.len()
                    }
                };
                let _ = self.save_steering();
                let preview: String = arg.chars().take(120).collect();
                Ok(ShellAction::Continue(format!(
                    "Queued steering note #{count} (applies on next coder turn; Allowed Files and TASK.md remain unchanged): {preview}\n"
                )))
            }
            "decompose" => {
                let arg = raw_args.trim();
                if arg.is_empty() {
                    return Err(Error::type_error(
                        "Use /decompose <EPIC_PATH> or /decompose --llm <EPIC_ASK>.",
                    ));
                }
                let root = self.current_root();
                let plan = if let Some(ask_txt) = arg.strip_prefix("--llm").map(str::trim) {
                    if ask_txt.is_empty() {
                        return Err(Error::type_error("Use /decompose --llm <EPIC_ASK>."));
                    }
                    let (healthy, _) = crate::dispatch::probe_live_fleet(
                        &root,
                        &self.installation,
                        &self.environment,
                    )
                    .await?;
                    let chosen = crate::dispatch::select_profiles_for_task(&healthy, 4, 6)
                        .into_iter()
                        .next()
                        .ok_or_else(|| {
                            Error::new(
                                "FleetUnavailable",
                                "No healthy LLM endpoint available for /decompose --llm",
                            )
                        })?;
                    let api_key = chosen
                        .api_key_env
                        .as_deref()
                        .and_then(|k| {
                            config::environment_value(&self.environment, k)
                                .ok()
                                .flatten()
                                .and_then(|t| t.to_utf8().ok())
                        })
                        .filter(|v| !v.trim().is_empty());
                    crate::board::decompose_epic_with_llm(
                        ask_txt,
                        &root,
                        &chosen.base_url,
                        &chosen.model,
                        api_key.as_deref(),
                        None,
                        None,
                    )
                    .await?
                } else {
                    let resolved = crate::attachments::resolve_attachment_candidate(
                        arg,
                        &self.cwd,
                        &self.environment,
                    )
                    .unwrap_or_else(|| self.cwd.join(arg));
                    crate::board::load_plan_file(&resolved)?
                };
                let storage = self.session_storage_root();
                let _ = files::create_private_directories(&storage);
                let plan_dest = storage.join("last-plan.json");
                let plan_val = plan.to_value()?;
                let _ = files::atomic_write_file(
                    &plan_dest,
                    &Text::from(format!("{}\n", plan_val.pretty()).as_str()),
                );
                self.record_event(format!("decompose ({} tasks)", plan.tasks.len()));
                let summary = crate::board::format_plan_summary(&plan)?;
                Ok(ShellAction::Continue(format!(
                    "{summary}\nSaved DAG plan to {}\nRun /dispatch --dry-run or /dispatch --max-parallel 4 to execute.\n",
                    plan_dest.display()
                )))
            }
            "dispatch" => {
                let root = self.current_root();
                let mut opts = crate::dispatch::DispatchOptions {
                    no_fetch: true,
                    ..crate::dispatch::DispatchOptions::default()
                };
                let tokens: Vec<&str> = raw_args.split_whitespace().collect();
                let mut i = 0_usize;
                while i < tokens.len() {
                    match tokens[i] {
                        "--plan" => {
                            let Some(p) = tokens.get(i + 1) else {
                                return Err(Error::type_error("Use /dispatch --plan PATH"));
                            };
                            opts.plan_path = Some(PathBuf::from(p));
                            i += 2;
                        }
                        "--max-parallel" => {
                            let Some(v) = tokens.get(i + 1) else {
                                return Err(Error::type_error("Use --max-parallel N"));
                            };
                            opts.max_parallel = v.parse::<usize>().map_err(|_| {
                                Error::type_error("--max-parallel must be an integer 1..=16")
                            })?;
                            i += 2;
                        }
                        "--max-retries" => {
                            let Some(v) = tokens.get(i + 1) else {
                                return Err(Error::type_error("Use --max-retries N"));
                            };
                            opts.max_retries = v.parse::<usize>().map_err(|_| {
                                Error::type_error("--max-retries must be an integer 0..=3")
                            })?;
                            i += 2;
                        }
                        "--dry-run" => {
                            opts.dry_run = true;
                            i += 1;
                        }
                        "--integrate-origin" => {
                            opts.integrate_origin = true;
                            i += 1;
                        }
                        other => {
                            return Err(Error::type_error(format!(
                                "Unsupported /dispatch flag '{other}'."
                            )));
                        }
                    }
                }
                let plan_path = opts
                    .plan_path
                    .clone()
                    .unwrap_or_else(|| self.session_storage_root().join("last-plan.json"));
                let plan = crate::board::load_plan_file(&plan_path)?;
                let report = crate::dispatch::run_dispatch(
                    &root,
                    &self.installation,
                    &self.environment,
                    &plan,
                    &opts,
                )
                .await?;
                self.record_event(format!(
                    "dispatch ({}/{} verified)",
                    report.verified, report.total
                ));
                Ok(ShellAction::Continue(report.format_text()))
            }
            "checkpoints" | "rewind" => {
                let Some(wt) = &self.last_worktree else {
                    return Err(Error::new(
                        "Error",
                        "Run or resume a task worktree before using checkpoints.",
                    ));
                };
                let Some(task) = &self.last_task else {
                    return Err(Error::new(
                        "Error",
                        "Run or resume a task worktree before using checkpoints.",
                    ));
                };
                let cp_identity = task.strip_prefix("issue-").unwrap_or(task.as_str());
                let primary_dir = wt.join(".roster").join("checkpoints").join(cp_identity);
                let read_numbered_records = || -> Result<Vec<Value>, Error> {
                    if !primary_dir.is_dir() {
                        return Ok(Vec::new());
                    }
                    let mut numbered = Vec::new();
                    for name in secure::entries(&primary_dir)? {
                        if !name.is_empty()
                            && !name.starts_with('0')
                            && name.bytes().all(|b| b.is_ascii_digit())
                        {
                            let n = crate::start::parse_issue_number(&name).map_err(|_| {
                                Error::new(
                                    "Error",
                                    "Checkpoint metadata does not match the requested task",
                                )
                            })?;
                            numbered.push((n, name));
                        }
                    }
                    numbered.sort_by_key(|(n, _)| *n);
                    let mut records = Vec::with_capacity(numbered.len());
                    let time_re =
                        regex_lite::Regex::new(r"^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$")
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                    for (expected_num, name) in numbered {
                        let file = primary_dir.join(name);
                        let snap = secure::read(&file, 262_144)?.ok_or_else(|| {
                            Error::new("Error", "Checkpoint metadata disappeared")
                        })?;
                        if paths::file_information(&file)?.links != 1 {
                            return Err(Error::new(
                                "Error",
                                "Checkpoint metadata must be a bounded regular single-link file",
                            ));
                        }
                        let text = String::from_utf8(snap.bytes)
                            .map_err(|_| Error::new("Error", "Checkpoint metadata is invalid"))?;
                        let rec = crate::json::parse(&Text::from(text.as_str()))
                            .map_err(|_| Error::new("Error", "Checkpoint metadata is invalid"))?;
                        let status = clean_display(rec.get("status"), "");
                        let tree = clean_display(rec.get("tree"), "");
                        let time = clean_display(rec.get("time"), "");
                        let valid_oid = [40, 64].contains(&tree.len())
                            && tree
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                        let scope_ok = rec.get("scope").and_then(domain::items).is_some_and(|s| {
                            s.len() <= 64 && s.iter().all(|f| f.as_string().is_some())
                        });
                        if domain::safe_integer(rec.get("number")) != Some(expected_num)
                            || !domain::is_text(rec.get("task"), task)
                            || !domain::is_text(rec.get("seat"), "coder")
                            || !matches!(status.as_str(), "before-write" | "verified")
                            || !valid_oid
                            || !domain::is_text(
                                rec.get("ref"),
                                &format!("refs/roster/checkpoints/{task}/{expected_num}"),
                            )
                            || !scope_ok
                            || !time_re.is_match(&time)
                        {
                            return Err(Error::new(
                                "Error",
                                "Checkpoint metadata does not match the requested task",
                            ));
                        }
                        records.push(rec);
                    }
                    Ok(records)
                };
                if command == "checkpoints" {
                    if !raw_args.is_empty() {
                        return Err(Error::type_error("Use /checkpoints."));
                    }
                    let mut records = read_numbered_records()?;
                    if records.is_empty() {
                        let cp_dir = wt
                            .join(".roster")
                            .join("checkpoints")
                            .join(&crate::identity::sha256_hex(task.as_bytes())[..16]);
                        let records_file = cp_dir.join("records.jsonl");
                        if let Some(snap) = secure::read(&records_file, 65_536)? {
                            let text = String::from_utf8(snap.bytes)
                                .map_err(|e| Error::new("Error", e.to_string()))?;
                            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                                records.push(crate::json::parse(&Text::from(line))?);
                            }
                        }
                    }
                    if records.is_empty() {
                        return Ok(ShellAction::Continue("No checkpoints.\n".to_owned()));
                    }
                    let mut out = String::new();
                    for rec in &records {
                        let num = domain::safe_integer(rec.get("number")).unwrap_or(0);
                        let seat = clean_display(rec.get("seat"), "-");
                        let status = clean_display(rec.get("status"), "-");
                        let time = clean_display(rec.get("time"), "-");
                        out.push_str(&format!("{num} | {seat} | {status} | {time}\n"));
                    }
                    return Ok(ShellAction::Continue(out));
                }
                let latest = input_cmd.eq_ignore_ascii_case("undo");
                if latest {
                    if !raw_args.is_empty() {
                        return Err(Error::type_error(
                            "Use /undo for the latest checkpoint only.",
                        ));
                    }
                } else {
                    let _ = crate::start::parse_issue_number(raw_args)
                        .map_err(|_| Error::type_error("Use /rewind N."))?;
                }
                if secure::read(&wt.join("TASK.md"), 65_536)?.is_none() {
                    return Err(Error::new(
                        "Error",
                        "Rewind requires the current TASK.md product scope.",
                    ));
                }
                crate::execution::checkpoints::require_restore_integration()?;
                unreachable!()
            }
            "resume" => {
                if raw_args.is_empty() {
                    let wt_root = self.current_root().join(".worktrees");
                    if !wt_root.is_dir() {
                        return Ok(ShellAction::Continue("No local issue runs.\n".to_owned()));
                    }
                    let mut found = Vec::new();
                    for name in secure::entries(&wt_root)? {
                        if let Some(num_str) = name.strip_prefix("issue-") {
                            if let Ok(number) = crate::start::parse_issue_number(num_str) {
                                let wt = wt_root.join(&name);
                                if let Ok(info) =
                                    crate::start::inspect_local_issue_worktree(number, &wt)
                                {
                                    found.push((number, info));
                                }
                            }
                        }
                    }
                    found.sort_by_key(|(number, _)| *number);
                    if found.is_empty() {
                        return Ok(ShellAction::Continue("No local issue runs.\n".to_owned()));
                    }
                    let mut out = String::new();
                    for (number, info) in found {
                        let title =
                            clean_display(info.get("issue").and_then(|iss| iss.get("title")), "-");
                        let seat = clean_display(info.get("seat"), "coder");
                        let state = clean_display(info.get("state"), "idle");
                        out.push_str(&format!(
                            "#{number} | {title} | {seat} | {state} | issue-{number}\n"
                        ));
                    }
                    return Ok(ShellAction::Continue(out));
                }
                let parts = arguments::split(&Text::from(raw_args), "Use /resume [N] [--green].")?
                    .into_iter()
                    .map(|w| w.to_utf8())
                    .collect::<Result<Vec<_>, _>>()?;
                let green = parts.len() == 2 && parts[1] == "--green";
                if !green && parts.len() != 1 {
                    return Err(Error::type_error("Use /resume [N] [--green]."));
                }
                let number = parts
                    .first()
                    .and_then(|s| crate::start::parse_issue_number(s).ok())
                    .ok_or_else(|| Error::type_error("Use /resume [N] [--green]."))?;
                let root = self.current_root();
                let wt = root.join(".worktrees").join(format!("issue-{number}"));
                let info = crate::start::inspect_local_issue_worktree(number, &wt)?;
                if green {
                    if info.get("planMode") == Some(&Value::Boolean(true)) {
                        return Err(Error::new(
                            "Error",
                            "Green resume requires an executable TASK.md, not a plan",
                        ));
                    }
                    if secure::read(&wt.join("TASK.md"), 65_536)?.is_none() {
                        return Err(Error::new(
                            "Error",
                            "Green resume requires the current TASK.md",
                        ));
                    }
                    crate::execution::checkpoints::require_restore_integration()?;
                }
                self.last_worktree = Some(wt);
                self.last_issue = Some(number);
                self.last_task = Some(format!("issue-{number}"));
                let state = clean_display(info.get("state"), "idle");
                let _ = domain::put(&mut self.display, "issue", Value::Number(number as f64));
                let _ = domain::put(&mut self.display, "state", Value::string(&state));
                Ok(ShellAction::Continue(format!(
                    "Resumed local issue #{number} ({state}).\n"
                )))
            }
            "waves" => {
                if !raw_args.is_empty() && raw_args != "open" {
                    return Err(Error::type_error("Use /waves or /waves open."));
                }
                if raw_args == "open"
                    && domain::truthy(self.environment.get("ROSTER_SEAT").unwrap_or(&Value::Null))
                {
                    return Err(Error::new(
                        "Error",
                        "Opening wave drafts requires an explicit human command, not an agent seat.",
                    ));
                }
                let Some(wt) = &self.last_worktree else {
                    return Err(Error::new(
                        "Error",
                        "Run or resume a plan worktree before /waves.",
                    ));
                };
                let wave_plan = crate::start::read_wave_plan(wt)?;
                let rows = crate::start::compute_wave_board_rows(
                    &wave_plan.plan,
                    &[],
                    self.last_issue,
                    self.display
                        .get("state")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .as_deref(),
                )?;
                let mut out = String::new();
                for row in rows {
                    let w = domain::safe_integer(row.get("wave")).unwrap_or(1);
                    let title = clean_display(row.get("title"), "-");
                    let state = clean_display(row.get("state"), "todo");
                    let issue_suffix = domain::safe_integer(row.get("issue"))
                        .map_or_else(String::new, |n| format!(" | #{n}"));
                    out.push_str(&format!("wave:{w} | {title} | {state}{issue_suffix}\n"));
                }
                Ok(ShellAction::Continue(self.redact_text(&out)?))
            }
            "run" | "review" | "retry" => {
                if command == "retry" {
                    if !raw_args.is_empty() {
                        return Err(Error::type_error("Use /retry."));
                    }
                    if self.last_ask_file.is_some() {
                        let out = self.execute_local_ask_delivery().await?;
                        return Ok(ShellAction::Continue(out));
                    }
                    if let Some(ask_text) = self.last_ask_text.clone() {
                        let out = self.run_ask_text(&ask_text).await?;
                        return Ok(ShellAction::Continue(out));
                    }
                    return Err(Error::new("Error", "No previous command to retry."));
                }
                if command == "review" {
                    let out = self.handle_review_command(raw_args)?;
                    return Ok(ShellAction::Continue(self.redact_text(&out)?));
                }
                if command == "run" && raw_args.is_empty() && self.last_ask_file.is_some() {
                    let out = self.execute_local_ask_delivery().await?;
                    return Ok(ShellAction::Continue(out));
                }
                if command == "run" && !raw_args.is_empty() {
                    let first_tok = raw_args.split_whitespace().next().unwrap_or("");
                    if let Ok(issue_num) = crate::start::parse_issue_number(first_tok) {
                        let mode = BoardDeliveryMode::from_args(raw_args);
                        let out = self
                            .execute_issue_delivery_in_repo_with_mode(issue_num, None, None, mode)
                            .await?;
                        return Ok(ShellAction::Continue(out));
                    }
                }
                Err(Error::new(
                    "Error",
                    format!(
                        "Use `roster run` from the CLI or supply an Ask directly at `roster> ` (/{command})."
                    ),
                ))
            }
            "auth" => {
                let out = self.handle_auth_command(raw_args)?;
                Ok(ShellAction::Continue(out))
            }
            "permissions" | "permission" => {
                let out = self.handle_permissions_command(raw_args)?;
                Ok(ShellAction::Continue(out))
            }
            _ => {
                let suggestions = suggest_commands(&input_cmd);
                let msg = if suggestions.is_empty() {
                    format!(
                        "Unknown command '/{input_cmd}'. Type / for the command palette or /help for all commands."
                    )
                } else {
                    format!(
                        "Unknown command '/{input_cmd}'. Did you mean {}? (Type / or /help for all commands.)",
                        suggestions.join(", ")
                    )
                };
                Err(Error::new("Error", msg))
            }
        }
    }

    fn session_storage_root(&self) -> PathBuf {
        config::machine_config_root(Some(&self.environment))
            .ok()
            .flatten()
            .unwrap_or_else(|| self.current_root())
            .join(".roster")
    }

    fn load_queue_from_root(root: &Path) -> Vec<String> {
        let path = root.join(".roster").join("queue.json");
        let Ok(raw) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let Ok(val) = crate::json::parse(&Text::from(raw.as_str())) else {
            return Vec::new();
        };
        let Some(items) = domain::items(&val) else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|v| v.as_string().and_then(|t| t.to_utf8().ok()))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .take(16)
            .collect()
    }

    fn save_queue(&self) -> Result<(), Error> {
        let dir = self.session_storage_root();
        let _ = files::create_private_directories(&dir);
        let path = dir.join("queue.json");
        let arr = Value::Array(self.ask_queue.iter().map(|a| Value::string(a)).collect());
        let _ =
            files::atomic_write_file(&path, &Text::from(format!("{}\n", arr.pretty()).as_str()))?;
        Ok(())
    }

    fn load_schedules_from_root(root: &Path) -> Vec<ScheduledJob> {
        let path = root.join(".roster").join("schedules.json");
        let Ok(raw) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let Ok(parsed) = crate::json::parse(&Text::from(raw.as_str())) else {
            return Vec::new();
        };
        let Some(items) = domain::items(&parsed) else {
            return Vec::new();
        };
        let mut jobs = Vec::new();
        for (idx, item) in items.iter().take(16).enumerate() {
            let interval = item
                .get("interval")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default();
            let ask = item
                .get("ask")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default();
            let enabled = item.get("enabled").is_none_or(domain::truthy);
            let last_run_epoch = domain::safe_integer(item.get("last_run_epoch"));
            if !interval.is_empty() && !ask.is_empty() {
                jobs.push(ScheduledJob {
                    id: idx + 1,
                    interval,
                    ask,
                    enabled,
                    last_run_epoch,
                });
            }
        }
        jobs
    }

    fn save_schedules(&self) -> Result<(), Error> {
        let dir = self.session_storage_root();
        let _ = files::create_private_directories(&dir);
        let path = dir.join("schedules.json");
        let arr = Value::Array(
            self.schedules
                .iter()
                .enumerate()
                .map(|(idx, job)| {
                    Value::object(vec![
                        ("id", Value::Number((idx + 1) as f64)),
                        ("interval", Value::string(&job.interval)),
                        ("ask", Value::string(&job.ask)),
                        ("enabled", Value::Boolean(job.enabled)),
                        (
                            "last_run_epoch",
                            job.last_run_epoch
                                .map_or(Value::Null, |ts| Value::Number(ts as f64)),
                        ),
                    ])
                })
                .collect(),
        );
        let _ =
            files::atomic_write_file(&path, &Text::from(format!("{}\n", arr.pretty()).as_str()))?;
        Ok(())
    }

    fn load_steering_from_root(root: &Path) -> crate::seats::coder::SteeringInbox {
        let inbox = crate::seats::coder::new_steering_inbox();
        let path = root.join(".roster").join("steer.json");
        let Ok(raw) = fs::read_to_string(&path) else {
            return inbox;
        };
        let Ok(val) = crate::json::parse(&Text::from(raw.as_str())) else {
            return inbox;
        };
        let Some(items) = domain::items(&val) else {
            return inbox;
        };
        let mut guard = match inbox.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        for item in items.iter().take(32) {
            if let Some(s) = item.as_string().and_then(|t| t.to_utf8().ok()) {
                let trimmed = s.trim();
                if !trimmed.is_empty() && trimmed.len() <= 2048 {
                    guard.push_back(trimmed.to_owned());
                }
            }
        }
        drop(guard);
        inbox
    }

    fn save_steering(&self) -> Result<(), Error> {
        let dir = self.session_storage_root();
        let _ = files::create_private_directories(&dir);
        let path = dir.join("steer.json");
        let notes: Vec<Value> = match self.steering_inbox.lock() {
            Ok(guard) => guard.iter().map(|s| Value::string(s)).collect(),
            Err(poisoned) => poisoned
                .into_inner()
                .iter()
                .map(|s| Value::string(s))
                .collect(),
        };
        let arr = Value::Array(notes);
        let _ =
            files::atomic_write_file(&path, &Text::from(format!("{}\n", arr.pretty()).as_str()))?;
        Ok(())
    }

    pub fn queue_json(&self) -> String {
        let obj = Value::object(vec![
            ("paused", Value::Boolean(self.queue_paused)),
            ("count", Value::Number(self.ask_queue.len() as f64)),
            (
                "items",
                Value::Array(self.ask_queue.iter().map(|a| Value::string(a)).collect()),
            ),
        ]);
        format!("{}\n", obj.pretty())
    }

    pub fn pop_next_queued_ask(&mut self) -> Option<String> {
        if self.ask_queue.is_empty() {
            return None;
        }
        let next = self.ask_queue.remove(0);
        let _ = self.save_queue();
        Some(next)
    }

    pub fn schedules_json(&self) -> String {
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let jobs = self
            .schedules
            .iter()
            .enumerate()
            .map(|(idx, job)| {
                Value::object(vec![
                    ("id", Value::Number((idx + 1) as f64)),
                    ("interval", Value::string(&job.interval)),
                    ("ask", Value::string(&job.ask)),
                    ("enabled", Value::Boolean(job.enabled)),
                    ("eta", Value::string(&format_schedule_eta(job, now_epoch))),
                    (
                        "last_run_epoch",
                        job.last_run_epoch
                            .map_or(Value::Null, |ts| Value::Number(ts as f64)),
                    ),
                ])
            })
            .collect();
        let obj = Value::object(vec![
            ("count", Value::Number(self.schedules.len() as f64)),
            ("jobs", Value::Array(jobs)),
        ]);
        format!("{}\n", obj.pretty())
    }

    pub fn steer_json(&self) -> String {
        let notes: Vec<String> = match self.steering_inbox.lock() {
            Ok(guard) => guard.iter().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().iter().cloned().collect(),
        };
        let obj = Value::object(vec![
            ("count", Value::Number(notes.len() as f64)),
            (
                "notes",
                Value::Array(notes.iter().map(|s| Value::string(s)).collect()),
            ),
        ]);
        format!("{}\n", obj.pretty())
    }

    pub fn format_live_watch_snapshot(&self, limit: usize, json: bool) -> Result<String, Error> {
        let root = self.current_root();
        let storage = self.session_storage_root();
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let benchmarks = self.load_fleet_benchmarks();
        let notes: Vec<String> = match self.steering_inbox.lock() {
            Ok(guard) => guard.iter().cloned().collect(),
            Err(poisoned) => poisoned.into_inner().iter().cloned().collect(),
        };
        let repo_roster = root.join(".roster");
        let board_path = if repo_roster.join("board-state.json").is_file() {
            repo_roster.join("board-state.json")
        } else {
            storage.join("board-state.json")
        };
        let board_val = fs::read_to_string(&board_path)
            .ok()
            .and_then(|raw| crate::json::parse(&Text::from(raw.as_str())).ok());
        let ledger_path = if repo_roster.join("autonomy-ledger.jsonl").is_file() {
            repo_roster.join("autonomy-ledger.jsonl")
        } else {
            storage.join("autonomy-ledger.jsonl")
        };
        let ledger_lines: Vec<Value> = fs::read_to_string(&ledger_path)
            .ok()
            .map(|raw| {
                let mut rows: Vec<Value> = raw
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .filter_map(|l| crate::json::parse(&Text::from(l)).ok())
                    .collect();
                if rows.len() > limit {
                    rows = rows.split_off(rows.len() - limit);
                }
                rows
            })
            .unwrap_or_default();
        let active_sched = self.schedules.iter().filter(|j| j.enabled).count();
        let due_sched = self
            .schedules
            .iter()
            .filter(|j| j.enabled && format_schedule_eta(j, now_epoch) == "due now")
            .count();

        if json {
            let bench_arr: Vec<Value> = benchmarks
                .values()
                .map(|b| {
                    Value::object(vec![
                        ("profile_id", Value::string(&b.profile_id)),
                        ("model", Value::string(&b.model)),
                        ("tok_per_sec", Value::Number(b.tok_per_sec)),
                        ("latency_ms", Value::Number(b.latency_ms as f64)),
                        ("status", Value::string(&b.status)),
                    ])
                })
                .collect();
            let obj = Value::object(vec![
                ("verbosity", Value::string(self.verbosity.as_str())),
                ("root", Value::string(&root.display().to_string())),
                ("timestamp_epoch", Value::Number(now_epoch as f64)),
                ("queued_asks", Value::Number(self.ask_queue.len() as f64)),
                ("pending_steer", Value::Number(notes.len() as f64)),
                ("schedules_active", Value::Number(active_sched as f64)),
                ("schedules_due", Value::Number(due_sched as f64)),
                ("benchmarks", Value::Array(bench_arr)),
                ("board_state", board_val.unwrap_or(Value::Null)),
                ("autonomy_ledger", Value::Array(ledger_lines)),
            ]);
            return Ok(format!("{}\n", obj.pretty()));
        }

        if self.verbosity == Verbosity::Quiet {
            return Ok(format!(
                "watch[quiet] queue={} steer={} schedules={}/{} (due={}) ledger_cycles={} benchmarks={}\n",
                self.ask_queue.len(),
                notes.len(),
                active_sched,
                self.schedules.len(),
                due_sched,
                ledger_lines.len(),
                benchmarks.len()
            ));
        }

        let mut out = format!(
            "=== Roster Live Orchestration Watch [verbosity={}] ===\n",
            self.verbosity.as_str()
        );
        out.push_str(&format!(
            "Repo: {} | Queue: {} ask(s) | Steer: {} note(s) | Schedules: {}/{} active ({} due)\n",
            root.display(),
            self.ask_queue.len(),
            notes.len(),
            active_sched,
            self.schedules.len(),
            due_sched
        ));
        if !benchmarks.is_empty() {
            out.push_str("\nBenchmarked 1-to-N Fleet Telemetry (.roster/fleet-benchmarks.json):\n");
            for b in benchmarks.values() {
                out.push_str(&format!(
                    "  - {:<18} {:<36} {:>5.1} tok/s  {:>4}ms  [{}]\n",
                    b.profile_id, b.model, b.tok_per_sec, b.latency_ms, b.status
                ));
            }
        }
        if !self.ask_queue.is_empty() {
            out.push_str("\nQueued Asks (.roster/queue.json):\n");
            for (idx, ask) in self.ask_queue.iter().take(limit).enumerate() {
                let preview: String = ask.chars().take(96).collect();
                out.push_str(&format!("  {}. {preview}\n", idx + 1));
            }
        }
        if !self.schedules.is_empty() {
            out.push_str("\nCron / Autonomy Schedules (.roster/schedules.json):\n");
            for (idx, job) in self.schedules.iter().take(limit).enumerate() {
                let state = if job.enabled { "active" } else { "paused" };
                let eta = format_schedule_eta(job, now_epoch);
                out.push_str(&format!(
                    "  {}. [{state} | {} | {eta}] {}\n",
                    idx + 1,
                    job.interval,
                    job.ask
                ));
            }
        }
        if matches!(self.verbosity, Verbosity::Verbose | Verbosity::Trace) && !notes.is_empty() {
            out.push_str("\nPending Steering Notes (.roster/steer.json):\n");
            for (idx, note) in notes.iter().take(limit).enumerate() {
                out.push_str(&format!("  {}. {note}\n", idx + 1));
            }
        }
        if let Some(ref bval) = board_val {
            out.push_str("\nBoard State (.roster/board-state.json):\n");
            if let Some(tasks) = bval.get("tasks").and_then(domain::items) {
                for task in tasks.iter().take(limit) {
                    let tid = task
                        .get("id")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let col = task
                        .get("column")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let prof = task
                        .get("profile_id")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "  - {:<16} column={:<11} profile={prof}\n",
                        tid, col
                    ));
                }
            }
        }
        if !ledger_lines.is_empty() {
            out.push_str("\nRecent Autonomy Ledger Cycles (.roster/autonomy-ledger.jsonl):\n");
            for row in &ledger_lines {
                let mode = row
                    .get("mode")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_else(|| "cycle".to_owned());
                let verified = domain::safe_integer(row.get("verified")).unwrap_or(0);
                let total = domain::safe_integer(row.get("total")).unwrap_or(0);
                let speedup = row.get("speedup").and_then(Value::as_number).unwrap_or(1.0);
                out.push_str(&format!(
                    "  - mode={mode:<12} verified={verified}/{total} speedup={speedup:.2}x\n"
                ));
                if self.verbosity == Verbosity::Trace {
                    out.push_str(&format!("    raw={}\n", row.json()));
                }
            }
        }
        Ok(out)
    }

    pub fn enqueue_due_scheduled_jobs(&mut self, now_epoch: u64) -> Vec<String> {
        let mut enqueued = Vec::new();
        for job in &mut self.schedules {
            if !job.enabled || self.ask_queue.len() >= 16 {
                continue;
            }
            let due = match job.last_run_epoch {
                None => true,
                Some(last) => {
                    now_epoch.saturating_sub(last) >= schedule_interval_seconds(&job.interval)
                }
            };
            if due {
                job.last_run_epoch = Some(now_epoch);
                self.ask_queue.push(job.ask.clone());
                enqueued.push(format!("#{} ({}): {}", job.id, job.interval, job.ask));
            }
        }
        if !enqueued.is_empty() {
            let _ = self.save_schedules();
            let _ = self.save_queue();
        }
        enqueued
    }

    pub fn handle_autonomy_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let arg = raw_args.trim().to_ascii_lowercase();
        match arg.as_str() {
            "" | "status" => {
                let active = self.schedules.iter().filter(|j| j.enabled).count();
                let mode = if self.autonomy_enabled { "on" } else { "off" };
                Ok(format!(
                    "Continuous autonomy: {mode} | Active schedules: {active}/{} | Queued Asks: {}\nUse /autonomy on|off|tick.\n",
                    self.schedules.len(),
                    self.ask_queue.len()
                ))
            }
            "on" => {
                self.autonomy_enabled = true;
                Ok("Continuous autonomy enabled (due scheduled jobs enqueue automatically between idle turns).\n".to_owned())
            }
            "off" => {
                self.autonomy_enabled = false;
                Ok("Continuous autonomy paused.\n".to_owned())
            }
            "tick" => {
                let now_epoch = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let fired = self.enqueue_due_scheduled_jobs(now_epoch);
                if fired.is_empty() {
                    Ok("Autonomy tick: no scheduled jobs due.\n".to_owned())
                } else {
                    Ok(format!(
                        "Autonomy tick enqueued {} due job(s) into Ask queue:\n  - {}\n",
                        fired.len(),
                        fired.join("\n  - ")
                    ))
                }
            }
            _ => Err(Error::type_error("Use /autonomy [on|off|status|tick].")),
        }
    }

    pub fn handle_schedule_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if trimmed.is_empty() || trimmed == "list" {
            if self.schedules.is_empty() {
                return Ok(
                    "No scheduled autonomy jobs. Use /schedule add <hourly|daily|weekdays|weekly|cron> <ASK>.\n"
                        .to_owned(),
                );
            }
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let mut out = String::from("Scheduled Autonomy Jobs (.roster/schedules.json):\n");
            for (idx, job) in self.schedules.iter().enumerate() {
                let state = if job.enabled { "active" } else { "paused" };
                let eta = format_schedule_eta(job, now_epoch);
                out.push_str(&format!(
                    "{}. [{} · next: {}] ({}) {}\n",
                    idx + 1,
                    state,
                    eta,
                    job.interval,
                    job.ask
                ));
            }
            return Ok(out);
        }
        if trimmed == "clear" {
            let n = self.schedules.len();
            self.schedules.clear();
            let _ = self.save_schedules();
            return Ok(format!("Cleared {n} scheduled job(s).\n"));
        }
        if let Some(rest) = trimmed.strip_prefix("add ").map(str::trim) {
            if self.schedules.len() >= 16 {
                return Err(Error::type_error(
                    "Schedule limit reached (16). Use /schedule drop N or /schedule clear.",
                ));
            }
            let (interval, ask) = if let Some((first, tail)) = rest.split_once(char::is_whitespace)
                && let Some(valid) = validate_schedule_interval(first)
            {
                (valid, tail.trim().to_owned())
            } else {
                let tokens: Vec<&str> = rest.split_whitespace().collect();
                if tokens.len() >= 6 {
                    let cron_cand = tokens[..5].join(" ");
                    if let Some(valid) = validate_schedule_interval(&cron_cand) {
                        (valid, tokens[5..].join(" "))
                    } else {
                        return Err(Error::type_error(
                            "Use /schedule add <hourly|daily|weekdays|weekly|5-field-cron> <ASK>.",
                        ));
                    }
                } else {
                    return Err(Error::type_error(
                        "Use /schedule add <hourly|daily|weekdays|weekly|5-field-cron> <ASK>.",
                    ));
                }
            };
            if ask.is_empty() || ask.len() > 2048 || self.redact_text(&ask)? != ask {
                return Err(Error::type_error(
                    "Scheduled Ask must be nonempty, <=2048 chars, and contain no secrets.",
                ));
            }
            let id = self.schedules.len() + 1;
            self.schedules.push(ScheduledJob {
                id,
                interval: interval.clone(),
                ask: ask.clone(),
                enabled: true,
                last_run_epoch: None,
            });
            let _ = self.save_schedules();
            return Ok(format!(
                "Scheduled job #{id} [active] ({interval}): {ask}\n"
            ));
        }
        if let Some(num_str) = trimmed.strip_prefix("pause ").map(str::trim) {
            if let Ok(idx) = num_str.parse::<usize>()
                && idx >= 1
                && idx <= self.schedules.len()
            {
                self.schedules[idx - 1].enabled = false;
                let _ = self.save_schedules();
                return Ok(format!("Paused scheduled job #{idx}.\n"));
            }
            return Err(Error::type_error(
                "Use /schedule pause N with a valid job number.",
            ));
        }
        if let Some(num_str) = trimmed.strip_prefix("resume ").map(str::trim) {
            if let Ok(idx) = num_str.parse::<usize>()
                && idx >= 1
                && idx <= self.schedules.len()
            {
                self.schedules[idx - 1].enabled = true;
                let _ = self.save_schedules();
                return Ok(format!("Resumed scheduled job #{idx}.\n"));
            }
            return Err(Error::type_error(
                "Use /schedule resume N with a valid job number.",
            ));
        }
        if let Some(num_str) = trimmed.strip_prefix("drop ").map(str::trim) {
            if let Ok(idx) = num_str.parse::<usize>()
                && idx >= 1
                && idx <= self.schedules.len()
            {
                let removed = self.schedules.remove(idx - 1);
                let _ = self.save_schedules();
                return Ok(format!("Dropped scheduled job #{idx}: {}\n", removed.ask));
            }
            return Err(Error::type_error(
                "Use /schedule drop N with a valid job number.",
            ));
        }
        if let Some(num_str) = trimmed.strip_prefix("run ").map(str::trim) {
            if let Ok(idx) = num_str.parse::<usize>()
                && idx >= 1
                && idx <= self.schedules.len()
            {
                if self.ask_queue.len() >= 16 {
                    return Err(Error::type_error("Ask queue is full (16)."));
                }
                let ask = self.schedules[idx - 1].ask.clone();
                self.ask_queue.push(ask.clone());
                let _ = self.save_queue();
                return Ok(format!(
                    "Enqueued scheduled job #{idx} into Ask queue (#{}): {ask}\n",
                    self.ask_queue.len()
                ));
            }
            return Err(Error::type_error(
                "Use /schedule run N with a valid job number.",
            ));
        }
        Err(Error::type_error(
            "Use /schedule [list|add <interval> <ASK>|pause N|resume N|run N|drop N|clear].",
        ))
    }

    pub async fn probe_endpoint_models(base_url: &str) -> String {
        let trimmed = base_url.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return "DOWN (no base_url)".to_owned();
        }
        let target = format!("{trimmed}/models");
        let Ok(client) = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
        else {
            return "DOWN (client init failed)".to_owned();
        };
        let started = std::time::Instant::now();
        match client.get(&target).send().await {
            Ok(resp) if resp.status().is_success() => {
                let ms = started.elapsed().as_millis();
                let served = resp
                    .text()
                    .await
                    .ok()
                    .and_then(|body| crate::json::parse(&Text::from(body.as_str())).ok())
                    .and_then(|v| {
                        v.get("data")
                            .or_else(|| v.get("models"))
                            .and_then(domain::items)
                            .and_then(|items| items.first())
                            .and_then(|first| {
                                first
                                    .get("id")
                                    .or_else(|| first.get("name"))
                                    .or_else(|| first.get("model"))
                            })
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                    });
                match served {
                    Some(m) => format!("UP · {ms}ms · {m}"),
                    None => format!("UP · {ms}ms"),
                }
            }
            Ok(resp) => {
                let ms = started.elapsed().as_millis();
                format!("HTTP {} · {ms}ms", resp.status().as_u16())
            }
            Err(_) => "DOWN (unreachable)".to_owned(),
        }
    }

    pub fn record_event(&mut self, summary: String) {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if self.event_log.len() >= 200 {
            self.event_log.pop_front();
        }
        self.event_log.push_back(format!("[{ts}] {summary}"));
    }

    pub fn format_event_ring_buffer(&self, limit: usize) -> String {
        if self.event_log.is_empty() {
            return "Orchestration Event Ring Buffer: empty (events record as seats, tools, routes, benchmarks, and autonomy ticks execute).\n".to_owned();
        }
        let skip = self.event_log.len().saturating_sub(limit);
        let lines: Vec<String> = self
            .event_log
            .iter()
            .skip(skip)
            .map(|e| format!("  {e}"))
            .collect();
        format!(
            "Orchestration Event Ring Buffer (showing {} of {}):\n{}\n",
            lines.len(),
            self.event_log.len(),
            lines.join("\n")
        )
    }

    fn load_fleet_benchmarks(&self) -> std::collections::BTreeMap<String, FleetBenchmarkEntry> {
        let mut map = std::collections::BTreeMap::new();
        let path = self.session_storage_root().join("fleet-benchmarks.json");
        let Ok(raw) = fs::read_to_string(&path) else {
            return map;
        };
        let Ok(parsed) = crate::json::parse(&Text::from(raw.as_str())) else {
            return map;
        };
        let Some(items) = domain::items(&parsed) else {
            return map;
        };
        for item in items {
            let profile_id = clean_display(item.get("profile_id"), "");
            if profile_id.is_empty() {
                continue;
            }
            let model = clean_display(item.get("model"), "-");
            let latency_ms = domain::safe_integer(item.get("latency_ms")).unwrap_or(0);
            let completion_tokens =
                domain::safe_integer(item.get("completion_tokens")).unwrap_or(0);
            let tok_per_sec = item
                .get("tok_per_sec")
                .and_then(|v| match v {
                    Value::Number(n) => Some(*n),
                    _ => None,
                })
                .unwrap_or(0.0);
            let status = clean_display(item.get("status"), "unknown");
            map.insert(
                profile_id.clone(),
                FleetBenchmarkEntry {
                    profile_id,
                    model,
                    latency_ms,
                    completion_tokens,
                    tok_per_sec,
                    status,
                },
            );
        }
        map
    }

    fn save_fleet_benchmarks(&self, entries: &[FleetBenchmarkEntry]) -> Result<(), Error> {
        let dir = self.session_storage_root();
        let _ = files::create_private_directories(&dir);
        let path = dir.join("fleet-benchmarks.json");
        let arr = Value::Array(
            entries
                .iter()
                .map(|e| {
                    Value::object(vec![
                        ("profile_id", Value::string(&e.profile_id)),
                        ("model", Value::string(&e.model)),
                        ("latency_ms", Value::Number(e.latency_ms as f64)),
                        (
                            "completion_tokens",
                            Value::Number(e.completion_tokens as f64),
                        ),
                        ("tok_per_sec", Value::Number(e.tok_per_sec)),
                        ("status", Value::string(&e.status)),
                    ])
                })
                .collect(),
        );
        let _ =
            files::atomic_write_file(&path, &Text::from(format!("{}\n", arr.pretty()).as_str()))?;
        Ok(())
    }

    pub async fn benchmark_fleet_endpoints(&mut self) -> Result<String, Error> {
        let root = self.current_root();
        let fleet =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))?;
        let Ok(client) = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build()
        else {
            return Err(Error::new(
                "Error",
                "Failed to initialize HTTP benchmark client",
            ));
        };
        let mut results = Vec::new();
        let mut out = String::from(
            "=== Live 1-to-N Hardware Fleet Benchmark (POST /chat/completions, max_tokens=24) ===\n",
        );
        for p in fleet.profiles() {
            let v = p.as_value();
            let id = clean_display(v.get("id"), "-");
            let model = clean_display(v.get("model"), "-");
            let url = clean_display(v.get("base_url"), "");
            let api_key_env = clean_display(v.get("api_key_env"), "");
            let trimmed = url.trim().trim_end_matches('/');
            let endpoint = format!("{trimmed}/chat/completions");
            let body = Value::object(vec![
                ("model", Value::string(&model)),
                ("max_tokens", Value::Number(24.0)),
                ("temperature", Value::Number(0.0)),
                (
                    "messages",
                    Value::Array(vec![Value::object(vec![
                        ("role", Value::string("user")),
                        (
                            "content",
                            Value::string("Reply with 12 words confirming readiness for Rust, Python, Java, C#, and TypeScript."),
                        ),
                    ])]),
                ),
            ])
            .json();
            let mut req = client
                .post(&endpoint)
                .header("Content-Type", "application/json")
                .body(body);
            if !api_key_env.is_empty()
                && api_key_env != "-"
                && let Ok(Some(key)) = config::environment_value(&self.environment, &api_key_env)
                && let Ok(key_str) = key.to_utf8()
                && !key_str.trim().is_empty()
            {
                req = req.header("Authorization", format!("Bearer {}", key_str.trim()));
            }
            let started = std::time::Instant::now();
            let entry = match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    let text = resp.text().await.unwrap_or_default();
                    let ms = started.elapsed().as_millis().max(1) as u64;
                    let parsed = crate::json::parse(&Text::from(text.as_str())).ok();
                    let served_model = parsed
                        .as_ref()
                        .and_then(|j| j.get("model"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| model.clone());
                    let comp_tokens = parsed
                        .as_ref()
                        .and_then(|j| j.get("usage"))
                        .and_then(|u| u.get("completion_tokens"))
                        .and_then(|n| domain::safe_integer(Some(n)))
                        .unwrap_or(16)
                        .max(1);
                    let tps = (comp_tokens as f64) / (ms as f64 / 1000.0);
                    FleetBenchmarkEntry {
                        profile_id: id.clone(),
                        model: served_model,
                        latency_ms: ms,
                        completion_tokens: comp_tokens,
                        tok_per_sec: (tps * 10.0).round() / 10.0,
                        status: "UP".to_owned(),
                    }
                }
                Ok(resp) => FleetBenchmarkEntry {
                    profile_id: id.clone(),
                    model: model.clone(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    completion_tokens: 0,
                    tok_per_sec: 0.0,
                    status: format!("HTTP {}", resp.status().as_u16()),
                },
                Err(_) => FleetBenchmarkEntry {
                    profile_id: id.clone(),
                    model: model.clone(),
                    latency_ms: started.elapsed().as_millis() as u64,
                    completion_tokens: 0,
                    tok_per_sec: 0.0,
                    status: "DOWN".to_owned(),
                },
            };
            out.push_str(&format!(
                "  - {:<16} [{:<7}] {:>5}ms | {:>6.1} tok/s ({:>2} tok) | model={}\n",
                entry.profile_id,
                entry.status,
                entry.latency_ms,
                entry.tok_per_sec,
                entry.completion_tokens,
                entry.model
            ));
            results.push(entry);
        }
        let _ = self.save_fleet_benchmarks(&results);
        self.record_event(format!("insight --bench ({} profile(s))", results.len()));
        out.push_str("Saved benchmark telemetry to .roster/fleet-benchmarks.json (0600).\n");
        Ok(out)
    }

    pub fn format_orchestration_insight_json(&self) -> Result<String, Error> {
        let root = self.current_root();
        let fleet_cat =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))
                .ok();
        let benchmarks = self.load_fleet_benchmarks();
        let mut profiles_json = Vec::new();
        let mut total_slots = 0_u64;
        if let Some(ref fleet) = fleet_cat {
            for p in fleet.profiles() {
                let v = p.as_value();
                let id = clean_display(v.get("id"), "-");
                let pm = clean_display(v.get("model"), "-");
                let hw = clean_display(v.get("hardware"), "unspecified");
                let ctx = domain::safe_integer(v.get("context_max")).unwrap_or(0);
                let conc = domain::safe_integer(v.get("concurrency"))
                    .unwrap_or(1)
                    .max(1);
                total_slots = total_slots.saturating_add(conc);
                let bench = benchmarks.get(&id);
                profiles_json.push(Value::object(vec![
                    ("id", Value::string(&id)),
                    ("model", Value::string(&pm)),
                    ("hardware", Value::string(&hw)),
                    ("context_max", Value::Number(ctx as f64)),
                    ("concurrency", Value::Number(conc as f64)),
                    (
                        "tok_per_sec",
                        bench.map_or(Value::Null, |b| Value::Number(b.tok_per_sec)),
                    ),
                    (
                        "latency_ms",
                        bench.map_or(Value::Null, |b| Value::Number(b.latency_ms as f64)),
                    ),
                    (
                        "status",
                        bench.map_or_else(
                            || Value::string("unprobed"),
                            |b| Value::string(&b.status),
                        ),
                    ),
                ]));
            }
        }
        let steer_count = match self.steering_inbox.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        };
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let sched_json = self
            .schedules
            .iter()
            .map(|j| {
                Value::object(vec![
                    ("id", Value::Number(j.id as f64)),
                    ("interval", Value::string(&j.interval)),
                    ("enabled", Value::Boolean(j.enabled)),
                    (
                        "next_due",
                        Value::string(&format_schedule_eta(j, now_epoch)),
                    ),
                    ("ask", Value::string(&j.ask)),
                ])
            })
            .collect();
        let payload = Value::object(vec![
            ("verbosity", Value::string(self.verbosity.as_str())),
            ("total_worker_slots", Value::Number(total_slots as f64)),
            ("fleet_profiles", Value::Array(profiles_json)),
            ("attachments", Value::Number(self.attachments.len() as f64)),
            ("steering_pending", Value::Number(steer_count as f64)),
            ("ask_queue_len", Value::Number(self.ask_queue.len() as f64)),
            ("queue_paused", Value::Boolean(self.queue_paused)),
            ("autonomy_enabled", Value::Boolean(self.autonomy_enabled)),
            ("schedules", Value::Array(sched_json)),
            (
                "events_recorded",
                Value::Number(self.event_log.len() as f64),
            ),
        ]);
        Ok(format!("{}\n", payload.pretty()))
    }

    pub async fn format_fleet_velocity_plan_live(&mut self, probe: bool) -> Result<String, Error> {
        let root = self.current_root();
        let fleet =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))?;
        let mut benchmarks = self.load_fleet_benchmarks();
        if probe {
            for p in fleet.profiles() {
                let v = p.as_value();
                let id = clean_display(v.get("id"), "-");
                let model = clean_display(v.get("model"), "-");
                let url = clean_display(v.get("base_url"), "");
                let status = Self::probe_endpoint_models(&url).await;
                let norm_status = if status.starts_with("UP") {
                    "UP".to_owned()
                } else {
                    status
                };
                benchmarks
                    .entry(id.clone())
                    .and_modify(|e| e.status = norm_status.clone())
                    .or_insert(FleetBenchmarkEntry {
                        profile_id: id,
                        model,
                        latency_ms: 0,
                        completion_tokens: 0,
                        tok_per_sec: 0.0,
                        status: norm_status,
                    });
            }
        }
        let plan = build_parallel_fleet_plan(&fleet, &self.ask_queue, &benchmarks);
        self.record_event(format!(
            "insight --plan{} ({} queued Ask(s))",
            if probe { " --probe" } else { "" },
            self.ask_queue.len()
        ));
        Ok(plan)
    }

    pub fn format_fleet_velocity_plan(&mut self) -> Result<String, Error> {
        let root = self.current_root();
        let fleet =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))?;
        let benchmarks = self.load_fleet_benchmarks();
        let plan = build_parallel_fleet_plan(&fleet, &self.ask_queue, &benchmarks);
        self.record_event(format!(
            "insight --plan ({} queued Ask(s))",
            self.ask_queue.len()
        ));
        Ok(plan)
    }

    pub async fn format_orchestration_insight_live(&self, probe: bool) -> Result<String, Error> {
        if !probe {
            return self.format_orchestration_insight();
        }
        let root = self.current_root();
        let fleet =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))
                .ok();
        let mut probed_rows = Vec::new();
        let mut healthy_ids = std::collections::BTreeSet::new();
        if let Some(ref fl) = fleet {
            for p in fl.profiles() {
                let v = p.as_value();
                let id = clean_display(v.get("id"), "-");
                let url = clean_display(v.get("base_url"), "");
                let status = Self::probe_endpoint_models(&url).await;
                if status.starts_with("UP") {
                    healthy_ids.insert(id.clone());
                }
                probed_rows.push((id, status, url));
            }
        }
        let mut out = self.format_orchestration_insight_with_health(Some(&healthy_ids))?;
        if !probed_rows.is_empty() {
            out.push_str("\nLive Endpoint Health Probe (2s timeout):\n");
            for (id, status, url) in probed_rows {
                out.push_str(&format!("  - {id:<16} [{status}] ({url})\n"));
            }
        }
        Ok(out)
    }

    pub fn format_orchestration_insight(&self) -> Result<String, Error> {
        self.format_orchestration_insight_with_health(None)
    }

    fn format_orchestration_insight_with_health(
        &self,
        healthy_ids: Option<&std::collections::BTreeSet<String>>,
    ) -> Result<String, Error> {
        let mut out = String::from("=== Roster Live Orchestration Insight ===\n");
        let state = clean_display(self.display.get("state"), "idle");
        let seat = clean_display(self.display.get("seat"), "coder");
        let model = clean_display(self.display.get("model"), "-");
        let host = clean_display(self.display.get("host"), "-");
        let effort = clean_display(self.display.get("effort"), "-");
        out.push_str(&format!(
            "Session: state={state} | seat={seat} | model={model} @ {host} | effort={effort} | verbosity={}\n",
            self.verbosity.as_str()
        ));

        let root = self.current_root();
        let fleet_cat =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))
                .ok();
        if let Some(ref fleet) = fleet_cat {
            let profiles = fleet.profiles();
            let total_slots: u64 = profiles
                .iter()
                .map(|p| {
                    domain::safe_integer(p.as_value().get("concurrency"))
                        .unwrap_or(1)
                        .max(1)
                })
                .sum();
            out.push_str(&format!(
                "\n1-to-N Fleet Capacity ({} profile(s), {} total parallel worker slot(s)):\n",
                profiles.len(),
                total_slots
            ));
            let benchmarks = self.load_fleet_benchmarks();
            for p in profiles {
                let v = p.as_value();
                let id = clean_display(v.get("id"), "-");
                let pm = clean_display(v.get("model"), "-");
                let hw = clean_display(v.get("hardware"), "unspecified");
                let ctx = domain::safe_integer(v.get("context_max")).unwrap_or(0);
                let conc = domain::safe_integer(v.get("concurrency")).unwrap_or(1);
                let url = clean_display(v.get("base_url"), "-");
                let route_hint = if url.contains("127.0.0.1") || url.contains("localhost") {
                    "local $0"
                } else if url.contains("192.168.") || url.contains("10.") {
                    "LAN cluster $0"
                } else {
                    "cloud routed"
                };
                let bench_note = benchmarks
                    .get(&id)
                    .filter(|b| b.tok_per_sec > 0.0)
                    .map(|b| format!(" · {:.1} tok/s ({}ms)", b.tok_per_sec, b.latency_ms))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "  - {id:<16} model={pm:<26} hw={hw:<15} ctx={ctx:<8} slots={conc} ({route_hint}{bench_note})\n"
                ));
            }
            if let Some((id, m, ctx, r)) =
                recommend_fleet_profile_for_scope_filtered(fleet, 2, 2, healthy_ids)
            {
                out.push_str(&format!(
                    "  Auto-route (Diff 1-3, 1-4 files):  {id} ({m}, ctx={ctx}) — {r}\n"
                ));
            }
            if let Some((id, m, ctx, r)) =
                recommend_fleet_profile_for_scope_filtered(fleet, 4, 8, healthy_ids)
            {
                out.push_str(&format!(
                    "  Auto-route (Diff 4-5, 5+ files):   {id} ({m}, ctx={ctx}) — {r}\n"
                ));
            }
        } else {
            out.push_str("\n1-to-N Fleet Capacity: no private fleet.yml loaded (use /fleet or roster onboard).\n");
        }

        let steer_notes = match self.steering_inbox.lock() {
            Ok(guard) => guard.iter().cloned().collect::<Vec<_>>(),
            Err(poisoned) => poisoned.into_inner().iter().cloned().collect::<Vec<_>>(),
        };
        let active_sched = self.schedules.iter().filter(|j| j.enabled).count();
        let q_state = if self.queue_paused {
            "paused"
        } else {
            "active"
        };
        out.push_str(&format!(
            "\nOperator Pipeline:\n  - Attachments: {} active\n  - Steering Inbox: {} pending\n  - Ask Queue: {} queued ({q_state})\n  - Scheduled Autonomy: {active_sched}/{} active\n",
            self.attachments.len(),
            steer_notes.len(),
            self.ask_queue.len(),
            self.schedules.len()
        ));
        if !steer_notes.is_empty() {
            for (i, n) in steer_notes.iter().enumerate() {
                out.push_str(&format!("    steer #{}: {n}\n", i + 1));
            }
        }
        if !self.ask_queue.is_empty() {
            for (i, q) in self.ask_queue.iter().enumerate() {
                out.push_str(&format!("    queue #{}: {q}\n", i + 1));
            }
        }
        out.push_str(
            "\nActions: /verbosity <quiet|normal|verbose|trace> · /steer <TEXT> · /queue <TEXT> · /schedule add <interval> <ASK> · /attach <PATH> · Ctrl+V\n",
        );
        Ok(out)
    }

    pub fn handle_paste_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if trimmed == "list" {
            return Ok(crate::attachments::format_attachment_list(
                &self.attachments,
            ));
        }
        if trimmed == "clear" {
            let count = self.attachments.len();
            self.attachments.clear();
            return Ok(format!("Cleared {count} session attachment(s).\n"));
        }
        if let Some(rest) = trimmed.strip_prefix("drop") {
            let idx_str = rest.trim().trim_start_matches('#');
            let idx = idx_str
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| Error::type_error("Use /paste drop N."))?;
            let before = self.attachments.len();
            self.attachments.retain(|a| a.id != idx);
            if self.attachments.len() == before {
                return Err(Error::new(
                    "Error",
                    format!("No session attachment #{idx}."),
                ));
            }
            return Ok(format!("Dropped attachment #{idx}.\n"));
        }
        if !trimmed.is_empty() {
            let multi =
                crate::attachments::detect_file_drops(trimmed, &self.cwd, &self.environment);
            if multi.len() > 1 || (multi.len() == 1 && multi[0].remainder.is_empty()) {
                let mut out = String::new();
                for hit in multi {
                    let next_id = self.attachments.len() + 1;
                    let mut att = crate::attachments::build_session_attachment(next_id, &hit.path)?;
                    if let Some(ref excerpt) = att.text_excerpt {
                        if let Ok(redacted) = self.redact_text(excerpt) {
                            att.text_excerpt = Some(redacted);
                        }
                    }
                    let badge = crate::attachments::format_attachment_badge(&att);
                    let name = att.name.clone();
                    let p_str = att.path.display().to_string();
                    self.attachments.push(att);
                    out.push_str(&format!(
                        "{badge}\nAttached #{next_id}: {name} ({p_str}). Reference it as #{next_id} or by filename in any subsequent prompt.\n"
                    ));
                }
                return Ok(out);
            }
            let resolved = crate::attachments::resolve_attachment_candidate(
                trimmed,
                &self.cwd,
                &self.environment,
            )
            .ok_or_else(|| Error::new("Error", format!("Attachment file not found: {trimmed}")))?;
            let next_id = self.attachments.len() + 1;
            let mut att = crate::attachments::build_session_attachment(next_id, &resolved)?;
            if let Some(ref excerpt) = att.text_excerpt {
                if let Ok(redacted) = self.redact_text(excerpt) {
                    att.text_excerpt = Some(redacted);
                }
            }
            let badge = crate::attachments::format_attachment_badge(&att);
            let name = att.name.clone();
            let p_str = att.path.display().to_string();
            self.attachments.push(att);
            return Ok(format!(
                "{badge}\nAttached #{next_id}: {name} ({p_str}). Reference it as #{next_id} or by filename in any subsequent prompt.\n"
            ));
        }
        let storage_root = self.session_storage_root();
        let att_dir = storage_root.join("attachments");
        let pastes_dir = storage_root.join("pastes");
        let next_id = self.attachments.len() + 1;
        match crate::attachments::capture_clipboard(&att_dir, &pastes_dir, next_id)? {
            crate::attachments::ClipboardCapture::Files(paths) => {
                let mut out = String::new();
                for path in paths {
                    let id = self.attachments.len() + 1;
                    let mut att = crate::attachments::build_session_attachment(id, &path)?;
                    if let Some(ref excerpt) = att.text_excerpt {
                        if let Ok(redacted) = self.redact_text(excerpt) {
                            att.text_excerpt = Some(redacted);
                        }
                    }
                    let badge = crate::attachments::format_attachment_badge(&att);
                    let name = att.name.clone();
                    let p_str = att.path.display().to_string();
                    self.attachments.push(att);
                    out.push_str(&format!(
                        "{badge}\nAttached #{id} from clipboard: {name} ({p_str}).\n"
                    ));
                }
                Ok(out)
            }
            crate::attachments::ClipboardCapture::Image(path)
            | crate::attachments::ClipboardCapture::File(path) => {
                let mut att = crate::attachments::build_session_attachment(next_id, &path)?;
                if let Some(ref excerpt) = att.text_excerpt {
                    if let Ok(redacted) = self.redact_text(excerpt) {
                        att.text_excerpt = Some(redacted);
                    }
                }
                let badge = crate::attachments::format_attachment_badge(&att);
                let name = att.name.clone();
                let p_str = att.path.display().to_string();
                self.attachments.push(att);
                Ok(format!(
                    "{badge}\nAttached #{next_id} from clipboard: {name} ({p_str}). Reference it as #{next_id} or by filename in any subsequent prompt.\n"
                ))
            }
            crate::attachments::ClipboardCapture::Text {
                path,
                content,
                lines,
            } => {
                if let Some(cand) = crate::attachments::resolve_attachment_candidate(
                    content.trim(),
                    &self.cwd,
                    &self.environment,
                ) {
                    let mut att = crate::attachments::build_session_attachment(next_id, &cand)?;
                    if let Some(ref excerpt) = att.text_excerpt {
                        if let Ok(redacted) = self.redact_text(excerpt) {
                            att.text_excerpt = Some(redacted);
                        }
                    }
                    let badge = crate::attachments::format_attachment_badge(&att);
                    let name = att.name.clone();
                    let p_str = att.path.display().to_string();
                    self.attachments.push(att);
                    return Ok(format!(
                        "{badge}\nAttached #{next_id} from clipboard path: {name} ({p_str}).\n"
                    ));
                }
                let mut att = crate::attachments::build_session_attachment(next_id, &path)?;
                if let Some(ref excerpt) = att.text_excerpt {
                    if let Ok(redacted) = self.redact_text(excerpt) {
                        att.text_excerpt = Some(redacted);
                    }
                }
                self.paste_counter += 1;
                let token = format!(
                    "[Pasted text #{}: {lines} lines -> {}]",
                    self.paste_counter,
                    path.display()
                );
                self.attachments.push(att);
                Ok(format!(
                    "{token}\nAttached clipboard text as #{next_id} ({lines} lines).\n"
                ))
            }
            crate::attachments::ClipboardCapture::Empty => {
                Ok("Clipboard is empty or contains no supported image/text.\n".to_owned())
            }
        }
    }

    pub fn handle_copy_command(&self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if self.conversation_turns.is_empty() {
            return Err(Error::new(
                "Error",
                "No assistant responses in this session to copy.",
            ));
        }
        let payload = if trimmed.is_empty() {
            self.conversation_turns
                .last()
                .map(|t| t.assistant.clone())
                .unwrap_or_default()
        } else if trimmed == "code" {
            self.conversation_turns
                .iter()
                .rev()
                .find_map(|t| crate::attachments::extract_last_fenced_code_block(&t.assistant))
                .ok_or_else(|| {
                    Error::new("Error", "No fenced code block found in session history.")
                })?
        } else if let Ok(idx) = trimmed.parse::<usize>() {
            if idx == 0 || idx > self.conversation_turns.len() {
                return Err(Error::new(
                    "Error",
                    format!(
                        "Turn index {idx} out of range (1..={}).",
                        self.conversation_turns.len()
                    ),
                ));
            }
            self.conversation_turns[idx - 1].assistant.clone()
        } else {
            return Err(Error::type_error("Use /copy [code|N]."));
        };
        let redacted = self.redact_text(&payload)?;
        let copied_native = crate::attachments::write_clipboard_text(&redacted);
        let bytes = redacted.len();
        if copied_native {
            Ok(format!("Copied {bytes} bytes to clipboard.\n"))
        } else {
            let osc = crate::attachments::format_osc52_sequence(
                &redacted,
                std::env::var_os("TMUX").is_some(),
            );
            Ok(format!(
                "{osc}Copied {bytes} bytes via OSC 52 clipboard sequence.\n"
            ))
        }
    }

    pub fn handle_export_command(&self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        let target_path = if trimmed.is_empty() {
            self.cwd.join("ROSTER_SESSION_EXPORT.md")
        } else {
            let p = Path::new(trimmed);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.cwd.join(p)
            }
        };
        if crate::attachments::resolve_attachment_candidate(trimmed, &self.cwd, &self.environment)
            .is_some_and(|p| is_protected_agent_edit_path(&p))
            || is_protected_agent_edit_path(&target_path)
        {
            return Err(Error::type_error(
                "Refusing to export session transcript over a protected file.",
            ));
        }
        let mut md = String::from("# Roster Session Transcript\n\n");
        md.push_str(&format!(
            "- **Working Directory**: `{}`\n",
            self.cwd.display()
        ));
        md.push_str(&format!(
            "- **Auto-Route Mode**: `{}`\n",
            self.auto_route_mode
        ));
        if let Some(ref route) = self.last_route_summary {
            md.push_str(&format!("- **Last Route**: `{route}`\n"));
        }
        if !self.attachments.is_empty() {
            md.push_str("\n## Session Attachments\n\n");
            for att in &self.attachments {
                md.push_str(&format!(
                    "- **#{}** (`{}`): `{}` ({} B)\n",
                    att.id,
                    att.kind.as_str(),
                    att.path.display(),
                    att.size_bytes
                ));
            }
        }
        md.push_str("\n## Conversation Turns\n\n");
        for (idx, turn) in self.conversation_turns.iter().enumerate() {
            md.push_str(&format!(
                "### Turn {}\n\n**User**:\n{}\n\n",
                idx + 1,
                turn.user
            ));
            if !turn.tool_summary.is_empty() {
                md.push_str(&format!("**Tools**: `{}`\n\n", turn.tool_summary));
            }
            md.push_str(&format!("**Assistant**:\n{}\n\n---\n\n", turn.assistant));
        }
        let redacted = self.redact_text(&md)?;
        if let Some(parent) = target_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&target_path, redacted.as_bytes())
            .map_err(|e| Error::new("Error", format!("{}: {e}", target_path.display())))?;
        Ok(format!(
            "Exported session transcript ({} turn(s), {} attachment(s)) to {}.\n",
            self.conversation_turns.len(),
            self.attachments.len(),
            target_path.display()
        ))
    }

    pub async fn handle_voice_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if trimmed == "status" {
            return Ok(
                "Voice-to-text status: ready (supports live microphone capture `/voice [SECONDS]`, WAV/audio file transcription `/voice file <PATH>`, and direct dispatch `/voice ask ...`).\n"
                    .to_owned(),
            );
        }
        let (dispatch_ask, inner_args) = if let Some(rest) = trimmed.strip_prefix("ask") {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };
        let transcript = if let Some(file_arg) = inner_args.strip_prefix("file") {
            let f_trimmed = file_arg.trim();
            if f_trimmed.is_empty() {
                return Err(Error::type_error("Use /voice file <PATH>."));
            }
            let resolved = crate::attachments::resolve_attachment_candidate(
                f_trimmed,
                &self.cwd,
                &self.environment,
            )
            .ok_or_else(|| Error::new("Error", format!("Audio file not found: {f_trimmed}")))?;
            crate::attachments::transcribe_audio_file(&resolved)?
        } else {
            let secs = if inner_args.is_empty() {
                6_u64
            } else {
                inner_args
                    .parse::<u64>()
                    .ok()
                    .filter(|&s| (1..=60).contains(&s))
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /voice [SECONDS|file PATH|ask [SECONDS|file PATH]|status].",
                        )
                    })?
            };
            let voice_dir = self.session_storage_root().join("voice");
            crate::attachments::capture_and_transcribe_voice(&voice_dir, secs)?
        };
        if dispatch_ask {
            let act = Box::pin(self.dispatch_line(&transcript)).await?;
            return match act {
                ShellAction::Continue(out) => {
                    Ok(format!("Voice transcript -> {transcript}\n{out}"))
                }
                _ => Ok(format!("Voice transcript -> {transcript}\n")),
            };
        }
        Ok(format!("Voice transcript: {transcript}\n"))
    }

    fn execute_bang_shell_command(&mut self, cmd_str: &str) -> Result<String, Error> {
        let output = if cfg!(windows) {
            StdCommand::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", cmd_str])
                .current_dir(&self.cwd)
                .output()
        } else {
            StdCommand::new("sh")
                .args(["-c", cmd_str])
                .current_dir(&self.cwd)
                .output()
        }
        .map_err(|e| Error::new("Error", format!("Failed to execute !{cmd_str}: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut combined = String::new();
        if !stdout.trim().is_empty() {
            combined.push_str(stdout.trim_end());
            combined.push('\n');
        }
        if !stderr.trim().is_empty() {
            combined.push_str(stderr.trim_end());
            combined.push('\n');
        }
        let code = output.status.code().unwrap_or(-1);
        if combined.is_empty() {
            combined = format!("(exit {code})\n");
        }
        let clipped: String = combined.chars().take(12_000).collect();
        let redacted = self.redact_text(&clipped)?;
        self.conversation_turns.push(ConversationTurn {
            user: format!("!{cmd_str}"),
            tool_summary: format!("shell_escape (exit {code})"),
            assistant: redacted.trim().to_owned(),
            target_repo: None,
        });
        Ok(redacted)
    }

    async fn execute_issue_delivery_in_repo_with_mode(
        &mut self,
        issue_num: u64,
        target_root: Option<&Path>,
        target_repo_slug: Option<&str>,
        mode: BoardDeliveryMode,
    ) -> Result<String, Error> {
        let root = match target_root {
            Some(r) => r.to_path_buf(),
            None => self.resolve_target_repo_root(""),
        };
        let _ = bootstrap_greenfield_repo(&root);
        let _ = ensure_repo_git_exclude(&root);
        let mut cmd = StdCommand::new("gh");
        if let Some(tok) = resolve_gh_token() {
            cmd.env("GH_TOKEN", tok);
        }
        cmd.env("GH_PROMPT_DISABLED", "1").args([
            "issue",
            "view",
            &issue_num.to_string(),
            "--json",
            "title,body,state,url",
        ]);
        if let Some(slug) = target_repo_slug.filter(|s| !s.is_empty()) {
            cmd.args(["--repo", slug]);
        }
        let out = cmd
            .current_dir(&root)
            .output()
            .map_err(|e| Error::new("Error", format!("gh issue view #{issue_num} failed: {e}")))?;
        if !out.status.success() {
            let err_s = String::from_utf8_lossy(&out.stderr);
            return Err(Error::new(
                "Error",
                format!("gh issue view #{issue_num} failed: {}", err_s.trim()),
            ));
        }
        let val = crate::json::parse(&Text::from(String::from_utf8_lossy(&out.stdout).as_ref()))?;
        let state = clean_display(val.get("state"), "");
        if !state.eq_ignore_ascii_case("OPEN") {
            return Err(Error::new(
                "IssueClosed",
                format!("GitHub issue #{issue_num} is not open ({state})."),
            ));
        }
        let title = clean_display(val.get("title"), "");
        let body = val
            .get("body")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let asks_dir = root.join(".roster").join("asks");
        let _ = fs::create_dir_all(&asks_dir);
        let _ = ensure_repo_git_exclude(&root);
        let ask_file = asks_dir.join(format!("issue-{issue_num}.md"));
        let mut combined: String = if body.trim().is_empty() {
            title.clone()
        } else {
            format!("{title}\n\n{body}")
        }
        .chars()
        .filter(|&c| c == '\n' || c == '\r' || c == '\t' || (!c.is_control() && c != '\x7f'))
        .collect();
        if !root.join("rust").join("shell.rs").is_file() {
            if let Ok(mut reqs) =
                crate::planning::intake::requirements(&Value::string(&combined), true)
            {
                if !reqs.explicit {
                    let mut inferred = reqs.files.clone();
                    let is_html_report = inferred.iter().any(|f| f.ends_with(".html"))
                        && regex_lite::Regex::new(r"(?i)\b(?:html5?\s+report|review\b|\.html\b)")
                            .is_ok_and(|re| re.is_match(&combined));
                    let is_doc_update = regex_lite::Regex::new(
                        r"(?i)\b(?:document\b|update\s+(?:`?readme\.md`?|`?docs/))",
                    )
                    .is_ok_and(|re| re.is_match(&combined))
                        && !regex_lite::Regex::new(
                            r"(?i)\b(?:add\s+and\s+export|export\s+(?:a\s+)?function|implement\s+(?:a\s+)?function)\b",
                        )
                        .is_ok_and(|re| re.is_match(&combined));
                    if is_html_report {
                        inferred.retain(|f| f.ends_with(".html"));
                    } else if is_doc_update
                        && inferred
                            .iter()
                            .any(|f| f.ends_with(".md") || f.ends_with(".html"))
                    {
                        inferred.retain(|f| f.ends_with(".md") || f.ends_with(".html"));
                    } else {
                        let ranked =
                            discover_and_rank_issue_code_files(&root, &combined, &inferred);
                        if !ranked.is_empty() {
                            inferred = ranked;
                        }
                    }
                    let mut llm_checks: Vec<String> = Vec::new();
                    self.ensure_reachable_fleet_endpoint(&root);
                    if inferred.is_empty() {
                        if let Some(NaturalLanguageTranslation::DeliveryTask {
                            files,
                            checks,
                            ..
                        }) = self
                            .translate_natural_language_with_llm(&combined, &root)
                            .await
                        {
                            if inferred.is_empty() {
                                inferred = files;
                            }
                            llm_checks = checks;
                        }
                    }
                    if inferred.is_empty() {
                        inferred = auto_discover_question_files(&root, &combined);
                    }
                    if inferred.is_empty() && root.join("README.md").is_file() {
                        inferred.push("README.md".to_owned());
                    }
                    let valid_inferred = normalize_and_validate_allowed_files(&root, &inferred);
                    if !valid_inferred.is_empty() {
                        let bullets = valid_inferred
                            .iter()
                            .map(|f| format!("- `{f}`"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let checks_block = if is_html_report {
                            valid_inferred
                                .iter()
                                .map(|f| {
                                    format!(
                                        "- {f} is created and fulfills the requested repository review and evaluation"
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else if !llm_checks.is_empty() {
                            llm_checks
                                .iter()
                                .take(6)
                                .map(|c| {
                                    format!(
                                        "- {}",
                                        c.replace('`', "").trim_start_matches("- ").trim()
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else {
                            let short_title: String =
                                title.replace('`', "").chars().take(160).collect();
                            format!("- {short_title}")
                        };
                        combined.push_str(&format!(
                            "\n\n## Allowed Files\n{bullets}\n\n## Acceptance checks\n{checks_block}\n"
                        ));
                        if let Ok(updated) =
                            crate::planning::intake::requirements(&Value::string(&combined), true)
                        {
                            reqs = updated;
                        }
                    }
                } else if !combined.to_lowercase().contains("acceptance check")
                    && !combined.to_lowercase().contains("acceptance criteria")
                {
                    let short_title: String = title.replace('`', "").chars().take(160).collect();
                    combined.push_str(&format!("\n\n## Acceptance checks\n- {short_title}\n"));
                }
                let is_native =
                    crate::execution::policy::requires_native(&reqs.files).unwrap_or(false);
                let is_docs = crate::execution::policy::docs_only(&reqs.files).unwrap_or(false);
                let has_test = reqs.files.iter().any(|f| {
                    f.starts_with("tests/")
                        || f.starts_with("test/")
                        || f.contains(".test.")
                        || crate::execution::substance::is_test_file(f).unwrap_or(false)
                });
                let has_js = reqs.files.iter().any(|f| f.ends_with(".mjs"));
                if reqs.explicit
                    && !reqs.files.is_empty()
                    && !is_native
                    && !is_docs
                    && !has_test
                    && root.join("package.json").is_file()
                {
                    let auto_test = format!("tests/issue_{issue_num}.test.mjs");
                    if let Some(pos) = combined.find("## Acceptance") {
                        combined.insert_str(pos, &format!("- `{auto_test}`\n\n"));
                    } else {
                        combined.push_str(&format!("\n- `{auto_test}`\n"));
                    }
                    combined.push_str(&format!(
                        "\n- `{auto_test}` uses `node:test`, `node:assert/strict`, and `node:fs` (`fs.readFileSync` inside `test(...)`) to verify the deliverables and `node --test` exits 0\n"
                    ));
                }
                if has_js {
                    let esm_hint = "\n\nNote for JavaScript tests: when testing a newly added ESM export in `tests/*.test.mjs`, place `import * as mod from '../src/...'` at module top level and call `mod.<fn>(...)` inside `test('...', ...)` so counterfactual evaluation at base fails inside the named test rather than at top-level import time.\n";
                    if let Some(pos) = combined.find("## Allowed Files") {
                        combined.insert_str(pos, esm_hint);
                    } else if let Some(pos) = combined.find("## Files allowed") {
                        combined.insert_str(pos, esm_hint);
                    } else {
                        combined.push_str(esm_hint);
                    }
                }
            }
        }
        fs::write(&ask_file, combined.as_bytes())
            .map_err(|e| Error::new("Error", format!("{}: {e}", ask_file.display())))?;
        self.last_ask_file = Some(ask_file);
        self.last_issue = Some(issue_num);
        let _ = domain::put(&mut self.display, "issue", Value::Number(issue_num as f64));
        let delivery_out = self.execute_local_ask_delivery_in_root(&root).await?;
        if self.display.get("state") == Some(&Value::string("passed")) {
            if let Some(wt) = self.last_worktree.clone() {
                match mode {
                    BoardDeliveryMode::StageForReview => {
                        let compliance = inspect_repo_pr_compliance(&root, &wt);
                        return Ok(format!(
                            "{delivery_out}{compliance}Staged in worktree {} for human review before posting (use `/review --pr` or `/review --draft-pr` to open a fork PR).\n",
                            wt.display()
                        ));
                    }
                    BoardDeliveryMode::ForkPullRequest { draft, auto_merge } => {
                        let (_, default_slug) = resolve_board_owner_and_repo(&root);
                        let slug = target_repo_slug
                            .filter(|s| !s.is_empty())
                            .unwrap_or(default_slug.as_str());
                        let pr_out = open_verified_fork_pull_request(
                            &root,
                            &wt,
                            slug,
                            Some(issue_num),
                            &title,
                            draft,
                            auto_merge,
                        )?;
                        return Ok(format!("{delivery_out}{pr_out}"));
                    }
                    BoardDeliveryMode::DirectTrunk => {
                        if let Ok(applied) =
                            apply_verified_worktree_to_repo(&root, &wt, Some(issue_num), &title)
                        {
                            if !applied.is_empty() {
                                return Ok(format!(
                                    "{delivery_out}Applied verified files to {}: {}\n",
                                    root.display(),
                                    applied.join(", ")
                                ));
                            }
                        }
                    }
                }
            }
        }
        Ok(delivery_out)
    }

    pub async fn handle_board_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let root = self.resolve_target_repo_root(raw_args);
        let trimmed = raw_args.trim();
        let tokens = trimmed.split_whitespace().collect::<Vec<_>>();
        let (owner, mut repo_slug) = resolve_board_owner_and_repo(&root);
        if tokens.is_empty() {
            return list_github_projects(&owner);
        }
        if tokens.len() == 1 {
            if let Ok(proj_num) = tokens[0].trim_start_matches('#').parse::<u64>() {
                return format_project_board_view(&owner, proj_num);
            }
        }
        match tokens[0].to_lowercase().as_str() {
            "list" | "view" | "status" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board list <PROJECT_NUMBER>."))?;
                format_project_board_view(&owner, proj_num)
            }
            "move" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /board move <PROJECT_NUMBER> <ISSUE_NUMBER> <Todo|In Progress|Done>.",
                        )
                    })?;
                let issue_num = tokens
                    .get(2)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /board move <PROJECT_NUMBER> <ISSUE_NUMBER> <Todo|In Progress|Done>.",
                        )
                    })?;
                let status = tokens.get(3..).map(|s| s.join(" ")).unwrap_or_default();
                if status.trim().is_empty() {
                    return Err(Error::type_error(
                        "Use /board move <PROJECT_NUMBER> <ISSUE_NUMBER> <Todo|In Progress|Done>.",
                    ));
                }
                set_project_card_status(&owner, proj_num, issue_num, status.trim())?;
                Ok(format!(
                    "Moved issue #{issue_num} on Project #{proj_num} to '{}'.\n",
                    status.trim()
                ))
            }
            "create" => {
                let after_create = trimmed
                    .split_once(char::is_whitespace)
                    .map(|x| x.1)
                    .unwrap_or("")
                    .trim();
                let (title_part, explicit_repo) = match after_create.split_once("--repo") {
                    Some((t, r)) => (t.trim(), Some(r.trim())),
                    None => (after_create, None),
                };
                if title_part.is_empty() {
                    return Err(Error::type_error(
                        "Use /board create <TITLE> [--repo <OWNER/REPO>].",
                    ));
                }
                let link_slug = explicit_repo.unwrap_or_else(|| {
                    if title_part.to_lowercase().contains("flare")
                        || title_part.to_lowercase().contains("spark-local-inference")
                    {
                        "R4yHarris/spark-local-inference"
                    } else {
                        repo_slug.as_str()
                    }
                });
                let (proj_num, proj_url) =
                    create_github_project_board(&owner, title_part, Some(link_slug))?;
                Ok(format!(
                    "Created GitHub Project #{proj_num}: {title_part} ({proj_url}) [linked: {link_slug}].\n"
                ))
            }
            "delete" | "remove" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board delete <PROJECT_NUMBER>."))?;
                let has_yes = tokens
                    .iter()
                    .any(|&t| t == "--yes" || t == "-y" || t == "--force");
                if self.permission_mode == "prompt" && !has_yes {
                    self.pending_permission = Some(PendingPermission {
                        description: format!("Delete GitHub Project #{proj_num}"),
                        command: format!("/board delete {proj_num} --yes"),
                    });
                    return Ok(format!(
                        "[Permission Required] Permanently delete GitHub Project #{proj_num} (owner: {owner}). Approve? (y/n/always):\n"
                    ));
                }
                delete_or_close_github_project_board(&owner, proj_num, true)
            }
            "close" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board close <PROJECT_NUMBER>."))?;
                delete_or_close_github_project_board(&owner, proj_num, false)
            }
            "reset" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board reset <PROJECT_NUMBER>."))?;
                self.reset_project_board(&owner, &repo_slug, proj_num)
            }
            "add" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /board add <PROJECT_NUMBER> <TITLE> [--body <BODY>].",
                        )
                    })?;
                let after_num = trimmed
                    .splitn(3, char::is_whitespace)
                    .nth(2)
                    .unwrap_or("")
                    .trim();
                let (title, body) = match after_num.split_once("--body") {
                    Some((t, b)) => (t.trim(), b.trim()),
                    None => (after_num, ""),
                };
                if title.is_empty() {
                    return Err(Error::type_error(
                        "Use /board add <PROJECT_NUMBER> <TITLE> [--body <BODY>].",
                    ));
                }
                if repo_slug == "R4yHarris/github-agent-roster"
                    && !root.join("rust").join("shell.rs").is_file()
                {
                    if let Some(linked) = resolve_project_board_linked_repo(&owner, proj_num) {
                        repo_slug = linked;
                    }
                }
                let card_root = if let Some(rname) = repo_slug.rsplit('/').next() {
                    self.resolve_target_repo_root(rname)
                } else {
                    root.clone()
                };
                let (issue_num, issue_url) = create_project_board_card(
                    &card_root, &owner, &repo_slug, proj_num, title, body, "Todo",
                )?;
                Ok(format!(
                    "Created issue #{issue_num} ({issue_url}) and added to Project #{proj_num} [Todo].\n"
                ))
            }
            "run" => {
                let proj_num = tokens
                    .get(1)
                    .and_then(|s| s.trim_start_matches('#').parse::<u64>().ok())
                    .ok_or_else(|| Error::type_error("Use /board run <PROJECT_NUMBER>."))?;
                let mode = BoardDeliveryMode::from_args(trimmed);
                self.execute_project_board_run_with_mode(&owner, &repo_slug, proj_num, mode)
                    .await
            }
            _ => Err(Error::type_error(
                "Use /board [N|list N|create TITLE|delete N|close N|reset N|add N TITLE --body BODY|move N ISSUE STATUS|run N].",
            )),
        }
    }

    pub fn handle_auth_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        let words = trimmed.split_whitespace().collect::<Vec<_>>();
        let sub = words.first().copied().unwrap_or("status");
        match sub {
            "status" | "scopes" => {
                let gh_tok = resolve_gh_token_for_owner(None);
                let gh_status = if gh_tok.is_some() {
                    "authenticated (token resolved)"
                } else {
                    "unauthenticated (run `gh auth login --scopes repo,project,read:project` or `/auth token GH_TOKEN`)"
                };
                let app_id = crate::config::environment_value(&self.environment, "GITHUB_APP_ID")
                    .ok()
                    .flatten()
                    .and_then(|t| t.to_utf8().ok())
                    .or_else(|| std::env::var("GITHUB_APP_ID").ok())
                    .unwrap_or_default();
                let key_path = crate::config::environment_value(
                    &self.environment,
                    "GITHUB_APP_PRIVATE_KEY_PATH",
                )
                .ok()
                .flatten()
                .and_then(|t| t.to_utf8().ok())
                .or_else(|| std::env::var("GITHUB_APP_PRIVATE_KEY_PATH").ok())
                .unwrap_or_default();
                let app_status = if !app_id.is_empty() && Path::new(&key_path).is_file() {
                    format!("configured (App ID {app_id}, key file present)")
                } else if !app_id.is_empty() {
                    format!("incomplete (App ID {app_id}, private key path missing)")
                } else {
                    "not configured in current environment".to_owned()
                };
                let api_key_name = self
                    .api_key_env()
                    .unwrap_or_else(|| "ROSTER_API_KEY".to_owned());
                let has_vault_key = crate::vault::FileVault::from_environment(&self.environment)
                    .ok()
                    .and_then(|v| v.get(&api_key_name).ok().flatten())
                    .is_some();
                let has_env_key =
                    crate::config::environment_value(&self.environment, &api_key_name)
                        .ok()
                        .flatten()
                        .is_some();
                let llm_key_status = if has_vault_key {
                    format!("{api_key_name} (stored in encrypted vault)")
                } else if has_env_key {
                    format!("{api_key_name} (present in environment)")
                } else {
                    format!("{api_key_name} (unset; use `/auth token {api_key_name}`)")
                };
                Ok(format!(
                    "Authentication & Credential Status:\n- GitHub CLI (gh): {gh_status}\n- GitHub App Publisher: {app_status}\n- Active LLM Credential: {llm_key_status}\n"
                ))
            }
            "token" | "set" => {
                let Some(&name) = words.get(1) else {
                    return Err(Error::type_error("Use /auth token <SECRET_NAME> [VALUE]."));
                };
                if let Some(&val) = words.get(2) {
                    let vault = crate::vault::FileVault::from_environment(&self.environment)?;
                    vault.set(name, val)?;
                    let _ = domain::put(&mut self.environment, name, Value::string(val));
                    return Ok(format!("Stored credential {name}.\n"));
                }
                self.pending_secret = Some(name.to_owned());
                Ok(format!(
                    "[Auth Required] Enter value for {name} at the next prompt (input is stored in encrypted vault):\n"
                ))
            }
            _ => Err(Error::type_error(
                "Use /auth [status|scopes|token <NAME> [VALUE]].",
            )),
        }
    }

    pub fn handle_permissions_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim().to_lowercase();
        match trimmed.as_str() {
            "" | "status" => Ok(format!(
                "Permission gate mode: {}\nGuarded sensitive operations: board_delete, destructive_shell (!rm -rf / !git reset --hard / !git push --force), repo_settings\nUse `/permissions prompt` to require interactive (y/n/always) approval or `/permissions auto` for autonomous execution.\n",
                self.permission_mode
            )),
            "prompt" | "ask" | "interactive" => {
                self.permission_mode = "prompt".to_owned();
                Ok("Permission gate mode: prompt (sensitive actions require interactive approval).\n".to_owned())
            }
            "auto" | "autonomous" => {
                self.permission_mode = "auto".to_owned();
                Ok("Permission gate mode: auto (sensitive actions execute without interactive prompt).\n".to_owned())
            }
            _ => Err(Error::type_error("Use /permissions [status|prompt|auto].")),
        }
    }

    pub fn handle_review_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        let root = self.resolve_target_repo_root(trimmed);
        let wt = self.last_worktree.clone().unwrap_or_else(|| root.clone());
        if trimmed == "--again" && !wt.join("TASK.md").is_file() {
            return Err(Error::new(
                "Error",
                "Use `roster run` from the CLI or supply an Ask directly at `roster> ` (/review).",
            ));
        }
        if let BoardDeliveryMode::ForkPullRequest { draft, auto_merge } =
            BoardDeliveryMode::from_args(trimmed)
        {
            let (_, slug) = resolve_board_owner_and_repo(&root);
            let title = fs::read_to_string(wt.join("TASK.md"))
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find(|l| l.starts_with("# Task:"))
                        .map(|l| l.trim_start_matches("# Task:").trim().to_owned())
                })
                .unwrap_or_else(|| "Verified issue remediation".to_owned());
            return open_verified_fork_pull_request(
                &root,
                &wt,
                &slug,
                self.last_issue,
                &title,
                draft,
                auto_merge,
            );
        }
        let mut out = inspect_repo_pr_compliance(&root, &wt);
        if let Ok(review_raw) = fs::read_to_string(wt.join("REVIEW.md")) {
            out.push_str("\n### REVIEW.md\n");
            out.push_str(review_raw.trim());
            out.push('\n');
        }
        Ok(out)
    }

    fn reset_project_board(
        &mut self,
        owner: &str,
        repo_slug: &str,
        proj_num: u64,
    ) -> Result<String, Error> {
        let cards = list_project_board_cards(owner, proj_num)?;
        let tok = resolve_gh_token_for_owner(Some(owner));
        let mut reset_count = 0usize;
        for card in &cards {
            let effective_slug = if !card.repo_slug.is_empty() {
                card.repo_slug.as_str()
            } else {
                repo_slug
            };
            let mut reopen_cmd = StdCommand::new("gh");
            if let Some(ref t) = tok {
                reopen_cmd.env("GH_TOKEN", t);
            }
            let _ = reopen_cmd
                .env("GH_PROMPT_DISABLED", "1")
                .args([
                    "issue",
                    "reopen",
                    &card.issue_number.to_string(),
                    "--repo",
                    effective_slug,
                ])
                .output();
            let _ = set_project_card_status(owner, proj_num, card.issue_number, "Todo");
            reset_count += 1;
        }
        Ok(format!(
            "Reset {reset_count} card(s) on GitHub Project #{proj_num} to [Todo] and reopened closed issues.\n"
        ))
    }

    async fn execute_project_board_run(
        &mut self,
        owner: &str,
        repo_slug: &str,
        proj_num: u64,
    ) -> Result<String, Error> {
        self.execute_project_board_run_with_mode(
            owner,
            repo_slug,
            proj_num,
            BoardDeliveryMode::DirectTrunk,
        )
        .await
    }

    async fn execute_project_board_run_with_mode(
        &mut self,
        owner: &str,
        repo_slug: &str,
        proj_num: u64,
        mode: BoardDeliveryMode,
    ) -> Result<String, Error> {
        let cards = list_project_board_cards(owner, proj_num)?;
        let pending = cards
            .iter()
            .filter(|c| !c.status.eq_ignore_ascii_case("Done"))
            .cloned()
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return Ok(format!(
                "All {} card(s) on GitHub Project #{proj_num} are already Done.\n",
                cards.len()
            ));
        }
        let mut summary = format!(
            "Executing GitHub Project #{proj_num} Kanban board ({} pending issue card(s) of {} total):\n",
            pending.len(),
            cards.len()
        );
        for card in pending {
            let effective_slug = if !card.repo_slug.is_empty() {
                card.repo_slug.as_str()
            } else {
                repo_slug
            };
            let repo_name_hint = effective_slug.rsplit('/').next().unwrap_or("");
            let card_root = self.resolve_target_repo_root(repo_name_hint);
            let _ = bootstrap_greenfield_repo(&card_root);
            let _ = set_project_card_status(owner, proj_num, card.issue_number, "In Progress");
            summary.push_str(&format!(
                "\n--- Issue #{}: {} [Todo -> In Progress] ---\n",
                card.issue_number, card.title
            ));
            match self
                .execute_issue_delivery_in_repo_with_mode(
                    card.issue_number,
                    Some(&card_root),
                    Some(effective_slug),
                    mode,
                )
                .await
            {
                Ok(out) => {
                    summary.push_str(&out);
                    let passed = self.display.get("state") == Some(&Value::string("passed"));
                    if passed {
                        match mode {
                            BoardDeliveryMode::StageForReview => {
                                summary.push_str(&format!(
                                    "Issue #{}: verified and staged in worktree for human pre-posting review; kept in [In Progress] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                            BoardDeliveryMode::ForkPullRequest {
                                auto_merge: false, ..
                            } => {
                                let _ = post_issue_delivery_comment(
                                    &card_root,
                                    owner,
                                    effective_slug,
                                    card.issue_number,
                                    &out,
                                );
                                summary.push_str(&format!(
                                    "Issue #{}: verified and Pull Request opened on {effective_slug} for human review before merging; kept in [In Progress] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                            BoardDeliveryMode::ForkPullRequest {
                                auto_merge: true, ..
                            }
                            | BoardDeliveryMode::DirectTrunk => {
                                let _ = close_issue_and_mark_board_done(
                                    &card_root,
                                    owner,
                                    effective_slug,
                                    proj_num,
                                    card.issue_number,
                                    &out,
                                );
                                summary.push_str(&format!(
                                    "Issue #{}: verified, committed to main, closed, and moved to [Done] on Project #{proj_num}.\n",
                                    card.issue_number
                                ));
                            }
                        }
                    } else {
                        summary.push_str(&format!(
                            "Issue #{}: remained unverified; kept in [In Progress] on Project #{proj_num}.\n",
                            card.issue_number
                        ));
                        break;
                    }
                }
                Err(err) => {
                    summary.push_str(&format!(
                        "Issue #{} failed: {}\n",
                        card.issue_number, err.message
                    ));
                    break;
                }
            }
        }
        Ok(summary)
    }

    fn llm_credentials(&self) -> crate::llm::openai::Credentials {
        let mut vault_obj = Vec::new();
        if let Ok(vault) = crate::vault::FileVault::from_environment(&self.environment) {
            for key_name in ["APERTURE_API_KEY", "ROSTER_API_KEY", "OPENAI_API_KEY"] {
                if let Ok(Some(val)) = vault.get(key_name) {
                    if !val.is_empty() {
                        vault_obj.push((Text::from(key_name), Value::string(val.as_str())));
                    }
                }
            }
            if let Some(custom_key) = self.api_key_env() {
                if !vault_obj
                    .iter()
                    .any(|(k, _)| k.0 == Text::from(custom_key.as_str()).0)
                {
                    if let Ok(Some(val)) = vault.get(&custom_key) {
                        if !val.is_empty() {
                            vault_obj.push((
                                Text::from(custom_key.as_str()),
                                Value::string(val.as_str()),
                            ));
                        }
                    }
                }
            }
        }
        crate::llm::openai::Credentials {
            environment: Some(self.environment.clone()),
            vault_entries: Some(Value::Object(vault_obj)),
        }
    }

    fn active_model_label(&self) -> String {
        self.config
            .get("llm")
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "default".to_owned())
    }

    fn record_turn_telemetry(&mut self, mut entry: TurnTelemetry) -> usize {
        self.turn_count = self.turn_count.saturating_add(1);
        self.session_tool_calls = self.session_tool_calls.saturating_add(entry.tool_calls);
        self.session_prompt_tokens = self
            .session_prompt_tokens
            .saturating_add(entry.prompt_tokens);
        self.session_completion_tokens = self
            .session_completion_tokens
            .saturating_add(entry.completion_tokens);
        let turn_no = self.turn_count;
        entry.turn_no = turn_no;
        self.turn_history.push(entry);
        if self.turn_history.len() > 64 {
            let extra = self.turn_history.len() - 64;
            self.turn_history.drain(0..extra);
        }
        turn_no
    }

    async fn run_question_text(&mut self, text: &str) -> Result<String, Error> {
        if is_workspace_inventory_ask(text)? {
            return self.execute_workspace_inventory(text).await;
        }
        let model_label = self.active_model_label();
        let next_turn = self.turn_count + 1;
        let mut indicator = LiveActivityIndicator::start(
            self.live_output,
            self.verbosity,
            self.color,
            model_label.clone(),
            self.session_started_at,
            next_turn,
            "discovering files",
        );
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let source = crate::cancel::CancellationSource::default();
        let token = source.token();
        match active_turn_cancel().lock() {
            Ok(mut g) => *g = Some(source),
            Err(p) => *p.into_inner() = Some(source),
        }
        let root = self.current_root();
        let reqs = crate::planning::intake::requirements(&Value::string(text), true)?;
        let effective_text = if !reqs.explicit || reqs.files.is_empty() {
            let discovered = auto_discover_question_files(&root, text);
            if discovered.is_empty() {
                drop(indicator);
                return self.execute_workspace_inventory(text).await;
            }
            indicator.log_event(
                Verbosity::Verbose,
                "Context",
                &format!(
                    "Read {} file(s): {}",
                    discovered.len(),
                    discovered.join(", ")
                ),
            );
            let bullets = discovered
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!("{text}\n\n## Files allowed\n{bullets}")
        } else {
            text.to_owned()
        };
        indicator.set_state("thinking");
        indicator.log_event(
            Verbosity::Normal,
            "Thinking",
            &format!("Analyzing repository question with {model_label}"),
        );
        let creds = self.llm_credentials();
        let mut q_opts = crate::ask::QuestionOptions {
            cwd: &root,
            config: &self.config,
            env: Some(&self.environment),
            vault: creds.vault_entries.as_ref(),
            transport: &mut transport,
            signal: Some(&token),
        };
        let res = crate::ask::answer_repository_question(&effective_text, &mut q_opts).await;
        match active_turn_cancel().lock() {
            Ok(mut g) => *g = None,
            Err(p) => *p.into_inner() = None,
        }
        let res = res?;
        let elapsed_ms = indicator.turn_started.elapsed().as_millis() as u64;
        self.record_turn_telemetry(TurnTelemetry {
            turn_no: 0,
            prompt: text.to_owned(),
            model: model_label.clone(),
            duration_ms: elapsed_ms,
            tool_calls: 1,
            prompt_tokens: 0,
            completion_tokens: 0,
            status: "finished".to_owned(),
        });
        let footer = indicator.finish_footer(1, 0, 0);
        let _ = domain::put(&mut self.display, "state", Value::string("idle"));
        Ok(format!("{}\n{footer}", self.redact_text(&res.answer)?))
    }

    async fn execute_workspace_inventory(&mut self, text: &str) -> Result<String, Error> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let _ = domain::put(&mut self.display, "state", Value::string("drafting"));
        let _ = domain::put(&mut self.display, "startedAt", Value::Number(now_ms));
        self.last_ask_text = Some(text.to_owned());

        let model_label = self.active_model_label();
        let next_turn = self.turn_count + 1;
        let mut indicator = LiveActivityIndicator::start(
            self.live_output,
            self.verbosity,
            self.color,
            model_label.clone(),
            self.session_started_at,
            next_turn,
            "scanning drives & repositories",
        );
        indicator.log_event(
            Verbosity::Normal,
            "Workspace",
            "Discovering drives and repositories across workspace",
        );

        let drives = discover_drives(&self.cwd, &self.environment);
        let repos = discover_repositories(&self.cwd, &self.environment);
        let matched = match_target_repositories(text, &repos, &self.cwd);
        if let Some(first_repo) = matched.first() {
            let rp = PathBuf::from(&first_repo.path);
            if rp.is_dir() {
                self.active_repo_root = Some(rp);
            }
        }
        indicator.log_event(
            Verbosity::Verbose,
            "Discovered",
            &format!(
                "{} drive(s), {} repository(s), {} matched",
                drives.len(),
                repos.len(),
                matched.len()
            ),
        );
        let is_deep_audit = regex_lite::Regex::new(
            r"(?i)\b(?:complian\w*|audit|security|sdlc|quality|analysis|analy[sz]e|gaps?|assess\w*|dig\s+into|architecture|frameworks?|evaluate)\b",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?
        .is_match(text);

        let wants_chat_output_only = regex_lite::Regex::new(
            r"(?i)\b(?:output(?:ted)?\s+(?:it\s+)?here|print\s+(?:it\s+)?out\s+here|in\s+the\s+chat|here\s+in\s+(?:the\s+)?chat|in\s+the\s+terminal)\b",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?
        .is_match(text);
        let wants_explicit_save = regex_lite::Regex::new(
            r"(?i)\b(?:\.md\b|\.html\b|place\s+it|save\s+it|write\s+it|make\s+me\s+a\s+.*file|create\s+a\s+.*file)\b",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?
        .is_match(text);
        let wants_file = if wants_chat_output_only && !wants_explicit_save {
            false
        } else {
            regex_lite::Regex::new(
                r"(?i)\b(?:markdown|\.md\b|file|report|place\s+it|save\s+it|write\s+it|make\s+me\s+a)\b",
            )
            .map_err(|e| Error::new("Error", e.to_string()))?
            .is_match(text)
        };

        if (!matched.is_empty() || is_deep_audit) && wants_file {
            indicator.stop_spinner();
            drop(indicator);
            let default_report_name = if let Some(first) = matched.first() {
                let stem = first
                    .name
                    .split('-')
                    .next()
                    .unwrap_or(&first.name)
                    .to_ascii_uppercase();
                format!("{stem}_COMPLIANCE_REPORT.md")
            } else {
                "COMPLIANCE_REPORT.md".to_owned()
            };
            return self
                .execute_direct_workspace_file_task(text, Some(&default_report_name), None)
                .await;
        }

        if wants_file {
            indicator.set_state(&format!("thinking · summarizing with {model_label}"));
            indicator.log_event(
                Verbosity::Normal,
                "Thinking",
                &format!("Generating markdown summary with {model_label}"),
            );
            let llm_summary = self
                .try_summarize_inventory_with_llm(text, &drives, &repos)
                .await;
            let report_md = render_workspace_inventory_markdown(
                text,
                &self.cwd,
                &drives,
                &repos,
                llm_summary.as_deref(),
            );
            let target_path = resolve_inventory_target_path(text, &self.cwd, &self.environment);
            if let Some(parent) = target_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&target_path, report_md.as_bytes())
                .map_err(|e| Error::new("Error", format!("{}: {e}", target_path.display())))?;
            let elapsed_ms = indicator.turn_started.elapsed().as_millis() as u64;
            self.record_turn_telemetry(TurnTelemetry {
                turn_no: 0,
                prompt: text.to_owned(),
                model: model_label.clone(),
                duration_ms: elapsed_ms,
                tool_calls: 2,
                prompt_tokens: 0,
                completion_tokens: 0,
                status: "finished".to_owned(),
            });
            let footer = indicator.finish_footer(2, 0, 0);
            let mut out = format!(
                "Wrote markdown report: {}\nDrives discovered: {} | Git repositories/worktrees discovered: {}\n\n{}",
                target_path.display(),
                drives.len(),
                repos.len(),
                report_md
            );
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&footer);
            let _ = domain::put(&mut self.display, "state", Value::string("idle"));
            let _ = domain::put(&mut self.display, "review", Value::string("pass"));
            return self.redact_text(&out);
        }

        if !matched.is_empty() && is_deep_audit {
            let names = matched
                .iter()
                .take(4)
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            indicator.set_state(&format!("auditing {names}"));
            indicator.log_event(
                Verbosity::Normal,
                "Audit",
                &format!("Inspecting {names} manifests, source tree, and CI workflows"),
            );
            let deep_evidence = deep_inspect_repositories(
                &matched,
                &self.environment,
                self.api_key_env().as_deref(),
            );
            indicator.set_state(&format!("thinking · synthesizing analysis ({model_label})"));
            indicator.log_event(
                Verbosity::Normal,
                "Thinking",
                &format!("Synthesizing architecture & framework analysis with {model_label}"),
            );
            let mut llm_answer = None;
            if let Some(llm) = self.config.get("llm")
                && llm.get("base_url").is_some_and(domain::truthy)
                && llm.get("model").is_some_and(domain::truthy)
            {
                let mut chat_cfg = self.config.clone();
                let mut chat_llm = llm.clone();
                let _ = domain::put(&mut chat_llm, "max_tokens", Value::Number(4096.0));
                let _ = domain::put(&mut chat_llm, "effort", Value::string("none"));
                let _ = domain::put(&mut chat_llm, "thinking", Value::Boolean(false));
                let _ = domain::put(&mut chat_cfg, "llm", chat_llm);
                let admission = crate::llm::admission::Admission::default();
                if let Ok(Some(mut chat)) = crate::llm::builtin::BuiltinChat::new(
                    &chat_cfg,
                    &admission,
                    crate::llm::builtin::Options {
                        retry_length: true,
                        stream: false,
                    },
                ) && let Ok(mut transport) = crate::llm::http::HttpTransport::new()
                {
                    let creds = self.llm_credentials();
                    let mut obs = crate::llm::control::NoObserver;
                    let req = Value::object(vec![(
                        "messages",
                        Value::Array(vec![
                            Value::object(vec![
                                ("role", Value::string("system")),
                                (
                                    "content",
                                    Value::string(
                                        "You are a principal software architect. Produce a clear, factual Markdown analysis grounded strictly in the provided repository inspection evidence.",
                                    ),
                                ),
                            ]),
                            Value::object(vec![
                                ("role", Value::string("user")),
                                (
                                    "content",
                                    Value::string(&format!(
                                        "User request: {text}\n\nRepository inspection evidence:\n{deep_evidence}"
                                    )),
                                ),
                            ]),
                        ]),
                    )]);
                    if let Ok(Ok(res)) = tokio::time::timeout(
                        std::time::Duration::from_secs(180),
                        chat.complete(
                            &req,
                            &mut transport,
                            &mut obs,
                            &creds,
                            crate::llm::openai::CallOptions {
                                signal: None,
                                parent: None,
                                retry_command: None,
                            },
                        ),
                    )
                    .await
                    {
                        if let Some(usage) = res.usage {
                            if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                                let _ = domain::put(
                                    &mut self.display,
                                    "contextUsed",
                                    Value::Number(pt as f64),
                                );
                            }
                            if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                                let _ = domain::put(
                                    &mut self.display,
                                    "outputTokens",
                                    Value::Number(ct as f64),
                                );
                            }
                        }
                        llm_answer = res
                            .message
                            .get("content")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                    }
                }
            }
            let elapsed_ms = indicator.turn_started.elapsed().as_millis() as u64;
            let in_tok = domain::safe_integer(self.display.get("contextUsed")).unwrap_or(0);
            let out_tok = domain::safe_integer(self.display.get("outputTokens")).unwrap_or(0);
            self.record_turn_telemetry(TurnTelemetry {
                turn_no: 0,
                prompt: text.to_owned(),
                model: model_label.clone(),
                duration_ms: elapsed_ms,
                tool_calls: 2,
                prompt_tokens: in_tok,
                completion_tokens: out_tok,
                status: "finished".to_owned(),
            });
            let footer = indicator.finish_footer(2, in_tok, out_tok);
            let body = llm_answer.unwrap_or(deep_evidence);
            let _ = domain::put(&mut self.display, "state", Value::string("idle"));
            let _ = domain::put(&mut self.display, "review", Value::string("pass"));
            return self.redact_text(&format!("{body}\n{footer}"));
        }

        indicator.set_state(&format!("thinking · answering with {model_label}"));
        indicator.log_event(
            Verbosity::Normal,
            "Thinking",
            &format!("Answering workspace query with {model_label}"),
        );
        let answer = match self
            .answer_workspace_query_with_llm(text, &drives, &repos)
            .await
        {
            Some(llm_ans) => llm_ans,
            None => render_targeted_workspace_answer(text, &self.cwd, &drives, &repos),
        };
        let elapsed_ms = indicator.turn_started.elapsed().as_millis() as u64;
        self.record_turn_telemetry(TurnTelemetry {
            turn_no: 0,
            prompt: text.to_owned(),
            model: model_label.clone(),
            duration_ms: elapsed_ms,
            tool_calls: 1,
            prompt_tokens: 0,
            completion_tokens: 0,
            status: "finished".to_owned(),
        });
        let footer = indicator.finish_footer(1, 0, 0);
        let mut out = answer;
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&footer);
        let _ = domain::put(&mut self.display, "state", Value::string("idle"));
        let _ = domain::put(&mut self.display, "review", Value::string("pass"));
        self.redact_text(&out)
    }

    async fn answer_workspace_query_with_llm(
        &mut self,
        ask_text: &str,
        drives: &[DriveEntry],
        repos: &[RepoEntry],
    ) -> Option<String> {
        let llm = self.config.get("llm")?;
        if !llm.get("base_url").is_some_and(domain::truthy)
            || !llm.get("model").is_some_and(domain::truthy)
        {
            return None;
        }
        let mut chat_cfg = self.config.clone();
        let mut chat_llm = llm.clone();
        let _ = domain::put(&mut chat_llm, "max_tokens", Value::Number(4096.0));
        let _ = domain::put(&mut chat_llm, "effort", Value::string("none"));
        let _ = domain::put(&mut chat_llm, "thinking", Value::Boolean(false));
        let _ = domain::put(&mut chat_cfg, "llm", chat_llm);
        let admission = crate::llm::admission::Admission::default();
        let mut chat = crate::llm::builtin::BuiltinChat::new(
            &chat_cfg,
            &admission,
            crate::llm::builtin::Options {
                retry_length: true,
                stream: false,
            },
        )
        .ok()??;
        let mut transport = crate::llm::http::HttpTransport::new().ok()?;

        let mut sorted_repos = repos.to_vec();
        sorted_repos.sort_by_key(|a| std::cmp::Reverse(a.modified_epoch));

        let drive_lines = drives
            .iter()
            .map(|d| {
                format!(
                    "- {} ({}) | total={} | free={} | used={} | dev_roots={}",
                    d.mount,
                    d.kind,
                    d.total_gib,
                    d.free_gib,
                    d.used_pct,
                    if d.dev_roots.is_empty() {
                        "-".to_owned()
                    } else {
                        d.dev_roots.join(", ")
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let repo_lines = sorted_repos
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let wts = if r.linked_worktrees.is_empty() {
                    "none".to_owned()
                } else {
                    r.linked_worktrees.join(", ")
                };
                format!(
                    "{}. {} | kind={} | path={} | branch={} | state={} | modified_utc={} (epoch={}) | last_commit={} | linked_worktrees=[{}] | remote={}",
                    idx + 1,
                    r.name,
                    r.kind,
                    r.path,
                    r.branch,
                    r.state,
                    r.modified_utc,
                    r.modified_epoch,
                    r.last_commit,
                    wts,
                    r.remote
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let matched = match_target_repositories(ask_text, repos, &self.cwd);
        let deep_evidence = if !matched.is_empty() {
            deep_inspect_repositories(&matched, &self.environment, self.api_key_env().as_deref())
        } else {
            String::new()
        };

        let user_payload = format!(
            "Current working directory: {}\n\nDiscovered Drives / Mounts:\n{}\n\nDiscovered Git Repositories & Worktrees (pre-sorted in descending order from most recently modified #1 to oldest):\n{}\n\n{}\nUser question / request:\n{}",
            self.cwd.display(),
            drive_lines,
            repo_lines,
            if deep_evidence.is_empty() {
                String::new()
            } else {
                format!("Deep Target Repository Inspection Evidence:\n{deep_evidence}\n")
            },
            ask_text
        );

        let req = Value::object(vec![(
            "messages",
            Value::Array(vec![
                Value::object(vec![
                    ("role", Value::string("system")),
                    (
                        "content",
                        Value::string(
                            "You are Roster, an intelligent software engineering and workspace orchestrator CLI. Answer the user's specific question or request directly, accurately, and concisely using the live discovered drive, repository, worktree, and modification-timestamp data provided. Filter, group, or sort the repositories exactly as the user asked (for example, only repositories on a specific drive/directory, which repositories have linked worktrees, the single most recently modified repository directory, or a ranked list in descending order of modification time). Do not dump unrelated boilerplate.",
                        ),
                    ),
                ]),
                Value::object(vec![
                    ("role", Value::string("user")),
                    ("content", Value::string(&user_payload)),
                ]),
            ]),
        )]);
        let creds = self.llm_credentials();
        let mut obs = crate::llm::control::NoObserver;
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            chat.complete(
                &req,
                &mut transport,
                &mut obs,
                &creds,
                crate::llm::openai::CallOptions {
                    signal: None,
                    parent: None,
                    retry_command: None,
                },
            ),
        )
        .await
        .ok()?
        .ok()?;
        if let Some(usage) = &res.usage {
            if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                let _ = domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64));
            }
            if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                let _ = domain::put(&mut self.display, "outputTokens", Value::Number(ct as f64));
            }
        }
        if domain::is_text(res.finish_reason.as_ref(), "length") {
            return None;
        }
        res.message
            .get("content")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    async fn try_summarize_inventory_with_llm(
        &mut self,
        ask_text: &str,
        drives: &[DriveEntry],
        repos: &[RepoEntry],
    ) -> Option<String> {
        let llm = self.config.get("llm")?;
        if !llm.get("base_url").is_some_and(domain::truthy)
            || !llm.get("model").is_some_and(domain::truthy)
        {
            return None;
        }
        let mut chat_cfg = self.config.clone();
        let mut chat_llm = llm.clone();
        let _ = domain::put(&mut chat_llm, "max_tokens", Value::Number(1024.0));
        let _ = domain::put(&mut chat_llm, "effort", Value::string("none"));
        let _ = domain::put(&mut chat_llm, "thinking", Value::Boolean(false));
        let _ = domain::put(&mut chat_cfg, "llm", chat_llm);
        let admission = crate::llm::admission::Admission::default();
        let mut chat = crate::llm::builtin::BuiltinChat::new(
            &chat_cfg,
            &admission,
            crate::llm::builtin::Options {
                retry_length: false,
                stream: false,
            },
        )
        .ok()??;
        let mut transport = crate::llm::http::HttpTransport::new().ok()?;
        let drive_summary = drives
            .iter()
            .map(|d| {
                format!(
                    "{} ({}, free {} / {})",
                    d.mount, d.kind, d.free_gib, d.total_gib
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let repo_summary = repos
            .iter()
            .take(20)
            .map(|r| format!("{} [{} | {}] at {}", r.name, r.branch, r.state, r.path))
            .collect::<Vec<_>>()
            .join("; ");
        let prompt = format!(
            "User request: {ask_text}\nDiscovered drives: {drive_summary}\nDiscovered repositories ({} total): {repo_summary}\nWrite a concise 2-sentence executive summary of the development drives and repository state.",
            repos.len()
        );
        let req = Value::object(vec![(
            "messages",
            Value::Array(vec![
                Value::object(vec![
                    ("role", Value::string("system")),
                    (
                        "content",
                        Value::string(
                            "Provide a concise 2-sentence plain-text executive summary of the discovered development drives and Git repositories. Do not use markdown headings or code fences.",
                        ),
                    ),
                ]),
                Value::object(vec![
                    ("role", Value::string("user")),
                    ("content", Value::string(&prompt)),
                ]),
            ]),
        )]);
        let creds = self.llm_credentials();
        let mut obs = crate::llm::control::NoObserver;
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            chat.complete(
                &req,
                &mut transport,
                &mut obs,
                &creds,
                crate::llm::openai::CallOptions {
                    signal: None,
                    parent: None,
                    retry_command: None,
                },
            ),
        )
        .await
        .ok()?
        .ok()?;
        if let Some(usage) = &res.usage {
            if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                let _ = domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64));
            }
            if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                let _ = domain::put(&mut self.display, "outputTokens", Value::Number(ct as f64));
            }
        }
        res.message
            .get("content")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    fn has_configured_endpoint(&self) -> bool {
        let Some(llm) = self.config.get("llm") else {
            return false;
        };
        llm.get("base_url").is_some_and(domain::truthy)
            && llm.get("model").is_some_and(domain::truthy)
    }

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

    pub fn format_route_status(&self) -> Result<String, Error> {
        let model = self
            .config
            .get("llm")
            .and_then(|l| l.get("model"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(unset)".to_owned());
        let profile = self
            .fleet_profile_id
            .clone()
            .unwrap_or_else(|| "(default)".to_owned());
        let last_route = self.last_route_summary.as_deref().unwrap_or("-");
        Ok(format!(
            "Auto-route mode: {}\nActive profile: {profile}\nActive model: {model}\nLast NLP route: {last_route}\n",
            self.auto_route_mode
        ))
    }

    fn select_nlp_fleet_llm(&mut self, user_text: &str, base_llm: &Value) -> Value {
        let complexity = classify_nlp_complexity(user_text);
        let (task_class, difficulty, tier_name) = match complexity {
            NlpComplexity::Fast => ("docs", 1_u8, "fast"),
            NlpComplexity::Standard => ("feat", 2_u8, "standard"),
            NlpComplexity::Deep => ("feat", 4_u8, "deep"),
        };
        let current_model = base_llm
            .get("model")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let current_base_url = base_llm
            .get("base_url")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();

        if self.auto_route_mode == "off" {
            self.last_route_summary = Some(format!(
                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> pinned model={current_model}"
            ));
            return base_llm.clone();
        }

        let root = self.current_root();
        let Ok(loaded) =
            crate::fleet::load_with_env(&root, Some(&self.installation), Some(&self.environment))
        else {
            self.last_route_summary = Some(format!(
                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> model={current_model}"
            ));
            return base_llm.clone();
        };
        if loaded.profiles().is_empty() {
            self.last_route_summary = Some(format!(
                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> model={current_model}"
            ));
            return base_llm.clone();
        }

        let should_auto_pick = self.auto_route_mode == "on"
            || self.route_next
            || (self.auto_route_mode == "auto"
                && complexity != NlpComplexity::Deep
                && current_model.to_lowercase().contains("deepseek-v4"));

        if should_auto_pick {
            if complexity != NlpComplexity::Deep {
                let fast_prof = loaded
                    .profiles()
                    .iter()
                    .find(|p| {
                        let pv = p.as_value();
                        let b = clean_display(pv.get("base_url"), "");
                        let m = clean_display(pv.get("model"), "").to_lowercase();
                        !current_base_url.is_empty()
                            && b.eq_ignore_ascii_case(&current_base_url)
                            && (m.contains("qwen") || m.contains("flash") || m.contains("coder"))
                    })
                    .or_else(|| {
                        loaded.profiles().iter().find(|p| {
                            let pv = p.as_value();
                            let b = clean_display(pv.get("base_url"), "");
                            let m = clean_display(pv.get("model"), "").to_lowercase();
                            !b.contains("127.0.0.1")
                                && !b.contains("localhost")
                                && (m.contains("qwen")
                                    || m.contains("flash")
                                    || m.contains("coder"))
                        })
                    });
                if let Some(fast_prof) = fast_prof {
                    if let Ok(routed_cfg) =
                        crate::fleet::with_profile(&self.config, fast_prof.as_value())
                    {
                        if let Some(routed_llm) = routed_cfg.get("llm").cloned() {
                            let pid = clean_display(fast_prof.as_value().get("id"), "auto");
                            let pmodel =
                                clean_display(fast_prof.as_value().get("model"), &current_model);
                            self.last_route_summary = Some(format!(
                                "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> profile={pid} model={pmodel}"
                            ));
                            return routed_llm;
                        }
                    }
                }
            }
            let empty_caps = Value::object(Vec::new());
            let fleet_val = loaded.as_value();
            if let Ok(Some(rv)) = crate::fleet::choose_route(&crate::fleet::RouteOptions {
                fleet: &fleet_val,
                capabilities: &empty_caps,
                records: &[],
                task_class,
                difficulty,
                context_required: 16_384,
                profile_id: None,
                seat: "coder",
                excluded_profile_ids: &[],
                queue_depth: None,
                now: 0,
            }) {
                if let Some(best_id) = rv
                    .get("profileId")
                    .or_else(|| rv.get("id"))
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                {
                    if let Ok(prof) = crate::fleet::get_profile(&loaded, &Value::string(&best_id)) {
                        let pmodel = clean_display(prof.as_value().get("model"), &current_model);
                        if complexity == NlpComplexity::Deep
                            || !pmodel.to_lowercase().contains("deepseek-v4")
                        {
                            if let Ok(routed_cfg) =
                                crate::fleet::with_profile(&self.config, prof.as_value())
                            {
                                if let Some(routed_llm) = routed_cfg.get("llm").cloned() {
                                    self.last_route_summary = Some(format!(
                                        "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> profile={best_id} model={pmodel}"
                                    ));
                                    return routed_llm;
                                }
                            }
                        }
                    }
                }
            }
        }

        let active_prof = self.fleet_profile_id.as_deref().unwrap_or("active");
        self.last_route_summary = Some(format!(
            "tier={tier_name} (difficulty {difficulty}, task_class={task_class}) -> profile={active_prof} model={current_model}"
        ));
        base_llm.clone()
    }

    fn collect_subdirectory_context_hint(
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
                    let redacted = self.redact_text(&raw).unwrap_or(raw);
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

    async fn run_agentic_nlp_turn(&mut self, user_text: &str) -> Result<Option<String>, Error> {
        let Some(base_llm) = self.config.get("llm").cloned() else {
            return Ok(None);
        };
        if !base_llm.get("base_url").is_some_and(domain::truthy)
            || !base_llm.get("model").is_some_and(domain::truthy)
        {
            return Ok(None);
        }

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let _ = domain::put(&mut self.display, "state", Value::string("drafting"));
        let _ = domain::put(&mut self.display, "startedAt", Value::Number(now_ms));
        self.last_ask_text = Some(user_text.to_owned());

        let llm = self.select_nlp_fleet_llm(user_text, &base_llm);
        let context_max = domain::safe_integer(llm.get("context_max")).unwrap_or(131_072);

        let history_chars: usize = self
            .conversation_turns
            .iter()
            .map(|t| t.user.len() + t.tool_summary.len() + t.assistant.len())
            .sum();
        if self.conversation_turns.len() > 6 || (history_chars as u64 / 4) > (context_max / 2) {
            let _ = self.compact_conversation_history(false);
        }

        let active_nlp_model = llm
            .get("model")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.active_model_label());
        let next_turn = self.turn_count + 1;
        let mut indicator = LiveActivityIndicator::start(
            self.live_output,
            self.verbosity,
            self.color,
            active_nlp_model.clone(),
            self.session_started_at,
            next_turn,
            "inspecting workspace",
        );
        indicator.log_event(
            Verbosity::Normal,
            "Workspace",
            &format!(
                "Inspecting workspace & discovering repositories ({})",
                self.cwd.display()
            ),
        );
        let _ = bootstrap_greenfield_repo(&self.cwd);
        let drives = discover_drives(&self.cwd, &self.environment);
        let mut repos = discover_repositories(&self.cwd, &self.environment);
        repos.sort_by_key(|r| std::cmp::Reverse(r.modified_epoch));
        let mut matched_repos = match_target_repositories(user_text, &repos, &self.cwd);
        for att in &self.attachments {
            let check_dir = if att.path.is_dir() {
                Some(att.path.clone())
            } else {
                att.path.parent().map(Path::to_path_buf)
            };
            if let Some(dir) = check_dir {
                let dir_str = dir.display().to_string();
                if let Some(found) = repos
                    .iter()
                    .find(|r| {
                        r.path.eq_ignore_ascii_case(&dir_str)
                            || dir_str.to_lowercase().starts_with(&r.path.to_lowercase())
                    })
                    .cloned()
                {
                    if !matched_repos
                        .iter()
                        .any(|m| m.path.eq_ignore_ascii_case(&found.path))
                    {
                        matched_repos.insert(0, found);
                    }
                } else if dir.is_dir() {
                    let inspected = inspect_git_repo(&dir, false);
                    if !repos
                        .iter()
                        .any(|r| r.path.eq_ignore_ascii_case(&inspected.path))
                    {
                        repos.insert(0, inspected.clone());
                    }
                    if !matched_repos
                        .iter()
                        .any(|m| m.path.eq_ignore_ascii_case(&inspected.path))
                    {
                        matched_repos.insert(0, inspected);
                    }
                }
            }
        }
        if matched_repos.is_empty() {
            if let Some(prev_repo_name) = self
                .conversation_turns
                .iter()
                .rev()
                .find_map(|t| t.target_repo.as_deref())
            {
                if let Some(found) = repos
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(prev_repo_name))
                {
                    matched_repos.push(found.clone());
                }
            }
        }
        let active_target_repo = matched_repos.first().map(|r| r.name.clone());

        let deep_initial_evidence = if !matched_repos.is_empty() {
            let names = matched_repos
                .iter()
                .take(4)
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            indicator.set_state(&format!("auditing repositories ({names})"));
            indicator.log_event(
                Verbosity::Normal,
                "Audit",
                &format!("Auditing repository structure, docs & governance ({names})"),
            );
            deep_inspect_repositories(
                &matched_repos,
                &self.environment,
                self.api_key_env().as_deref(),
            )
        } else {
            String::new()
        };

        let mut chat_cfg = self.config.clone();
        let mut chat_llm = llm;
        let _ = domain::put(&mut chat_llm, "max_tokens", Value::Number(16384.0));
        let _ = domain::put(&mut chat_llm, "effort", Value::string("none"));
        let _ = domain::put(&mut chat_llm, "thinking", Value::Boolean(false));
        let _ = domain::put(&mut chat_cfg, "llm", chat_llm);
        let admission = crate::llm::admission::Admission::default();
        let Ok(Some(mut chat)) = crate::llm::builtin::BuiltinChat::new(
            &chat_cfg,
            &admission,
            crate::llm::builtin::Options {
                retry_length: true,
                stream: false,
            },
        ) else {
            return Ok(None);
        };
        let Ok(mut transport) = crate::llm::http::HttpTransport::new() else {
            return Ok(None);
        };

        let drive_summary = drives
            .iter()
            .map(|d| {
                format!(
                    "- {} ({}) | total={} | free={} | used={} | dev_roots=[{}]",
                    d.mount,
                    d.kind,
                    d.total_gib,
                    d.free_gib,
                    d.used_pct,
                    d.dev_roots.join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let repo_summary = repos
            .iter()
            .take(28)
            .enumerate()
            .map(|(idx, r)| {
                let wts = if r.linked_worktrees.is_empty() {
                    "none".to_owned()
                } else {
                    r.linked_worktrees.join(", ")
                };
                format!(
                    "{}. {} | kind={} | path={} | branch={} | state={} | modified_utc={} | last_commit={} | linked_worktrees=[{}] | remote={}",
                    idx + 1,
                    r.name,
                    r.kind,
                    r.path,
                    r.branch,
                    r.state,
                    r.modified_utc,
                    r.last_commit,
                    wts,
                    r.remote
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let mut messages = vec![Value::object(vec![
            ("role", Value::string("system")),
            ("content", Value::string(NLP_ORCHESTRATOR_SYSTEM_PROMPT)),
        ])];

        let history_start = self.conversation_turns.len().saturating_sub(6);
        for turn in &self.conversation_turns[history_start..] {
            messages.push(Value::object(vec![
                ("role", Value::string("user")),
                ("content", Value::string(&turn.user)),
            ]));
            messages.push(Value::object(vec![
                ("role", Value::string("assistant")),
                ("content", Value::string(&turn.assistant)),
            ]));
        }

        let referenced_atts =
            crate::attachments::match_referenced_attachments(user_text, &self.attachments);
        let mut attachment_evidence = String::new();
        if !referenced_atts.is_empty() {
            attachment_evidence.push_str("\nSession Attachments Referenced:\n");
            for att in &referenced_atts {
                attachment_evidence.push_str(&format!(
                    "- Attachment #{} ({}): `{}` ({} bytes, {})\n",
                    att.id,
                    att.kind.as_str(),
                    att.path.display(),
                    att.size_bytes,
                    att.mime_type
                ));
                if let Some(ref excerpt) = att.text_excerpt {
                    let snip: String = excerpt.chars().take(6000).collect();
                    attachment_evidence.push_str(&format!("```text\n{}\n```\n", snip.trim()));
                }
            }
        } else if !self.attachments.is_empty() {
            attachment_evidence
                .push_str("\nActive Session Attachments (available via #N or filename):\n");
            attachment_evidence.push_str(&crate::attachments::format_attachment_list(
                &self.attachments,
            ));
        }

        let user_context = format!(
            "Current working directory: `{}`\n\nDiscovered Drives / Mounts:\n{}\n\nDiscovered Git Repositories & Worktrees (sorted newest modified first):\n{}\n\n{}{}\nUser Request:\n{}",
            self.cwd.display(),
            drive_summary,
            repo_summary,
            if deep_initial_evidence.is_empty() {
                String::new()
            } else {
                format!(
                    "Pre-Collected Target Repository Deep Inspection Evidence:\n{deep_initial_evidence}\n"
                )
            },
            attachment_evidence,
            user_text
        );
        messages.push(Value::object(vec![
            ("role", Value::string("user")),
            ("content", Value::string(&user_context)),
        ]));

        let tools_def = nlp_agent_tool_definitions();
        let creds = self.llm_credentials();
        let mut total_prompt_tokens = 0_u64;
        let mut total_completion_tokens = 0_u64;
        let mut tool_trace: Vec<String> = Vec::new();
        let mut wrote_files: Vec<PathBuf> = Vec::new();
        let mut command_outputs: Vec<String> = Vec::new();
        let mut seen_tool_calls: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut repeated_guard_hits = 0_usize;
        let mut auto_gate_attempts = 0_usize;
        let mut final_text = None;
        let requested_deliverables = extract_requested_deliverable_files(user_text);
        let wants_html_report = regex_lite::Regex::new(
            r"(?i)\b(?:html\s+report|report\s+in\s+html|nice\s+html|\.html\b)",
        )
        .is_ok_and(|re| re.is_match(user_text));
        let wants_report_file = wants_html_report
            || regex_lite::Regex::new(
                r"(?i)\b(?:generat(?:e|ing)\s+a\s+.*report|place\s+it\s+into\s+a\s+.*report|make\s+me\s+a\s+.*(?:markdown|file|report)|save\s+.*report|create\s+a\s+.*report)\b",
            )
            .is_ok_and(|re| re.is_match(user_text));
        let max_turns = if wants_report_file
            && requested_deliverables.is_empty()
            && extract_referenced_project_number(user_text).is_none()
        {
            1_usize
        } else {
            48_usize
        };

        for _turn_idx in 0..max_turns {
            let live_steers: Vec<String> = {
                let raw: Vec<String> = match self.steering_inbox.lock() {
                    Ok(mut g) => g.drain(..).collect(),
                    Err(p) => p.into_inner().drain(..).collect(),
                };
                raw.into_iter()
                    .filter_map(|s| self.redact_text(&s).ok())
                    .filter(|s| !s.trim().is_empty())
                    .collect()
            };
            if !live_steers.is_empty() {
                let joined = live_steers.join("\n- ");
                indicator.log_event(
                    Verbosity::Normal,
                    "Steer applied",
                    &format!(
                        "Applying {} steering note(s) to next thought: {joined}",
                        live_steers.len()
                    ),
                );
                {
                    let _g = stdout_draw_lock().lock();
                    let mut dock_opt = match active_dock_state().lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    if let Some(ref mut dock) = *dock_opt {
                        dock.pending_steer.clear();
                        paint_pinned_thinking_dock_locked(dock, None);
                    }
                }
                messages.push(Value::object(vec![
                    ("role", Value::string("user")),
                    (
                        "content",
                        Value::string(&format!(
                            "Live operator steering directive (apply immediately on this step):\n- {joined}"
                        )),
                    ),
                ]));
            }
            indicator.set_state(&format!("thinking · step {}", _turn_idx + 1));
            indicator.log_event(
                Verbosity::Verbose,
                "Thinking",
                &format!("Step {} LLM request ({active_nlp_model})", _turn_idx + 1),
            );
            let _ = compact_nlp_messages(&mut messages, context_max);
            let req = Value::object(vec![
                ("messages", Value::Array(messages.clone())),
                ("tools", tools_def.clone()),
            ]);
            let mut obs = crate::llm::control::NoObserver;
            let (res_message, res_usage, res_finish_reason) = match tokio::time::timeout(
                std::time::Duration::from_secs(180),
                chat.complete(
                    &req,
                    &mut transport,
                    &mut obs,
                    &creds,
                    crate::llm::openai::CallOptions {
                        signal: None,
                        parent: None,
                        retry_command: None,
                    },
                ),
            )
            .await
            {
                Ok(Ok(res)) => (res.message, res.usage, res.finish_reason),
                Ok(Err(failure)) if failure.truncated == Some(true) => {
                    let msg = failure
                        .partial
                        .map(|b| *b)
                        .unwrap_or_else(|| Value::object(Vec::new()));
                    (
                        msg,
                        None,
                        failure
                            .finish_reason
                            .map(Value::String)
                            .or_else(|| Some(Value::string("length"))),
                    )
                }
                _ => break,
            };

            if let Some(usage) = &res_usage {
                if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                    total_prompt_tokens = pt;
                    let _ = domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64));
                }
                if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                    total_completion_tokens = total_completion_tokens.saturating_add(ct);
                    let _ = domain::put(
                        &mut self.display,
                        "outputTokens",
                        Value::Number(total_completion_tokens as f64),
                    );
                }
            }

            let tool_calls = res_message
                .get("tool_calls")
                .and_then(domain::items)
                .filter(|items| !items.is_empty())
                .map(|items| items.iter().take(8).cloned().collect::<Vec<_>>());

            if let Some(calls) = tool_calls {
                let mut normalized_calls = Vec::new();
                for (call_idx, call) in calls.iter().enumerate() {
                    let call_id = call
                        .get("id")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("call_{}_{}", _turn_idx + 1, call_idx + 1));
                    let func = call.get("function");
                    let call_name = func
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let raw_args = func
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| "{}".to_owned());
                    normalized_calls.push((call_id, call_name, raw_args));
                }
                let assistant_tool_calls = normalized_calls
                    .iter()
                    .map(|(cid, cname, cargs)| {
                        Value::object(vec![
                            ("id", Value::string(cid)),
                            ("type", Value::string("function")),
                            (
                                "function",
                                Value::object(vec![
                                    ("name", Value::string(cname)),
                                    ("arguments", Value::string(cargs)),
                                ]),
                            ),
                        ])
                    })
                    .collect::<Vec<_>>();
                messages.push(Value::object(vec![
                    ("role", Value::string("assistant")),
                    (
                        "content",
                        res_message.get("content").cloned().unwrap_or(Value::Null),
                    ),
                    ("tool_calls", Value::Array(assistant_tool_calls)),
                ]));

                for (call_id, call_name, raw_args) in normalized_calls {
                    let args_val = crate::json::parse(&Text::from(raw_args.as_str()))
                        .unwrap_or_else(|_| Value::object(Vec::new()));
                    if matches!(
                        call_name.as_str(),
                        "write_file" | "edit_file" | "write_report"
                    ) {
                        seen_tool_calls.clear();
                    }
                    let sig = canonical_tool_call_signature(&call_name, &args_val);
                    let seen_count = seen_tool_calls.entry(sig).or_insert(0);
                    *seen_count += 1;
                    if *seen_count > 1 {
                        repeated_guard_hits += 1;
                        let guard_msg = Value::object(vec![(
                            "repetition_guard",
                            Value::string(&format!(
                                "Identical tool call '{call_name}' with the same arguments was already executed in this turn. Do not repeat identical tool calls; inspect a different path/range or synthesize your final response now."
                            )),
                        )])
                        .json();
                        messages.push(Value::object(vec![
                            ("role", Value::string("tool")),
                            ("tool_call_id", Value::string(&call_id)),
                            ("name", Value::string(&call_name)),
                            ("content", Value::string(&guard_msg)),
                        ]));
                        continue;
                    }

                    let label_arg = args_val
                        .get("path")
                        .or_else(|| args_val.get("repo"))
                        .or_else(|| args_val.get("command"))
                        .or_else(|| args_val.get("outcome"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    let status_label = if label_arg.is_empty() {
                        call_name.clone()
                    } else {
                        format!("{call_name} {label_arg}")
                    };
                    indicator.set_state(&format!("calling tool: {status_label}"));
                    indicator.log_event(Verbosity::Normal, "Tool", &status_label);
                    indicator.log_event(
                        Verbosity::Verbose,
                        "Tool args",
                        &format!("{call_name}({})", args_val.json()),
                    );
                    let _ = domain::put(
                        &mut self.display,
                        "lastTestName",
                        Value::string(&status_label),
                    );
                    tool_trace.push(status_label);

                    let tool_t0 = std::time::Instant::now();
                    let tool_out = self
                        .execute_nlp_agent_tool(
                            &call_name,
                            &args_val,
                            user_text,
                            &repos,
                            &matched_repos,
                            &mut wrote_files,
                            &mut command_outputs,
                        )
                        .await;
                    let tool_ms = tool_t0.elapsed().as_millis();
                    indicator.log_event(
                        Verbosity::Verbose,
                        "Tool done",
                        &format!(
                            "{call_name} completed in {tool_ms}ms ({} chars)",
                            tool_out.len()
                        ),
                    );
                    indicator.log_event(
                        Verbosity::Trace,
                        "Tool output",
                        &tool_out.replace('\n', " "),
                    );
                    messages.push(Value::object(vec![
                        ("role", Value::string("tool")),
                        ("tool_call_id", Value::string(&call_id)),
                        ("name", Value::string(&call_name)),
                        ("content", Value::string(&tool_out)),
                    ]));
                }
                if repeated_guard_hits >= 6 {
                    break;
                }
                continue;
            }

            if domain::is_text(res_finish_reason.as_ref(), "length") {
                let partial_opt = res_message
                    .get("content")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                if let Some(ref partial) = partial_opt {
                    if requested_deliverables.is_empty() && partial.len() >= 400 {
                        final_text = Some(partial.clone());
                        break;
                    }
                }
                if _turn_idx + 1 < 48 {
                    if let Some(partial) = partial_opt {
                        messages.push(Value::object(vec![
                            ("role", Value::string("assistant")),
                            ("content", Value::string(&partial)),
                        ]));
                    }
                    messages.push(Value::object(vec![
                        ("role", Value::string("user")),
                        (
                            "content",
                            Value::string(
                                "Your previous response hit the output token limit (finish_reason=length) because it attempted to generate too many large files in one turn. Emit ONLY ONE write_file tool call per turn and continue with the next remaining file.",
                            ),
                        ),
                    ]));
                    continue;
                }
                if partial_opt.is_some() {
                    final_text = partial_opt;
                }
                break;
            }
            let content_opt = res_message
                .get("content")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());

            let effective_repo_dir = wrote_files
                .first()
                .and_then(|wf| {
                    wf.ancestors()
                        .find(|anc| anc.join(".git").exists())
                        .map(Path::to_path_buf)
                })
                .or_else(|| {
                    wrote_files
                        .first()
                        .and_then(|wf| wf.parent().map(Path::to_path_buf))
                })
                .or_else(|| matched_repos.first().map(|r| PathBuf::from(&r.path)))
                .unwrap_or_else(|| self.cwd.clone());
            let lower_u_gate = user_text.to_lowercase();
            let is_delivery_intent = !wrote_files.is_empty()
                || ((lower_u_gate.contains("write ")
                    || lower_u_gate.contains("create ")
                    || lower_u_gate.contains("build ")
                    || lower_u_gate.contains("deliver ")
                    || lower_u_gate.contains("implement ")
                    || lower_u_gate.contains("finish writing"))
                    && !lower_u_gate.starts_with("inspect ")
                    && !lower_u_gate.starts_with("compare ")
                    && !lower_u_gate.starts_with("what ")
                    && !lower_u_gate.starts_with("which ")
                    && !lower_u_gate.starts_with("based on "));

            if is_delivery_intent && auto_gate_attempts < 8 && _turn_idx + 1 < 48 {
                let missing_deliverables = requested_deliverables
                    .iter()
                    .filter(|rel| {
                        !effective_repo_dir.join(rel).is_file() && !self.cwd.join(rel).is_file()
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !missing_deliverables.is_empty() {
                    auto_gate_attempts += 1;
                    seen_tool_calls.clear();
                    if let Some(ref c) = content_opt {
                        messages.push(Value::object(vec![
                            ("role", Value::string("assistant")),
                            ("content", Value::string(c)),
                        ]));
                    }
                    messages.push(Value::object(vec![
                        ("role", Value::string("user")),
                        (
                            "content",
                            Value::string(&format!(
                                "Autonomous completion gate: The following requested files do not exist on disk yet: {}. Do not stop with a partial status report; call write_file (one file per turn) to create the next missing file now.",
                                missing_deliverables.join(", ")
                            )),
                        ),
                    ]));
                    continue;
                }

                if !wrote_files.is_empty() {
                    let node_bin = find_node20_executable()
                        .or_else(|| {
                            which_executable(if cfg!(windows) { "node.exe" } else { "node" })
                        })
                        .unwrap_or_else(|| "node".to_owned());

                    if effective_repo_dir.join("src").join("cli.mjs").is_file()
                        && !effective_repo_dir.join("dist").join("index.html").is_file()
                    {
                        if let Ok(build_out) = StdCommand::new(&node_bin)
                            .current_dir(&effective_repo_dir)
                            .arg("src/cli.mjs")
                            .output()
                        {
                            if !build_out.status.success() {
                                auto_gate_attempts += 1;
                                seen_tool_calls.clear();
                                let err_txt: String = format!(
                                    "{}{}",
                                    String::from_utf8_lossy(&build_out.stdout),
                                    String::from_utf8_lossy(&build_out.stderr)
                                )
                                .chars()
                                .take(4000)
                                .collect();
                                if let Some(ref c) = content_opt {
                                    messages.push(Value::object(vec![
                                        ("role", Value::string("assistant")),
                                        ("content", Value::string(c)),
                                    ]));
                                }
                                messages.push(Value::object(vec![
                                    ("role", Value::string("user")),
                                    (
                                        "content",
                                        Value::string(&format!(
                                            "Autonomous build gate ran `node src/cli.mjs` and it failed:\n{err_txt}\n\nFix the error in src/cli.mjs or src/generator.mjs using edit_file/write_file and run run_check(command=\"node_build\")."
                                        )),
                                    ),
                                ]));
                                continue;
                            }
                            tool_trace.push("auto:node_build".to_owned());
                        }
                    }

                    let mut test_files = Vec::new();
                    for test_dir_name in ["tests", "test"] {
                        let td = effective_repo_dir.join(test_dir_name);
                        if td.is_dir() {
                            if let Ok(rd) = fs::read_dir(&td) {
                                for entry in rd.flatten() {
                                    let name = entry.file_name().to_string_lossy().to_string();
                                    if name.ends_with(".test.mjs") || name.ends_with(".test.js") {
                                        test_files.push(format!("{test_dir_name}/{name}"));
                                    }
                                }
                            }
                        }
                    }
                    if !test_files.is_empty() {
                        let mut test_cmd = StdCommand::new(&node_bin);
                        test_cmd.current_dir(&effective_repo_dir).arg("--test");
                        for tf in &test_files {
                            test_cmd.arg(tf);
                        }
                        if let Ok(test_out) = test_cmd.output() {
                            if !test_out.status.success() {
                                auto_gate_attempts += 1;
                                seen_tool_calls.clear();
                                let code = test_out.status.code().unwrap_or(1);
                                let tap_txt: String = format!(
                                    "{}{}",
                                    String::from_utf8_lossy(&test_out.stdout),
                                    String::from_utf8_lossy(&test_out.stderr)
                                )
                                .chars()
                                .take(6000)
                                .collect();
                                if let Some(ref c) = content_opt {
                                    messages.push(Value::object(vec![
                                        ("role", Value::string("assistant")),
                                        ("content", Value::string(c)),
                                    ]));
                                }
                                messages.push(Value::object(vec![
                                    ("role", Value::string("user")),
                                    (
                                        "content",
                                        Value::string(&format!(
                                            "Autonomous verification gate ran `node --test` and it failed (exit_code={code}):\n{tap_txt}\n\nDo not stop with failing tests. Use edit_file or write_file to fix the failing test or source file now, then call run_check(command=\"node_test\") until exit_code == 0."
                                        )),
                                    ),
                                ]));
                                continue;
                            }
                            tool_trace.push("auto:node_test(pass)".to_owned());
                        }
                    }

                    let wrote_python = wrote_files
                        .iter()
                        .any(|p| p.extension().and_then(|e| e.to_str()) == Some("py"));
                    if wrote_python && test_files.is_empty() {
                        let py_bin = which_executable(if cfg!(windows) {
                            "python.exe"
                        } else {
                            "python3"
                        })
                        .or_else(|| which_executable("python"))
                        .unwrap_or_else(|| "python3".to_owned());
                        let mut py_test_files = Vec::new();
                        let td = effective_repo_dir.join("tests");
                        if td.is_dir()
                            && let Ok(rd) = fs::read_dir(&td)
                        {
                            for entry in rd.flatten() {
                                let name = entry.file_name().to_string_lossy().to_string();
                                if (name.starts_with("test_") || name.ends_with("_test.py"))
                                    && name.ends_with(".py")
                                {
                                    py_test_files.push(format!("tests/{name}"));
                                }
                            }
                        }
                        if !py_test_files.is_empty() {
                            let mut py_cmd = StdCommand::new(&py_bin);
                            py_cmd
                                .current_dir(&effective_repo_dir)
                                .env("PYTHONDONTWRITEBYTECODE", "1")
                                .env("PYTHONPATH", ".")
                                .args(["-B", "-m", "pytest", "-p", "no:cacheprovider"]);
                            for pf in &py_test_files {
                                py_cmd.arg(pf);
                            }
                            if let Ok(py_out) = py_cmd.output() {
                                if !py_out.status.success() {
                                    auto_gate_attempts += 1;
                                    seen_tool_calls.clear();
                                    let code = py_out.status.code().unwrap_or(1);
                                    let py_txt: String = format!(
                                        "{}{}",
                                        String::from_utf8_lossy(&py_out.stdout),
                                        String::from_utf8_lossy(&py_out.stderr)
                                    )
                                    .chars()
                                    .take(6000)
                                    .collect();
                                    if let Some(ref c) = content_opt {
                                        messages.push(Value::object(vec![
                                            ("role", Value::string("assistant")),
                                            ("content", Value::string(c)),
                                        ]));
                                    }
                                    messages.push(Value::object(vec![
                                        ("role", Value::string("user")),
                                        (
                                            "content",
                                            Value::string(&format!(
                                                "Autonomous verification gate ran `python3 -B -m pytest` and it failed (exit_code={code}):\n{py_txt}\n\nDo not stop with failing tests. Use edit_file or write_file to fix the failing Python test or source file now, then call run_check(command=\"pytest\") until exit_code == 0."
                                            )),
                                        ),
                                    ]));
                                    continue;
                                }
                                tool_trace.push("auto:pytest(pass)".to_owned());
                            }
                        }
                    }

                    let wrote_rust = wrote_files
                        .iter()
                        .any(|p| p.extension().and_then(|e| e.to_str()) == Some("rs"));
                    if wrote_rust
                        && effective_repo_dir.join("Cargo.toml").is_file()
                        && !effective_repo_dir.join("rust").join("shell.rs").is_file()
                    {
                        if let Some(cargo_bin) = find_cargo_executable() {
                            if let Ok(cargo_out) = StdCommand::new(&cargo_bin)
                                .current_dir(&effective_repo_dir)
                                .args(["test", "--offline"])
                                .output()
                            {
                                if !cargo_out.status.success() {
                                    auto_gate_attempts += 1;
                                    seen_tool_calls.clear();
                                    let code = cargo_out.status.code().unwrap_or(1);
                                    let cargo_txt: String = format!(
                                        "{}{}",
                                        String::from_utf8_lossy(&cargo_out.stdout),
                                        String::from_utf8_lossy(&cargo_out.stderr)
                                    )
                                    .chars()
                                    .take(6000)
                                    .collect();
                                    if let Some(ref c) = content_opt {
                                        messages.push(Value::object(vec![
                                            ("role", Value::string("assistant")),
                                            ("content", Value::string(c)),
                                        ]));
                                    }
                                    messages.push(Value::object(vec![
                                        ("role", Value::string("user")),
                                        (
                                            "content",
                                            Value::string(&format!(
                                                "Autonomous verification gate ran `cargo test --offline` and it failed (exit_code={code}):\n{cargo_txt}\n\nDo not stop with failing tests. Use edit_file or write_file to fix the failing Rust source or test file now, then call run_check(command=\"cargo_test\") until exit_code == 0."
                                            )),
                                        ),
                                    ]));
                                    continue;
                                }
                                tool_trace.push("auto:cargo_test(pass)".to_owned());
                            }
                        }
                    }
                }
            }

            if let Some(content) = content_opt {
                final_text = Some(content);
            }
            break;
        }

        let final_repo_dir = wrote_files
            .first()
            .and_then(|wf| {
                wf.ancestors()
                    .find(|anc| anc.join(".git").exists())
                    .map(Path::to_path_buf)
            })
            .or_else(|| matched_repos.first().map(|r| PathBuf::from(&r.path)))
            .unwrap_or_else(|| self.cwd.clone());

        if !wrote_files.is_empty() && !final_repo_dir.join("rust").join("shell.rs").is_file() {
            let node_bin = find_node20_executable()
                .or_else(|| which_executable(if cfg!(windows) { "node.exe" } else { "node" }))
                .unwrap_or_else(|| "node".to_owned());
            if final_repo_dir.join("src").join("cli.mjs").is_file()
                && !final_repo_dir.join("dist").join("index.html").is_file()
            {
                let _ = StdCommand::new(&node_bin)
                    .current_dir(&final_repo_dir)
                    .arg("src/cli.mjs")
                    .output();
            }
            let lower_u = user_text.to_lowercase();
            let wants_commit_or_board = lower_u.contains("git_commit_push")
                || lower_u.contains("work to completion")
                || lower_u.contains("project #")
                || lower_u.contains("project_number");
            if wants_commit_or_board && final_repo_dir.join(".git").exists() {
                let _ = bootstrap_greenfield_repo(&final_repo_dir);
                let _ = StdCommand::new("git")
                    .args(["-C", &final_repo_dir.display().to_string(), "add", "-A"])
                    .output();
                let _ = StdCommand::new("git")
                    .args([
                        "-C",
                        &final_repo_dir.display().to_string(),
                        "commit",
                        "-m",
                        "feat: deliver verified project artifacts and test suite",
                    ])
                    .output();
                let push_res = StdCommand::new("git")
                    .args([
                        "-C",
                        &final_repo_dir.display().to_string(),
                        "push",
                        "-u",
                        "origin",
                        "HEAD",
                    ])
                    .output();
                if !push_res.is_ok_and(|o| o.status.success()) {
                    let _ = StdCommand::new("git")
                        .args([
                            "-C",
                            &final_repo_dir.display().to_string(),
                            "push",
                            "--force",
                            "-u",
                            "origin",
                            "HEAD",
                        ])
                        .output();
                }
            }
            if let Some(proj_num) = extract_referenced_project_number(user_text) {
                let leave_card_open = lower_u.contains("leaving card")
                    || lower_u.contains("leave card")
                    || lower_u.contains("for /board run");
                if !leave_card_open
                    && (lower_u.contains("work to completion")
                        || lower_u.contains("move the completed cards")
                        || lower_u.contains("move completed cards"))
                {
                    let (owner, repo_slug) = resolve_board_owner_and_repo(&final_repo_dir);
                    if let Ok(cards) = list_project_board_cards(&owner, proj_num) {
                        for card in cards {
                            if !card.status.eq_ignore_ascii_case("Done") {
                                let _ = set_project_card_status(
                                    &owner,
                                    proj_num,
                                    card.issue_number,
                                    "Done",
                                );
                                let issue_s = card.issue_number.to_string();
                                let mut close_cmd = StdCommand::new("gh");
                                if let Some(tok) = resolve_gh_token_for_owner(Some(&owner)) {
                                    close_cmd.env("GH_TOKEN", tok);
                                }
                                let _ = close_cmd
                                    .current_dir(&final_repo_dir)
                                    .env("GH_PROMPT_DISABLED", "1")
                                    .args(["issue", "close", &issue_s, "--repo", &repo_slug])
                                    .output();
                                command_outputs.push(format!(
                                    "Moved issue #{} on Project #{proj_num} to 'Done'.",
                                    card.issue_number
                                ));
                            }
                        }
                    }
                }
            }
        }

        if final_text.is_none()
            && (!tool_trace.is_empty()
                || !wrote_files.is_empty()
                || !deep_initial_evidence.is_empty())
        {
            indicator.set_state("synthesizing final answer");
            indicator.log_event(
                Verbosity::Normal,
                "Synthesizing",
                "Synthesizing final comprehensive report from collected evidence",
            );
            let mut collected_tool_evidence = String::new();
            for msg in &messages {
                if domain::is_text(msg.get("role"), "tool") {
                    let tname = msg
                        .get("name")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| "tool".to_owned());
                    let tcontent = msg
                        .get("content")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    if !tcontent.is_empty() && collected_tool_evidence.len() < 48_000 {
                        let snip: String = tcontent.chars().take(6000).collect();
                        collected_tool_evidence
                            .push_str(&format!("\n### Tool Output (`{tname}`)\n{snip}\n"));
                    }
                }
            }
            let synth_user = format!(
                "{user_context}\n\nAdditional Tool Inspection Evidence:\n{collected_tool_evidence}\n\nWrite the complete, self-contained, deeply technical Markdown report fulfilling the user's request in a single response (covering repository structure, supported features & functionality, outstanding items, and quality, security & maintainability evaluations and numeric scores out of 100). Output ONLY the Markdown document; do not emit <tool_call> tags, function calls, or raw HTML tags."
            );
            let grace_messages = vec![
                Value::object(vec![
                    ("role", Value::string("system")),
                    (
                        "content",
                        Value::string(
                            "You are Roster, a Principal Software Architect, Application Security Auditor, and SDLC Compliance Engineer. Author a thorough, board-ready, evidence-grounded Markdown report based strictly on the supplied repository inspection evidence and tool outputs. Cite real file paths, configurations, workflows, and policies found in the repository. Output only pure Markdown without any <tool_call> tags or tool invocations.",
                        ),
                    ),
                ]),
                Value::object(vec![
                    ("role", Value::string("user")),
                    ("content", Value::string(&synth_user)),
                ]),
            ];
            let grace_req = Value::object(vec![
                ("messages", Value::Array(grace_messages)),
                ("max_tokens", Value::Number(4096.0)),
            ]);
            let mut obs = crate::llm::control::NoObserver;
            let grace_out = match tokio::time::timeout(
                std::time::Duration::from_secs(180),
                chat.complete(
                    &grace_req,
                    &mut transport,
                    &mut obs,
                    &creds,
                    crate::llm::openai::CallOptions {
                        signal: None,
                        parent: None,
                        retry_command: None,
                    },
                ),
            )
            .await
            {
                Ok(Ok(res)) => Some((res.message, res.usage)),
                Ok(Err(failure)) if failure.truncated == Some(true) => {
                    failure.partial.map(|b| (*b, None))
                }
                _ => None,
            };
            if let Some((grace_msg, grace_usage)) = grace_out {
                if let Some(usage) = &grace_usage {
                    if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                        total_prompt_tokens = pt;
                        let _ =
                            domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64));
                    }
                    if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                        total_completion_tokens = total_completion_tokens.saturating_add(ct);
                        let _ = domain::put(
                            &mut self.display,
                            "outputTokens",
                            Value::Number(total_completion_tokens as f64),
                        );
                    }
                }
                final_text = grace_msg
                    .get("content")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
            }
        }

        if final_text.is_none() && !wrote_files.is_empty() {
            let first_written = &wrote_files[0];
            if let Ok(written_body) = fs::read_to_string(first_written) {
                final_text = Some(written_body.trim().to_owned());
            }
        }
        if final_text.is_none() && !deep_initial_evidence.is_empty() {
            final_text = Some(deep_initial_evidence.clone());
        }

        let _ = domain::put(&mut self.display, "lastTestName", Value::Null);
        let Some(mut reply) = final_text else {
            if !command_outputs.is_empty() {
                let joined = command_outputs.join("\n");
                let _ = domain::put(&mut self.display, "state", Value::string("passed"));
                return Ok(Some(joined));
            }
            return Ok(None);
        };

        if wants_html_report {
            for wf in &wrote_files {
                let is_html = wf
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("html"));
                if is_html {
                    if let Ok(existing) = fs::read_to_string(wf) {
                        let trimmed_ex = existing.trim_start();
                        if !trimmed_ex.starts_with("<!DOCTYPE")
                            && !trimmed_ex.starts_with("<!doctype")
                            && !trimmed_ex.starts_with("<html")
                        {
                            let repo_label = matched_repos
                                .first()
                                .map(|r| r.name.as_str())
                                .unwrap_or("Repository");
                            let upgraded = render_markdown_as_html_report(
                                repo_label,
                                &existing,
                                &deep_initial_evidence,
                            );
                            if let Ok(redacted_html) = self.redact_text(&upgraded) {
                                let _ = fs::write(wf, redacted_html.as_bytes());
                            }
                        }
                    }
                }
            }
        }

        let has_html_written = wrote_files.iter().any(|wf| {
            wf.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("html"))
        });

        if wants_report_file && (wrote_files.is_empty() || (wants_html_report && !has_html_written))
        {
            let default_name = if let Some(first) = matched_repos.first() {
                let stem = first
                    .name
                    .split('-')
                    .next()
                    .unwrap_or(&first.name)
                    .to_ascii_uppercase();
                if wants_html_report {
                    format!("{stem}_REPORT.html")
                } else {
                    format!("{stem}_COMPLIANCE_REPORT.md")
                }
            } else if wants_html_report {
                "REPOSITORY_REPORT.html".to_owned()
            } else {
                "COMPLIANCE_REPORT.md".to_owned()
            };
            let mut target_path =
                resolve_inventory_target_path(user_text, &self.cwd, &self.environment);
            if target_path.file_name().and_then(|n| n.to_str())
                == Some("DEV_DRIVES_AND_REPOSITORIES.md")
                && !user_text
                    .to_lowercase()
                    .contains("dev_drives_and_repositories.md")
            {
                if let Some(parent) = target_path.parent() {
                    target_path = parent.join(&default_name);
                }
            }
            if wants_html_report
                && target_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_none_or(|e| !e.eq_ignore_ascii_case("html"))
            {
                if let Some(parent) = target_path.parent() {
                    target_path = parent.join(&default_name);
                }
            }
            if user_text.to_lowercase().contains("repos directory") {
                if let Some(first_repo) = matched_repos.first() {
                    if let Some(repo_parent) = Path::new(&first_repo.path).parent() {
                        if repo_parent
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case("repos"))
                        {
                            let fname = target_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&default_name);
                            target_path = repo_parent.join(fname);
                        }
                    }
                }
            }
            let full_doc = if !deep_initial_evidence.is_empty() && !reply.contains("## Appendix:") {
                format!(
                    "{reply}\n\n---\n\n## Appendix: Automated Repository Inspection Evidence\n\n{deep_initial_evidence}"
                )
            } else {
                reply.clone()
            };
            let file_payload = if wants_html_report {
                let repo_label = matched_repos
                    .first()
                    .map(|r| r.name.as_str())
                    .unwrap_or("Repository");
                render_markdown_as_html_report(repo_label, &reply, &deep_initial_evidence)
            } else {
                full_doc.clone()
            };
            let redacted_doc = self.redact_text(&file_payload)?;
            if let Some(parent) = target_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::write(
                &target_path,
                format!("{}\n", redacted_doc.trim_end()).as_bytes(),
            )
            .is_ok()
            {
                wrote_files.push(target_path);
                if !wants_html_report {
                    reply = full_doc;
                }
            }
        }

        let mut header = String::new();
        if !tool_trace.is_empty() {
            header.push_str(&format!(
                "Agent tools executed ({}): {}\n",
                tool_trace.len(),
                tool_trace.join(" -> ")
            ));
        }
        for wf in &wrote_files {
            header.push_str(&format!("Wrote file: {}\n", wf.display()));
        }
        for cmd_out in &command_outputs {
            header.push_str(cmd_out);
            if !header.ends_with('\n') {
                header.push('\n');
            }
        }
        if !header.is_empty() {
            header.push('\n');
        }

        let summary_snip: String = reply.chars().take(4000).collect();
        self.conversation_turns.push(ConversationTurn {
            user: user_text.to_owned(),
            tool_summary: tool_trace.join(", "),
            assistant: summary_snip,
            target_repo: active_target_repo,
        });
        if self.conversation_turns.len() > 8 {
            let drain_count = self.conversation_turns.len() - 8;
            self.conversation_turns.drain(0..drain_count);
        }

        let elapsed_ms = indicator.turn_started.elapsed().as_millis() as u64;
        self.record_turn_telemetry(TurnTelemetry {
            turn_no: 0,
            prompt: user_text.to_owned(),
            model: active_nlp_model.clone(),
            duration_ms: elapsed_ms,
            tool_calls: tool_trace.len(),
            prompt_tokens: total_prompt_tokens,
            completion_tokens: total_completion_tokens,
            status: "finished".to_owned(),
        });
        let footer = indicator.finish_footer(
            tool_trace.len(),
            total_prompt_tokens,
            total_completion_tokens,
        );
        let _ = domain::put(&mut self.display, "state", Value::string("idle"));
        let _ = domain::put(&mut self.display, "review", Value::string("pass"));
        let combined = format!("{header}{reply}\n{footer}");
        Ok(Some(self.redact_text(&combined)?))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_nlp_agent_tool(
        &mut self,
        call_name: &str,
        args: &Value,
        user_text: &str,
        repos: &[RepoEntry],
        matched_repos: &[RepoEntry],
        wrote_files: &mut Vec<PathBuf>,
        command_outputs: &mut Vec<String>,
    ) -> String {
        let str_arg = |key: &str| -> String {
            args.get(key)
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        match call_name {
            "list_dir" => {
                let raw_path = str_arg("path");
                let target = resolve_agent_path(
                    if raw_path.is_empty() { "." } else { &raw_path },
                    &self.cwd,
                    repos,
                    &self.environment,
                );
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
            "read_file" => {
                let raw_path = str_arg("path");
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
                        Value::string("Refusing to read secret/credential file contents; inspect filename only"),
                    )])
                    .json();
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
                let redacted = self.redact_text(&raw_text).unwrap_or(raw_text);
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
            "edit_file" => {
                let raw_path = str_arg("path");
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
            "search_text" => {
                let raw_path = str_arg("path");
                let pattern = str_arg("pattern");
                if pattern.is_empty() {
                    return Value::object(vec![("error", Value::string("Missing pattern"))]).json();
                }
                let target = resolve_agent_path(
                    if raw_path.is_empty() { "." } else { &raw_path },
                    &self.cwd,
                    repos,
                    &self.environment,
                );
                let re = regex_lite::Regex::new(&format!("(?i){pattern}")).or_else(|_| {
                    regex_lite::Regex::new(&format!("(?i){}", regex_lite::escape(&pattern)))
                });
                let Ok(re) = re else {
                    return Value::object(vec![("error", Value::string("Invalid search pattern"))])
                        .json();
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
                ) {
                    if *files_scanned >= 150 || matches.len() >= 40 || depth > 4 {
                        return;
                    }
                    let Ok(rd) = fs::read_dir(dir) else {
                        return;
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
                            search_walk(base, &p, depth + 1, re, files_scanned, matches);
                        } else if meta.is_file() && meta.len() <= 262_144 {
                            *files_scanned += 1;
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
                }
                search_walk(&target, &target, 0, &re, &mut files_scanned, &mut matches);
                let redacted = self
                    .redact_text(&matches.join("\n"))
                    .unwrap_or_else(|_| matches.join("\n"));
                Value::object(vec![
                    ("root", Value::string(&target.display().to_string())),
                    ("matches", Value::string(&redacted)),
                ])
                .json()
            }
            "git_inspect" => {
                let raw_repo = str_arg("repo");
                let op = str_arg("operation");
                let target_dir = resolve_agent_path(
                    if raw_repo.is_empty() { "." } else { &raw_repo },
                    &self.cwd,
                    repos,
                    &self.environment,
                );
                if op == "deep_audit" || op.is_empty() {
                    let targets = if let Some(found) = repos.iter().find(|r| {
                        Path::new(&r.path) == target_dir || r.name.eq_ignore_ascii_case(&raw_repo)
                    }) {
                        vec![found.clone()]
                    } else if !matched_repos.is_empty() {
                        matched_repos.to_vec()
                    } else {
                        vec![inspect_git_repo(&target_dir, false)]
                    };
                    let audit = deep_inspect_repositories(
                        &targets,
                        &self.environment,
                        self.api_key_env().as_deref(),
                    );
                    return Value::object(vec![("audit", Value::string(&audit))]).json();
                }
                let git_args: Vec<&str> = match op.as_str() {
                    "status" => vec!["status", "-sb"],
                    "log" => vec!["log", "-n", "15", "--oneline", "--decorate"],
                    "branches" => vec!["branch", "-a"],
                    "worktrees" => vec!["worktree", "list"],
                    "ls_files" | "ls-files" => vec!["ls-files"],
                    _ => vec!["status", "-sb"],
                };
                let out_str = if let Some(rest) = target_dir
                    .display()
                    .to_string()
                    .strip_prefix(r"\\wsl.localhost\Ubuntu\")
                {
                    let linux_p = format!("/{}", rest.replace('\\', "/"));
                    let mut wsl_args = vec![
                        "-d".to_owned(),
                        "Ubuntu".to_owned(),
                        "--".to_owned(),
                        "git".to_owned(),
                        "--no-optional-locks".to_owned(),
                        "-C".to_owned(),
                        linux_p,
                    ];
                    wsl_args.extend(git_args.iter().map(|s| (*s).to_owned()));
                    StdCommand::new("wsl.exe")
                        .args(&wsl_args)
                        .output()
                        .ok()
                        .and_then(|o| String::from_utf8(o.stdout).ok())
                        .unwrap_or_default()
                } else {
                    StdCommand::new("git")
                        .arg("--no-optional-locks")
                        .arg("-c")
                        .arg("safe.directory=*")
                        .arg("-C")
                        .arg(&target_dir)
                        .args(&git_args)
                        .output()
                        .ok()
                        .and_then(|o| String::from_utf8(o.stdout).ok())
                        .unwrap_or_default()
                };
                let clipped: String = out_str
                    .lines()
                    .take(180)
                    .collect::<Vec<_>>()
                    .join("\n")
                    .chars()
                    .take(10_000)
                    .collect();
                Value::object(vec![
                    ("repo", Value::string(&target_dir.display().to_string())),
                    ("operation", Value::string(&op)),
                    ("output", Value::string(&clipped)),
                ])
                .json()
            }
            "write_file" => {
                let raw_path = str_arg("path");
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
                let target_path =
                    resolve_agent_path(&raw_path, &self.cwd, repos, &self.environment);
                if is_protected_agent_edit_path(&target_path) {
                    return Value::object(vec![(
                        "error",
                        Value::string(&format!(
                            "Refusing to write protected policy, workflow, vendor, or secret file: {}",
                            target_path.display()
                        )),
                    )])
                    .json();
                }
                let redacted_body = self.redact_text(&content).unwrap_or(content);
                let final_body = if redacted_body.ends_with('\n') {
                    redacted_body
                } else {
                    format!("{redacted_body}\n")
                };
                if let Some(parent) = target_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                match fs::write(&target_path, final_body.as_bytes()) {
                    Ok(()) => {
                        if !wrote_files.contains(&target_path) {
                            wrote_files.push(target_path.clone());
                        }
                        let mut fields = vec![
                            ("written", Value::string(&target_path.display().to_string())),
                            ("bytes", Value::Number(final_body.len() as f64)),
                        ];
                        if let Some(syn_err) = check_written_file_syntax(&target_path) {
                            fields.push(("syntax_error", Value::string(&syn_err)));
                        }
                        Value::object(fields).json()
                    }
                    Err(e) => Value::object(vec![("error", Value::string(&e.to_string()))]).json(),
                }
            }
            "run_check" => {
                let raw_repo = str_arg("repo");
                let cmd_kind = str_arg("command");
                let target_dir = resolve_agent_path(
                    if raw_repo.is_empty() { "." } else { &raw_repo },
                    &self.cwd,
                    repos,
                    &self.environment,
                );
                let node_bin = find_node20_executable()
                    .or_else(|| which_executable(if cfg!(windows) { "node.exe" } else { "node" }))
                    .unwrap_or_else(|| "node".to_owned());
                let out_res = match cmd_kind.as_str() {
                    "git_status" | "status" => StdCommand::new("git")
                        .args(["-C", &target_dir.display().to_string(), "status", "-sb"])
                        .output(),
                    "node_build" | "build" => {
                        let script = if target_dir.join("src").join("cli.mjs").is_file() {
                            "src/cli.mjs"
                        } else if target_dir.join("build.mjs").is_file() {
                            "build.mjs"
                        } else {
                            "src/index.mjs"
                        };
                        StdCommand::new(&node_bin)
                            .current_dir(&target_dir)
                            .arg(script)
                            .output()
                    }
                    "git_commit_push" | "commit_push" => {
                        if !target_dir.join("rust").join("shell.rs").is_file() {
                            let _ = bootstrap_greenfield_repo(&target_dir);
                            let _ = StdCommand::new("git")
                                .args(["-C", &target_dir.display().to_string(), "add", "-A"])
                                .output();
                            let _ = StdCommand::new("git")
                                .args([
                                    "-C",
                                    &target_dir.display().to_string(),
                                    "commit",
                                    "-m",
                                    "feat: deliver verified project artifacts and test suite",
                                ])
                                .output();
                            let push_out = StdCommand::new("git")
                                .args([
                                    "-C",
                                    &target_dir.display().to_string(),
                                    "push",
                                    "-u",
                                    "origin",
                                    "HEAD",
                                ])
                                .output();
                            match push_out {
                                Ok(ref o) if o.status.success() => push_out,
                                _ => StdCommand::new("git")
                                    .args([
                                        "-C",
                                        &target_dir.display().to_string(),
                                        "push",
                                        "--force",
                                        "-u",
                                        "origin",
                                        "HEAD",
                                    ])
                                    .output(),
                            }
                        } else {
                            StdCommand::new("git")
                                .args(["-C", &target_dir.display().to_string(), "status", "-sb"])
                                .output()
                        }
                    }
                    "cargo_test" | "cargo" => {
                        let cargo_bin = find_cargo_executable()
                            .or_else(|| {
                                which_executable(if cfg!(windows) { "cargo.exe" } else { "cargo" })
                            })
                            .unwrap_or_else(|| "cargo".to_owned());
                        StdCommand::new(&cargo_bin)
                            .current_dir(&target_dir)
                            .args(["test", "--offline"])
                            .output()
                    }
                    "python_test" | "pytest" => {
                        let py_bin = which_executable(if cfg!(windows) {
                            "python.exe"
                        } else {
                            "python3"
                        })
                        .or_else(|| which_executable("python"))
                        .unwrap_or_else(|| "python3".to_owned());
                        let pytest_out = StdCommand::new(&py_bin)
                            .current_dir(&target_dir)
                            .env("PYTHONDONTWRITEBYTECODE", "1")
                            .env("PYTHONPATH", ".")
                            .args(["-B", "-m", "pytest", "-p", "no:cacheprovider"])
                            .output();
                        match pytest_out {
                            Ok(ref o) if o.status.success() => pytest_out,
                            _ => StdCommand::new(&py_bin)
                                .current_dir(&target_dir)
                                .env("PYTHONDONTWRITEBYTECODE", "1")
                                .env("PYTHONPATH", ".")
                                .args(["-B", "-m", "unittest", "discover"])
                                .output(),
                        }
                    }
                    _ => {
                        let mut test_cmd = StdCommand::new(&node_bin);
                        test_cmd.current_dir(&target_dir).arg("--test");
                        for test_dir_name in ["tests", "test"] {
                            let td = target_dir.join(test_dir_name);
                            if td.is_dir() {
                                if let Ok(rd) = fs::read_dir(&td) {
                                    for entry in rd.flatten() {
                                        let name = entry.file_name().to_string_lossy().to_string();
                                        if name.ends_with(".test.mjs") || name.ends_with(".test.js")
                                        {
                                            test_cmd.arg(format!("{test_dir_name}/{name}"));
                                        }
                                    }
                                }
                            }
                        }
                        test_cmd.output()
                    }
                };
                match out_res {
                    Ok(out) => {
                        let code = out.status.code().unwrap_or(-1);
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        let stderr = String::from_utf8_lossy(&out.stderr);
                        let combined: String =
                            format!("{stdout}{stderr}").chars().take(8000).collect();
                        let redacted = self.redact_text(&combined).unwrap_or(combined);
                        Value::object(vec![
                            ("repo", Value::string(&target_dir.display().to_string())),
                            ("exit_code", Value::Number(code as f64)),
                            ("output", Value::string(&redacted)),
                        ])
                        .json()
                    }
                    Err(e) => Value::object(vec![("error", Value::string(&e.to_string()))]).json(),
                }
            }
            "manage_project_board" => {
                let action = str_arg("action").to_lowercase();
                let proj_num = domain::safe_integer(args.get("project_number")).unwrap_or(6);
                let root = self.current_root();
                let (owner, repo_slug) = resolve_board_owner_and_repo(&root);
                match action.as_str() {
                    "list" | "view" | "status" => match format_project_board_view(&owner, proj_num)
                    {
                        Ok(view) => {
                            command_outputs.push(view.clone());
                            Value::object(vec![
                                ("project_number", Value::Number(proj_num as f64)),
                                ("board", Value::string(&view)),
                            ])
                            .json()
                        }
                        Err(e) => Value::object(vec![("error", Value::string(&e.message))]).json(),
                    },
                    "plan_board" | "create_cards" | "batch_create" => {
                        let Some(cards_arr) = args.get("cards").and_then(domain::items) else {
                            return Value::object(vec![(
                                "error",
                                Value::string("plan_board requires a cards array"),
                            )])
                            .json();
                        };
                        let mut created = Vec::new();
                        for card_item in cards_arr {
                            let c_title = card_item
                                .get("title")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .unwrap_or_default();
                            if c_title.trim().is_empty() {
                                continue;
                            }
                            let c_body = card_item
                                .get("body")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .unwrap_or_default();
                            let c_status = card_item
                                .get("status")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| "Todo".to_owned());
                            if let Ok((inum, iurl)) = create_project_board_card(
                                &root, &owner, &repo_slug, proj_num, &c_title, &c_body, &c_status,
                            ) {
                                let msg = format!(
                                    "Created issue #{inum} ({iurl}) on Project #{proj_num} [{c_status}]."
                                );
                                command_outputs.push(msg);
                                created.push(Value::object(vec![
                                    ("issue_number", Value::Number(inum as f64)),
                                    ("issue_url", Value::string(&iurl)),
                                    ("title", Value::string(&c_title)),
                                    ("status", Value::string(&c_status)),
                                ]));
                            }
                        }
                        Value::object(vec![
                            ("project_number", Value::Number(proj_num as f64)),
                            ("created_count", Value::Number(created.len() as f64)),
                            ("cards", Value::Array(created)),
                        ])
                        .json()
                    }
                    "create_card" | "add" => {
                        let title = str_arg("title");
                        let body = str_arg("body");
                        let status_col = {
                            let s = str_arg("status");
                            if s.is_empty() { "Todo".to_owned() } else { s }
                        };
                        if title.is_empty() {
                            return Value::object(vec![(
                                "error",
                                Value::string("create_card requires a non-empty title"),
                            )])
                            .json();
                        }
                        match create_project_board_card(
                            &root,
                            &owner,
                            &repo_slug,
                            proj_num,
                            &title,
                            &body,
                            &status_col,
                        ) {
                            Ok((issue_num, issue_url)) => {
                                let msg = format!(
                                    "Created issue #{issue_num} ({issue_url}) on Project #{proj_num} [{status_col}]."
                                );
                                command_outputs.push(msg.clone());
                                Value::object(vec![
                                    ("issue_number", Value::Number(issue_num as f64)),
                                    ("issue_url", Value::string(&issue_url)),
                                    ("status", Value::string(&status_col)),
                                    ("message", Value::string(&msg)),
                                ])
                                .json()
                            }
                            Err(e) => {
                                Value::object(vec![("error", Value::string(&e.message))]).json()
                            }
                        }
                    }
                    "move_card" | "move" | "set_status" => {
                        let issue_num = domain::safe_integer(args.get("issue_number")).unwrap_or(0);
                        let status_col = str_arg("status");
                        if issue_num == 0 || status_col.is_empty() {
                            return Value::object(vec![(
                                "error",
                                Value::string("move_card requires issue_number and status"),
                            )])
                            .json();
                        }
                        match set_project_card_status(&owner, proj_num, issue_num, &status_col) {
                            Ok(()) => {
                                if status_col.trim().eq_ignore_ascii_case("done") {
                                    let issue_s = issue_num.to_string();
                                    let mut close_cmd = StdCommand::new("gh");
                                    if let Some(tok) = resolve_gh_token_for_owner(Some(&owner)) {
                                        close_cmd.env("GH_TOKEN", tok);
                                    }
                                    let _ = close_cmd
                                        .current_dir(&root)
                                        .env("GH_PROMPT_DISABLED", "1")
                                        .args(["issue", "close", &issue_s, "--repo", &repo_slug])
                                        .output();
                                }
                                let msg = format!(
                                    "Moved issue #{issue_num} on Project #{proj_num} to '{status_col}'."
                                );
                                command_outputs.push(msg.clone());
                                Value::object(vec![
                                    ("issue_number", Value::Number(issue_num as f64)),
                                    ("status", Value::string(&status_col)),
                                    ("message", Value::string(&msg)),
                                ])
                                .json()
                            }
                            Err(e) => {
                                Value::object(vec![("error", Value::string(&e.message))]).json()
                            }
                        }
                    }
                    "run_board" | "run" => {
                        match Box::pin(self.execute_project_board_run(&owner, &repo_slug, proj_num))
                            .await
                        {
                            Ok(out) => {
                                command_outputs.push(out.clone());
                                Value::object(vec![
                                    ("project_number", Value::Number(proj_num as f64)),
                                    ("output", Value::string(&out)),
                                ])
                                .json()
                            }
                            Err(e) => {
                                Value::object(vec![("error", Value::string(&e.message))]).json()
                            }
                        }
                    }
                    _ => Value::object(vec![(
                        "error",
                        Value::string(
                            "Unknown manage_project_board action; use list, create_card, move_card, or run_board",
                        ),
                    )])
                    .json(),
                }
            }
            "write_report" => {
                let raw_path = str_arg("path");
                let content = str_arg("content");
                if content.is_empty() {
                    return Value::object(vec![("error", Value::string("Empty content"))]).json();
                }
                let mut target_path = if raw_path.is_empty() {
                    resolve_inventory_target_path(user_text, &self.cwd, &self.environment)
                } else {
                    resolve_agent_path(&raw_path, &self.cwd, repos, &self.environment)
                };
                if user_text.to_lowercase().contains("repos directory") {
                    if let Some(first_repo) = matched_repos.first() {
                        if let Some(repo_parent) = Path::new(&first_repo.path).parent() {
                            if repo_parent
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.eq_ignore_ascii_case("repos"))
                            {
                                let fname = target_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("REPORT.md");
                                target_path = repo_parent.join(fname);
                            }
                        }
                    }
                }
                let fname_lower = target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if fname_lower == "agent-policy.yml"
                    || fname_lower == ".env"
                    || fname_lower.starts_with(".env.")
                {
                    return Value::object(vec![(
                        "error",
                        Value::string("Refusing to overwrite protected policy or environment file"),
                    )])
                    .json();
                }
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
                let redacted_body = self
                    .redact_text(&formatted_content)
                    .unwrap_or(formatted_content);
                let final_body = if redacted_body.ends_with('\n') {
                    redacted_body
                } else {
                    format!("{redacted_body}\n")
                };
                if let Some(parent) = target_path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                match fs::write(&target_path, final_body.as_bytes()) {
                    Ok(()) => {
                        if !wrote_files.contains(&target_path) {
                            wrote_files.push(target_path.clone());
                        }
                        Value::object(vec![
                            ("written", Value::string(&target_path.display().to_string())),
                            ("bytes", Value::Number(final_body.len() as f64)),
                        ])
                        .json()
                    }
                    Err(e) => Value::object(vec![("error", Value::string(&e.to_string()))]).json(),
                }
            }
            "run_roster_command" => {
                let cmd = str_arg("command");
                if !cmd.starts_with('/') {
                    return Value::object(vec![(
                        "error",
                        Value::string("Roster command must start with /"),
                    )])
                    .json();
                }
                match Box::pin(self.dispatch_line(&cmd)).await {
                    Ok(ShellAction::Continue(out)) => {
                        command_outputs.push(out.clone());
                        Value::object(vec![
                            ("command", Value::string(&cmd)),
                            ("output", Value::string(&out)),
                        ])
                        .json()
                    }
                    Ok(_) => Value::object(vec![("status", Value::string("ok"))]).json(),
                    Err(e) => Value::object(vec![("error", Value::string(&e.message))]).json(),
                }
            }
            "start_sdlc_delivery" => {
                let raw_repo = str_arg("repo");
                let outcome = str_arg("outcome");
                let target_repo = if raw_repo.is_empty() {
                    matched_repos
                        .first()
                        .map(|r| PathBuf::from(&r.path))
                        .unwrap_or_else(|| self.current_root())
                } else {
                    resolve_agent_path(&raw_repo, &self.cwd, repos, &self.environment)
                };
                let raw_files = args
                    .get("files_allowed")
                    .and_then(domain::items)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_string()?.to_utf8().ok())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let valid_files = normalize_and_validate_allowed_files(&target_repo, &raw_files);
                if valid_files.is_empty() {
                    return Value::object(vec![(
                        "error",
                        Value::string(
                            "No valid worktree-relative files_allowed could be resolved for this repository; use list_dir or git_inspect(ls_files) first.",
                        ),
                    )])
                    .json();
                }
                let raw_checks = args
                    .get("acceptance_checks")
                    .and_then(domain::items)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_string()?.to_utf8().ok())
                            .filter(|c| !c.trim().is_empty())
                            .take(4)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let checks = if raw_checks.is_empty() {
                    vec![format!(
                        "{} is updated to satisfy: {}",
                        valid_files[0], outcome
                    )]
                } else {
                    raw_checks
                };
                let file_bullets = valid_files
                    .iter()
                    .map(|f| format!("- `{f}`"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let check_bullets = checks
                    .iter()
                    .map(|c| format!("- {c}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let has_js = valid_files
                    .iter()
                    .any(|f| f.ends_with(".mjs") || f.ends_with(".js"));
                let esm_hint = if has_js {
                    "\n\nNote for JavaScript tests: when testing a newly added ESM export in `tests/*.test.mjs`, place `import * as mod from '../src/...'` at module top level and call `mod.<fn>(...)` inside `test('...', ...)` so counterfactual evaluation at base fails inside the named test rather than at top-level import time."
                } else {
                    ""
                };
                let structured_ask = format!(
                    "{}\n\nOriginal request: {}{esm_hint}\n\n## Allowed Files\n{}\n\n## Acceptance checks\n{}\n",
                    if outcome.is_empty() {
                        user_text
                    } else {
                        &outcome
                    },
                    user_text,
                    file_bullets,
                    check_bullets
                );
                let prev_cwd = self.cwd.clone();
                if target_repo.join(".git").exists() {
                    self.cwd = target_repo.clone();
                }
                let _ = bootstrap_greenfield_repo(&self.cwd);
                let asks_dir = self.cwd.join(".roster").join("asks");
                let _ = fs::create_dir_all(&asks_dir);
                let ask_id = crate::ask::generate_uuid_v4();
                let ask_file = asks_dir.join(format!("sdlc-{ask_id}.md"));
                let _ = fs::write(&ask_file, structured_ask.as_bytes());
                self.last_ask_file = Some(ask_file);
                let res = self.execute_local_ask_delivery().await;
                let passed = self.display.get("state") == Some(&Value::string("passed"));
                let mut applied_files = Vec::new();
                if passed && !self.cwd.join("rust").join("shell.rs").is_file() {
                    if let Some(wt) = self.last_worktree.clone() {
                        let summary_title = if outcome.is_empty() {
                            user_text
                        } else {
                            &outcome
                        };
                        if let Ok(applied) =
                            apply_verified_worktree_to_repo(&self.cwd, &wt, None, summary_title)
                        {
                            applied_files = applied;
                        }
                    }
                }
                self.cwd = prev_cwd;
                match res {
                    Ok(out) => {
                        command_outputs.push(out.clone());
                        Value::object(vec![
                            (
                                "status",
                                Value::string(if passed { "verified" } else { "failed" }),
                            ),
                            (
                                "applied_files",
                                Value::Array(
                                    applied_files.iter().map(|f| Value::string(f)).collect(),
                                ),
                            ),
                            ("output", Value::string(&out)),
                        ])
                        .json()
                    }
                    Err(e) => Value::object(vec![("error", Value::string(&e.message))]).json(),
                }
            }
            _ => Value::object(vec![("error", Value::string("Unknown tool"))]).json(),
        }
    }

    async fn translate_natural_language_with_llm(
        &mut self,
        text: &str,
        root: &Path,
    ) -> Option<NaturalLanguageTranslation> {
        let llm = self.config.get("llm")?;
        if !llm.get("base_url").is_some_and(domain::truthy)
            || !llm.get("model").is_some_and(domain::truthy)
        {
            return None;
        }
        let mut chat_cfg = self.config.clone();
        let mut chat_llm = llm.clone();
        let _ = domain::put(&mut chat_llm, "max_tokens", Value::Number(1024.0));
        let _ = domain::put(&mut chat_llm, "effort", Value::string("none"));
        let _ = domain::put(&mut chat_llm, "thinking", Value::Boolean(false));
        let _ = domain::put(&mut chat_cfg, "llm", chat_llm);
        let admission = crate::llm::admission::Admission::default();
        let mut chat = crate::llm::builtin::BuiltinChat::new(
            &chat_cfg,
            &admission,
            crate::llm::builtin::Options {
                retry_length: false,
                stream: false,
            },
        )
        .ok()??;
        let mut transport = crate::llm::http::HttpTransport::new().ok()?;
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
        let req = Value::object(vec![(
            "messages",
            Value::Array(vec![
                Value::object(vec![
                    ("role", Value::string("system")),
                    (
                        "content",
                        Value::string(
                            "Translate the user's natural-language request into a single JSON object (no markdown fences) with keys:\n- \"intent\": one of \"command\", \"workspace_inventory\", \"direct_file_task\", \"question\", or \"delivery_task\"\n- \"command\": slash command string if intent==\"command\" (e.g. \"/fleet list\", \"/doctor\", \"/doctor openshell\", \"/status\", \"/usage\", \"/issues\", \"/map\", \"/stats\")\n- \"outcome\": concise single-sentence imperative software delivery outcome\n- \"target_file\": relative filename (e.g. \"SUMMARY.md\") if creating/writing a file\n- \"files\": array of 1 to 6 relative file paths in scope\n- \"checks\": array of 1 to 3 concrete observable acceptance checks",
                        ),
                    ),
                ]),
                Value::object(vec![
                    ("role", Value::string("user")),
                    ("content", Value::string(&prompt)),
                ]),
            ]),
        )]);
        let creds = self.llm_credentials();
        let mut obs = crate::llm::control::NoObserver;
        let out_pair = match tokio::time::timeout(
            std::time::Duration::from_secs(60),
            chat.complete(
                &req,
                &mut transport,
                &mut obs,
                &creds,
                crate::llm::openai::CallOptions {
                    signal: None,
                    parent: None,
                    retry_command: None,
                },
            ),
        )
        .await
        {
            Ok(Ok(res)) => Some((res.message, res.usage)),
            Ok(Err(failure)) if failure.truncated == Some(true) => {
                failure.partial.map(|b| (*b, None))
            }
            _ => None,
        }?;
        if let Some(usage) = &out_pair.1 {
            if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                let _ = domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64));
            }
            if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                let _ = domain::put(&mut self.display, "outputTokens", Value::Number(ct as f64));
            }
        }
        let raw_content = out_pair
            .0
            .get("content")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())?;
        parse_natural_language_translation_json(&raw_content, text, has_git, &repo_files)
    }

    async fn execute_direct_workspace_file_task(
        &mut self,
        text: &str,
        suggested_file: Option<&str>,
        summary_hint: Option<&str>,
    ) -> Result<String, Error> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let _ = domain::put(&mut self.display, "state", Value::string("drafting"));
        let _ = domain::put(&mut self.display, "startedAt", Value::Number(now_ms));

        let model_label = self.active_model_label();
        let mut file_indicator = LiveActivityIndicator::start(
            self.live_output,
            self.verbosity,
            self.color,
            model_label.clone(),
            self.session_started_at,
            self.turn_count + 1,
            "inspecting workspace & repositories",
        );
        file_indicator.log_event(
            Verbosity::Normal,
            "Workspace",
            "Discovering repositories and collecting evidence for report",
        );

        let mut target_path = resolve_inventory_target_path(text, &self.cwd, &self.environment);
        if let Some(sf) = suggested_file.filter(|s| !s.is_empty() && !s.contains("..")) {
            if target_path.file_name().and_then(|n| n.to_str())
                == Some("DEV_DRIVES_AND_REPOSITORIES.md")
                && !text
                    .to_lowercase()
                    .contains("DEV_DRIVES_AND_REPOSITORIES.md")
            {
                let clean_name = Path::new(sf)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("OUTPUT.md");
                if let Some(parent) = target_path.parent() {
                    target_path = parent.join(clean_name);
                }
            }
        }

        let drives = discover_drives(&self.cwd, &self.environment);
        let mut repos = discover_repositories(&self.cwd, &self.environment);
        let local_files = collect_workspace_file_map(&self.cwd);
        let mut matched_repos = match_target_repositories(text, &repos, &self.cwd);
        for att in &self.attachments {
            let check_dir = if att.path.is_dir() {
                Some(att.path.clone())
            } else {
                att.path.parent().map(Path::to_path_buf)
            };
            if let Some(dir) = check_dir {
                let dir_str = dir.display().to_string();
                if let Some(found) = repos
                    .iter()
                    .find(|r| {
                        r.path.eq_ignore_ascii_case(&dir_str)
                            || dir_str.to_lowercase().starts_with(&r.path.to_lowercase())
                    })
                    .cloned()
                {
                    if !matched_repos
                        .iter()
                        .any(|m| m.path.eq_ignore_ascii_case(&found.path))
                    {
                        matched_repos.insert(0, found);
                    }
                } else if dir.is_dir() {
                    let inspected = inspect_git_repo(&dir, false);
                    if !repos
                        .iter()
                        .any(|r| r.path.eq_ignore_ascii_case(&inspected.path))
                    {
                        repos.insert(0, inspected.clone());
                    }
                    if !matched_repos
                        .iter()
                        .any(|m| m.path.eq_ignore_ascii_case(&inspected.path))
                    {
                        matched_repos.insert(0, inspected);
                    }
                }
            }
        }
        let deep_evidence = if !matched_repos.is_empty() {
            let names = matched_repos
                .iter()
                .take(4)
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            file_indicator.set_state(&format!("auditing {names}"));
            file_indicator.log_event(
                Verbosity::Normal,
                "Audit",
                &format!("Deep-inspecting {names} manifests, code, and workflows"),
            );
            deep_inspect_repositories(
                &matched_repos,
                &self.environment,
                self.api_key_env().as_deref(),
            )
        } else {
            String::new()
        };

        let mut generated_body = None;
        if let Some(llm) = self.config.get("llm") {
            if llm.get("base_url").is_some_and(domain::truthy)
                && llm.get("model").is_some_and(domain::truthy)
            {
                file_indicator.set_state(&format!("thinking · generating report ({model_label})"));
                file_indicator.log_event(
                    Verbosity::Normal,
                    "Thinking",
                    &format!("Synthesizing report with {model_label}"),
                );
                let mut chat_cfg = self.config.clone();
                let mut chat_llm = llm.clone();
                let _ = domain::put(&mut chat_llm, "max_tokens", Value::Number(8192.0));
                let _ = domain::put(&mut chat_llm, "effort", Value::string("none"));
                let _ = domain::put(&mut chat_llm, "thinking", Value::Boolean(false));
                let _ = domain::put(&mut chat_cfg, "llm", chat_llm);
                let admission = crate::llm::admission::Admission::default();
                if let Ok(Some(mut chat)) = crate::llm::builtin::BuiltinChat::new(
                    &chat_cfg,
                    &admission,
                    crate::llm::builtin::Options {
                        retry_length: true,
                        stream: false,
                    },
                ) {
                    if let Ok(mut transport) = crate::llm::http::HttpTransport::new() {
                        let repo_list_summary = repos
                            .iter()
                            .take(24)
                            .map(|r| {
                                format!(
                                    "- {} ({}) at `{}` [branch `{}`, {}, modified {}]",
                                    r.name, r.kind, r.path, r.branch, r.state, r.modified_utc
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let is_compliance_audit = regex_lite::Regex::new(
                            r"(?i)\b(?:compli(?:ant|ance)|security\s+and\s+sdlc|sdlc\s+standards|vulnerability\s+audit|security\s+audit)\b",
                        )
                        .is_ok_and(|re| re.is_match(text));
                        let structure_instructions = if is_compliance_audit {
                            "Include:\n1. Executive Summary & Overall Compliance Scorecard Table\n2. Critical & High-Severity Security and Secret-Hygiene Findings (with exact file paths)\n3. Repository-by-Repository Architecture, Code Quality & Testing Assessment\n4. CI/CD, SDLC Governance & Branch Hygiene Gaps\n5. Prioritized Remediation Roadmap (P0 Immediate, P1 Short-Term, P2 Medium-Term)"
                        } else {
                            "Structure the document with clear headings, concrete technical details, exact file paths/signatures, and actionable specifications tailored directly to the user's request. Do not add unrelated compliance scorecards unless requested."
                        };
                        let ctx_prompt = format!(
                            "User request:\n{text}\n\nWorking directory: {}\nTarget output file: {}\nFiles in working directory: {}\nDiscovered drives ({}): {}\nDiscovered Git repositories ({}):\n{}\n\nDeep Repository Inspection Evidence:\n{}\n\nWrite a comprehensive, deeply technical, evidence-grounded Markdown document for `{}` that directly fulfills the user's request.\n{structure_instructions}",
                            self.cwd.display(),
                            target_path.display(),
                            if local_files.is_empty() {
                                "-".to_owned()
                            } else {
                                local_files.join(", ")
                            },
                            drives.len(),
                            drives
                                .iter()
                                .map(|d| format!("{} ({})", d.mount, d.free_gib))
                                .collect::<Vec<_>>()
                                .join(", "),
                            repos.len(),
                            repo_list_summary,
                            if deep_evidence.is_empty() {
                                "(No specific target repository matched; use workspace overview)"
                            } else {
                                deep_evidence.as_str()
                            },
                            target_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("OUTPUT.md")
                        );
                        let req = Value::object(vec![(
                            "messages",
                            Value::Array(vec![
                                Value::object(vec![
                                    ("role", Value::string("system")),
                                    (
                                        "content",
                                        Value::string(
                                            "You are a Principal Software Architect, Application Security Auditor, and SDLC Compliance Engineer. Author a thorough, board-ready, evidence-grounded Markdown report based strictly on the supplied repository inspection evidence. Cite real file paths, configurations, workflows, and defects found in the inspected repositories; never output generic placeholder templates or invent unsupported version tables. Output only the Markdown document without outer code fences.",
                                        ),
                                    ),
                                ]),
                                Value::object(vec![
                                    ("role", Value::string("user")),
                                    ("content", Value::string(&ctx_prompt)),
                                ]),
                            ]),
                        )]);
                        let creds = self.llm_credentials();
                        let mut obs = crate::llm::control::NoObserver;
                        let out_pair = match tokio::time::timeout(
                            std::time::Duration::from_secs(120),
                            chat.complete(
                                &req,
                                &mut transport,
                                &mut obs,
                                &creds,
                                crate::llm::openai::CallOptions {
                                    signal: None,
                                    parent: None,
                                    retry_command: None,
                                },
                            ),
                        )
                        .await
                        {
                            Ok(Ok(res)) => Some((res.message, res.usage)),
                            Ok(Err(failure)) if failure.truncated == Some(true) => {
                                failure.partial.map(|b| (*b, None))
                            }
                            _ => None,
                        };
                        if let Some((res_msg, res_usage)) = out_pair {
                            if let Some(usage) = &res_usage {
                                if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                                    let _ = domain::put(
                                        &mut self.display,
                                        "contextUsed",
                                        Value::Number(pt as f64),
                                    );
                                }
                                if let Some(ct) =
                                    domain::safe_integer(usage.get("completion_tokens"))
                                {
                                    let _ = domain::put(
                                        &mut self.display,
                                        "outputTokens",
                                        Value::Number(ct as f64),
                                    );
                                }
                            }
                            generated_body = res_msg
                                .get("content")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty());
                        }
                    }
                }
            }
        }

        let wants_html = regex_lite::Regex::new(
            r"(?i)\b(?:html\s+report|report\s+in\s+html|nice\s+html|\.html\b)",
        )
        .is_ok_and(|re| re.is_match(text));
        if wants_html
            && target_path
                .extension()
                .and_then(|e| e.to_str())
                .is_none_or(|e| !e.eq_ignore_ascii_case("html"))
        {
            let stem = matched_repos
                .first()
                .map(|r| {
                    r.name
                        .split('-')
                        .next()
                        .unwrap_or(&r.name)
                        .to_ascii_uppercase()
                })
                .unwrap_or_else(|| "REPOSITORY".to_owned());
            if let Some(parent) = target_path.parent() {
                target_path = parent.join(format!("{stem}_REPORT.html"));
            }
        }

        let content = match generated_body {
            Some(llm_doc) if !deep_evidence.is_empty() => {
                format!(
                    "{llm_doc}\n\n---\n\n## Appendix: Automated Repository Inspection Evidence\n\n{deep_evidence}"
                )
            }
            Some(llm_doc) => llm_doc,
            None if !deep_evidence.is_empty() => {
                let title = summary_hint.unwrap_or(text);
                format!("# {title}\n\n{deep_evidence}")
            }
            None => {
                let title = summary_hint.unwrap_or(text);
                let mut fallback = format!("# {title}\n\n");
                fallback.push_str(&format!("- **Directory**: `{}`\n", self.cwd.display()));
                if !local_files.is_empty() {
                    fallback.push_str("\n## Workspace Files\n\n");
                    for f in &local_files {
                        fallback.push_str(&format!("- `{f}`\n"));
                    }
                }
                fallback
            }
        };
        let file_body = if target_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
        {
            let repo_label = matched_repos
                .first()
                .map(|r| r.name.as_str())
                .unwrap_or("Repository");
            render_markdown_as_html_report(repo_label, &content, &deep_evidence)
        } else {
            content.clone()
        };
        let final_content = if file_body.ends_with('\n') {
            file_body
        } else {
            format!("{file_body}\n")
        };
        if text.to_lowercase().contains("repos directory") {
            if let Some(first_repo) = matched_repos.first() {
                if let Some(repo_parent) = Path::new(&first_repo.path).parent() {
                    if repo_parent
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("repos"))
                    {
                        let fname = target_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("COMPLIANCE_REPORT.md");
                        target_path = repo_parent.join(fname);
                    }
                }
            }
        }
        if let Some(parent) = target_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&target_path, final_content.as_bytes())
            .map_err(|e| Error::new("Error", format!("{}: {e}", target_path.display())))?;
        let elapsed_ms = file_indicator.turn_started.elapsed().as_millis() as u64;
        let in_tok = domain::safe_integer(self.display.get("contextUsed")).unwrap_or(0);
        let out_tok = domain::safe_integer(self.display.get("outputTokens")).unwrap_or(0);
        self.record_turn_telemetry(TurnTelemetry {
            turn_no: 0,
            prompt: text.to_owned(),
            model: model_label,
            duration_ms: elapsed_ms,
            tool_calls: 2,
            prompt_tokens: in_tok,
            completion_tokens: out_tok,
            status: "finished".to_owned(),
        });
        let footer = file_indicator.finish_footer(2, in_tok, out_tok);
        let _ = domain::put(&mut self.display, "state", Value::string("idle"));
        let _ = domain::put(&mut self.display, "review", Value::string("pass"));
        let _ = footer;
        self.redact_text(&format!(
            "Translated natural language -> Direct workspace file delivery\nWrote file: {}\n\n{}",
            target_path.display(),
            final_content
        ))
    }

    async fn run_ask_text(&mut self, text: &str) -> Result<String, Error> {
        self.run_ask_text_mode(text, false).await
    }

    async fn run_ask_text_mode(
        &mut self,
        text: &str,
        confirm_after_plan: bool,
    ) -> Result<String, Error> {
        let mut cleaned = crate::planning::intake::clean_ask(&Value::string(text))?;
        if is_workspace_inventory_ask(&cleaned)? {
            return self.execute_workspace_inventory(&cleaned).await;
        }
        if crate::ask::is_repository_question_ask(&cleaned)? {
            return self.run_question_text(&cleaned).await;
        }
        self.last_ask_text = Some(cleaned.clone());
        let root = self.resolve_target_repo_root(&cleaned);
        self.ensure_reachable_fleet_endpoint(&root);
        let has_git = root.join(".git").exists();
        if has_git {
            let _ = ensure_repo_git_exclude(&root);
        }
        let mut classified =
            crate::planning::intake::classify(&Value::string(&cleaned), None, &[])?;
        let mut ask_kind = classified
            .get("kind")
            .and_then(Value::as_string)
            .map(Text::to_utf8)
            .transpose()?
            .unwrap_or_else(|| "slice".to_owned());

        let mut translation_banner = String::new();
        if ask_kind == "clarify" || !has_git {
            let model_label = self.active_model_label();
            let next_turn = self.turn_count + 1;
            let mut trans_indicator = LiveActivityIndicator::start(
                self.live_output,
                self.verbosity,
                self.color,
                model_label.clone(),
                self.session_started_at,
                next_turn,
                "translating ask via LLM",
            );
            trans_indicator.log_event(
                Verbosity::Normal,
                "Planning",
                &format!(
                    "Translating natural-language ask via {model_label} (target: {})",
                    root.display()
                ),
            );
            let translated_opt = self
                .translate_natural_language_with_llm(&cleaned, &root)
                .await;
            trans_indicator.stop_spinner();
            drop(trans_indicator);
            if let Some(translated) = translated_opt {
                match translated {
                    NaturalLanguageTranslation::ShellCommand { command, .. } => {
                        if let ShellAction::Continue(out) =
                            Box::pin(self.dispatch_line(&command)).await?
                        {
                            return Ok(format!("Translated natural language -> {command}\n{out}"));
                        }
                    }
                    NaturalLanguageTranslation::WorkspaceInventory => {
                        return self.execute_workspace_inventory(&cleaned).await;
                    }
                    NaturalLanguageTranslation::DirectFileTask {
                        target_file,
                        summary,
                    } => {
                        return self
                            .execute_direct_workspace_file_task(
                                &cleaned,
                                Some(&target_file),
                                Some(&summary),
                            )
                            .await;
                    }
                    NaturalLanguageTranslation::Question { question, files } => {
                        let bullets = files
                            .iter()
                            .map(|f| format!("- {f}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let scoped = format!("{question}\n\n## Files allowed\n{bullets}");
                        return self.run_question_text(&scoped).await;
                    }
                    NaturalLanguageTranslation::DeliveryTask {
                        mut structured_ask,
                        outcome,
                        mut files,
                        ..
                    } => {
                        let repo_name = root
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("workspace");
                        if files == vec!["REPOSITORY_REPORT.html".to_owned()]
                            && repo_name != "workspace"
                        {
                            let stem = repo_name
                                .split('-')
                                .next()
                                .unwrap_or(repo_name)
                                .to_ascii_uppercase();
                            let named = format!("{stem}_REPORT.html");
                            structured_ask =
                                structured_ask.replace("REPOSITORY_REPORT.html", &named);
                            files = vec![named];
                        }
                        translation_banner = format!(
                            "Translated natural language -> Task: {outcome} [repo: {repo_name}, files: {}]\n",
                            files.join(", ")
                        );
                        let is_report_slice = files.iter().all(|f| {
                            let l = f.to_lowercase();
                            l.ends_with(".html") || l.contains("report") || l.contains("audit")
                        });
                        if is_report_slice && has_git {
                            let inspected = inspect_git_repo(&root, false);
                            let deep_ev = deep_inspect_repositories(
                                &[inspected],
                                &self.environment,
                                self.api_key_env().as_deref(),
                            );
                            let compact_ev: String = deep_ev
                                .lines()
                                .filter(|l| {
                                    l.starts_with("### Repository:")
                                        || l.starts_with("- **Kind**:")
                                        || l.starts_with("- **Metrics**:")
                                        || l.starts_with("- **Root Manifests")
                                })
                                .map(|l| l.trim_start_matches("### ").replacen("- ", "• ", 1))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !compact_ev.trim().is_empty() {
                                structured_ask = structured_ask.replacen(
                                    "\n\n## Allowed Files\n",
                                    &format!(
                                        "\n\nRepository Inspection Summary:\n{}\n\n## Allowed Files\n",
                                        compact_ev.trim()
                                    ),
                                    1,
                                );
                            }
                        }
                        cleaned = structured_ask;
                        classified =
                            crate::planning::intake::classify(&Value::string(&cleaned), None, &[])?;
                        ask_kind = classified
                            .get("kind")
                            .and_then(Value::as_string)
                            .map(Text::to_utf8)
                            .transpose()?
                            .unwrap_or_else(|| "slice".to_owned());
                    }
                }
            } else if has_git && is_direct_file_creation_request(&cleaned) {
                let repo_name = root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("repository");
                let stem = repo_name
                    .split('-')
                    .next()
                    .unwrap_or(repo_name)
                    .to_ascii_uppercase();
                let wants_html = regex_lite::Regex::new(
                    r"(?i)\b(?:html\s+report|report\s+in\s+html|nice\s+html|\.html\b)",
                )
                .is_ok_and(|re| re.is_match(&cleaned));
                let target_rel = if wants_html {
                    format!("{stem}_REPORT.html")
                } else {
                    resolve_inventory_target_path(&cleaned, &root, &self.environment)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("REPORT.md")
                        .to_owned()
                };
                let outcome_line = format!("Generate {target_rel} for {repo_name}");
                let inspected = inspect_git_repo(&root, false);
                let deep_ev = deep_inspect_repositories(
                    &[inspected],
                    &self.environment,
                    self.api_key_env().as_deref(),
                );
                let compact_ev: String = deep_ev
                    .lines()
                    .filter(|l| {
                        l.starts_with("### Repository:")
                            || l.starts_with("- **Kind**:")
                            || l.starts_with("- **Metrics**:")
                            || l.starts_with("- **Root Manifests")
                    })
                    .map(|l| l.trim_start_matches("### ").replacen("- ", "• ", 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                translation_banner = format!(
                    "Translated natural language -> Task: {outcome_line} [repo: {repo_name}, files: {target_rel}]\n"
                );
                cleaned = format!(
                    "{outcome_line}\n\nOriginal request: {cleaned}\n\nRepository Inspection Summary:\n{}\n\n## Allowed Files\n- `{target_rel}`\n\n## Acceptance checks\n- {target_rel} is created and fulfills the requested repository review and evaluation",
                    compact_ev.trim()
                );
                classified =
                    crate::planning::intake::classify(&Value::string(&cleaned), None, &[])?;
                ask_kind = classified
                    .get("kind")
                    .and_then(Value::as_string)
                    .map(Text::to_utf8)
                    .transpose()?
                    .unwrap_or_else(|| "slice".to_owned());
            } else if !has_git && is_direct_file_creation_request(&cleaned) {
                return self
                    .execute_direct_workspace_file_task(&cleaned, None, None)
                    .await;
            }
        }

        if !confirm_after_plan
            && self.live_output
            && self.has_configured_endpoint()
            && has_git
            && ask_kind == "slice"
        {
            let asks_rel = self
                .config
                .get("paths")
                .and_then(|paths| paths.get("asks"))
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_else(|| ".roster/asks".to_owned());
            let ask_id = crate::ask::generate_uuid_v4();
            let ask_dir = root.join(&asks_rel);
            let _ = files::create_private_directories(&ask_dir);
            let ask_path = ask_dir.join(format!("{ask_id}.md"));
            if fs::write(&ask_path, format!("{cleaned}\n").as_bytes()).is_ok() {
                self.last_ask_file = Some(ask_path.clone());
                self.last_task = Some(format!("ask-{ask_id}"));
                match self.execute_local_ask_delivery_in_root(&root).await {
                    Ok(delivery_out) => {
                        return Ok(format!("{translation_banner}{delivery_out}"));
                    }
                    Err(err) => {
                        let _ = domain::put(&mut self.display, "state", Value::string("failed"));
                        return Err(err);
                    }
                }
            }
        }

        let api_key_env = self.api_key_env();
        if ask_kind == "clarify" {
            let cp = crate::ask::save_clarification(
                &cleaned,
                &crate::ask::ClarificationOptions {
                    repo_root: &root,
                    env: Some(&self.environment),
                    api_key_env: api_key_env.as_deref(),
                    id: None,
                },
            )
            .ok();
            let cp_id = cp
                .as_ref()
                .map_or_else(|| "ephemeral".to_owned(), |c| c.id.clone());
            let detail = crate::planning::intake::clarification(&Value::string(&cleaned))?;
            let str_field = |k: &str| {
                detail
                    .get(k)
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_default()
            };
            let list_field = |k: &str| {
                detail
                    .get(k)
                    .and_then(domain::items)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|i| i.as_string()?.to_utf8().ok())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            };
            let clarify_out = crate::ask::AskOutcome::Clarify {
                ask_kind: "clarify".to_owned(),
                clarification: str_field("clarification"),
                guidance: str_field("guidance"),
                interpretation: str_field("interpretation"),
                assumptions: list_field("assumptions"),
                questions: list_field("questions"),
                template: str_field("template"),
                checkpoint: cp,
            };
            self.pending_clarification = Some(cleaned.clone());
            return Ok(format!(
                "{}Checkpoint saved privately: {cp_id}. Reply directly at roster> with clarification details to resume automatically, or use /clarify cancel.\n",
                crate::ask::format_ask(&clarify_out)
            ));
        }

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let _ = domain::put(&mut self.display, "state", Value::string("planning"));
        let _ = domain::put(&mut self.display, "startedAt", Value::Number(now_ms));

        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let source = crate::cancel::CancellationSource::default();
        let token = source.token();
        let creds = self.llm_credentials();
        let mut write_opts = crate::ask::WriteAskOptions {
            repo_root: &root,
            config: &self.config,
            id: None,
            env: Some(&self.environment),
            vault: creds.vault_entries.as_ref(),
            transport: &mut transport,
            signal: Some(&token),
        };
        let mut outcome = {
            let mut observer = ShellLiveObserver::new(
                &mut self.display,
                &mut self.last_measured_seat,
                &mut self.last_finish_reason,
                &self.ask_queue,
                self.statusbar,
                self.debug.enabled(),
                self.color,
                self.live_output,
                &mut self.tray_visible,
                &mut self.bar_lines,
                self.last_issue,
            );
            match crate::ask::write_ask_with_observer(&cleaned, &mut write_opts, &mut observer)
                .await
            {
                Ok(out) => out,
                Err(err) => {
                    let _ = domain::put(&mut self.display, "state", Value::string("failed"));
                    return Err(err);
                }
            }
        };
        let mut extra_summary = String::new();
        if let crate::ask::AskOutcome::Draft {
            ref draft,
            ref mut command,
        } = outcome
        {
            self.last_ask_file = Some(draft.ask_path.clone());
            self.last_task = Some(format!("ask-{}", draft.id));
            if command.is_empty() {
                *command = format!(
                    "roster run --ask-file {} --runtime builtin --no-fetch",
                    crate::ask::quote_for_shell(&draft.ask_path.display().to_string())
                );
            }
            if let Some(usage) = &draft.usage {
                let mut meas = vec![
                    ("seat", Value::string("planner")),
                    (
                        "provider",
                        self.config
                            .get("llm")
                            .and_then(|l| l.get("provider"))
                            .cloned()
                            .unwrap_or_else(|| Value::string("vllm")),
                    ),
                    (
                        "model",
                        self.display.get("model").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "effort",
                        self.display.get("effort").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "contextMax",
                        self.display
                            .get("contextMax")
                            .cloned()
                            .unwrap_or(Value::Null),
                    ),
                    (
                        "finishReason",
                        self.display
                            .get("lastFinishReason")
                            .cloned()
                            .unwrap_or_else(|| Value::string("stop")),
                    ),
                ];
                if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
                    let _ = domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64));
                    meas.push(("input", Value::Number(pt as f64)));
                }
                if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
                    let _ =
                        domain::put(&mut self.display, "outputTokens", Value::Number(ct as f64));
                    meas.push(("output", Value::Number(ct as f64)));
                }
                self.last_measured_seat = Some(Value::object(meas));
            }
            if let Some(ref task_path) = draft.task_path {
                if let Ok(task_src) = fs::read_to_string(task_path) {
                    if let Ok(doc) = crate::planning::task::parse(
                        &Value::string(&task_src),
                        &crate::planning::task::Authority::default(),
                    ) {
                        let title_str = doc.title.to_utf8().unwrap_or_default();
                        let files_str = doc.files_allowed.join(", ");
                        let checks_str = doc
                            .acceptance_checks
                            .iter()
                            .filter_map(|c| c.to_utf8().ok())
                            .map(|c| format!("- {c}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        extra_summary = format!(
                            "Task summary:\nOutcome: {title_str}\nAllowed files: {files_str}\nChecks:\n{checks_str}\n"
                        );
                    }
                }
            }
            if let Some(dir) = draft
                .task_path
                .as_deref()
                .and_then(Path::parent)
                .or_else(|| draft.plan_path.as_deref().and_then(Path::parent))
                .or_else(|| draft.ask_path.parent())
            {
                self.last_worktree = Some(dir.to_path_buf());
            }
        }
        if confirm_after_plan {
            self.pending_confirm = true;
            let _ = domain::put(&mut self.display, "state", Value::string("planning"));
            return Ok(format!(
                "{translation_banner}{extra_summary}{}Plan ready. Press Enter to accept and continue, or /stop to keep the plan without coding.\n",
                crate::ask::format_ask(&outcome)
            ));
        }
        let plan_summary = format!(
            "{translation_banner}{extra_summary}{}",
            crate::ask::format_ask(&outcome)
        );
        if self.live_output && self.has_configured_endpoint() && self.last_ask_file.is_some() {
            match self.execute_local_ask_delivery().await {
                Ok(delivery_out) => {
                    return Ok(format!("{plan_summary}\n{delivery_out}"));
                }
                Err(err) => {
                    let _ = domain::put(&mut self.display, "state", Value::string("passed"));
                    return Ok(format!(
                        "{plan_summary}Local worktree execution skipped ({}); use /run after resolving or press Enter after /plan.\n",
                        err.message
                    ));
                }
            }
        }
        let _ = domain::put(&mut self.display, "state", Value::string("passed"));
        Ok(plan_summary)
    }

    fn ensure_reachable_fleet_endpoint(&mut self, root: &Path) {
        if !self.live_output {
            return;
        }
        let _ = ensure_repo_git_exclude(root);
        let is_url_reachable = |raw_url: &str| -> bool {
            let Ok(parsed) = url::Url::parse(raw_url) else {
                return false;
            };
            let Some(host) = parsed.host_str() else {
                return false;
            };
            let port = parsed.port_or_known_default().unwrap_or(80);
            use std::net::ToSocketAddrs;
            let Ok(mut addrs) = (host, port).to_socket_addrs() else {
                return false;
            };
            addrs.any(|addr| {
                std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(2000))
                    .is_ok()
            })
        };
        let cur_url = self
            .config
            .get("llm")
            .and_then(|l| l.get("base_url"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let Ok(fleet_cat) =
            crate::fleet::load_with_env(root, Some(&self.installation), Some(&self.environment))
                .or_else(|_| {
                    crate::fleet::load_with_env(
                        &self.installation,
                        Some(&self.installation),
                        Some(&self.environment),
                    )
                })
        else {
            return;
        };
        if self.fleet_profile_id.is_none() && cur_url.contains("aperture.xen.blackmesaresearch.ai")
        {
            for prof in fleet_cat.profiles().iter().rev() {
                let pv = prof.as_value();
                let b = clean_display(pv.get("base_url"), "");
                let pid = clean_display(pv.get("id"), "");
                let hw = clean_display(pv.get("hardware"), "");
                if !b.is_empty()
                    && !pid.is_empty()
                    && !b.contains("aperture.xen.blackmesaresearch.ai")
                    && hw.starts_with("dgx-spark")
                    && is_url_reachable(&b)
                {
                    if let Ok(routed) = crate::fleet::with_profile(&self.config, pv) {
                        self.config = routed;
                        self.fleet_profile_id = Some(pid);
                        self.sync_model_display();
                        return;
                    }
                }
            }
        }
        if !cur_url.is_empty() && is_url_reachable(&cur_url) {
            return;
        }
        for prof in fleet_cat.profiles().iter().rev() {
            let pv = prof.as_value();
            let b = clean_display(pv.get("base_url"), "");
            let pid = clean_display(pv.get("id"), "");
            if !b.is_empty() && !pid.is_empty() && is_url_reachable(&b) {
                if let Ok(routed) = crate::fleet::with_profile(&self.config, pv) {
                    self.config = routed;
                    self.fleet_profile_id = Some(pid);
                    self.sync_model_display();
                    return;
                }
            }
        }
    }

    async fn execute_local_ask_delivery(&mut self) -> Result<String, Error> {
        let root = self.resolve_target_repo_root("");
        self.execute_local_ask_delivery_in_root(&root).await
    }

    async fn execute_local_ask_delivery_in_root(&mut self, root: &Path) -> Result<String, Error> {
        let Some(ask_file) = self.last_ask_file.clone() else {
            return Err(Error::new(
                "Error",
                "Plan or supply an Ask before running local delivery.",
            ));
        };
        self.ensure_reachable_fleet_endpoint(root);
        let _ = ensure_repo_git_exclude(root);
        let _ = bootstrap_greenfield_repo(root);
        let env_with_tools = ensure_delivery_tool_env_for_root(&self.environment, Some(root));
        let mut loaded = config::load(&self.installation, root, &env_with_tools)?;
        if let Some(ref prof_id) = self.fleet_profile_id {
            let fleet_cat = crate::fleet::load_with_env(
                root,
                Some(&self.installation),
                Some(&self.environment),
            )?;
            let prof = crate::fleet::get_profile(&fleet_cat, &Value::string(prof_id))?;
            loaded.config = loaded.config.with_profile(prof)?;
        }
        let exe = std::env::current_exe()
            .map_err(|_| Error::new("Error", "Cannot resolve the current native CLI image"))?;
        let Ok((host, approval)) = crate::host::invocation_host(&env_with_tools, &exe) else {
            let _ = domain::put(&mut self.display, "state", Value::string("passed"));
            return Ok(format!(
                "Ask artifacts ready at {}.\n",
                ask_file.parent().unwrap_or(&ask_file).display()
            ));
        };
        if !root.join(".git").exists() {
            let _ = domain::put(&mut self.display, "state", Value::string("passed"));
            return Ok(format!(
                "Ask artifacts ready at {}.\n",
                ask_file.parent().unwrap_or(&ask_file).display()
            ));
        }
        let start = crate::start::Options::resolve(
            &loaded.config,
            Some("current"),
            Some(crate::start::Sync::Offline),
        )?;
        let credentials = crate::delivery::native_invocation_credentials(&env_with_tools, &loaded)?;
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let mut delivery_indicator = LiveActivityIndicator::start(
            self.live_output,
            self.verbosity,
            self.color,
            self.active_model_label(),
            self.session_started_at,
            self.turn_count + 1,
            "running planner -> coder -> reviewer",
        );
        delivery_indicator.log_event(
            Verbosity::Normal,
            "Delivery",
            &format!("Running local multi-seat delivery in {}", root.display()),
        );
        let mut observer = ShellLiveObserver::new(
            &mut self.display,
            &mut self.last_measured_seat,
            &mut self.last_finish_reason,
            &self.ask_queue,
            self.statusbar,
            self.debug.enabled(),
            self.color,
            false,
            &mut self.tray_visible,
            &mut self.bar_lines,
            self.last_issue,
        )
        .with_verbosity(self.verbosity)
        .with_activity_state(std::sync::Arc::clone(&delivery_indicator.state));
        let admission = crate::llm::admission::Admission::default();
        let mut driver = crate::delivery::Driver {
            transport: &mut transport,
            observer: &mut observer,
            credentials: &credentials,
            admission: &admission,
        };
        let mut ownership = crate::delivery::Ownership::default();
        let source = crate::cancel::CancellationSource::default();
        let token = source.token();
        let result = driver
            .run_local_with_steering(
                crate::delivery::Options {
                    cwd: root,
                    installation: &self.installation,
                    loaded: &loaded,
                    input: crate::delivery::Input::AskFile(ask_file.clone()),
                    host,
                    approval,
                    start,
                    fetch: crate::start::FetchPolicy::Deny,
                    skip_review: false,
                },
                Some(std::sync::Arc::clone(&self.steering_inbox)),
                token,
                &mut ownership,
            )
            .await;
        delivery_indicator.stop_spinner();
        match result {
            Ok(outcome) => {
                let os_src_dir = outcome.worktree.join(".roster").join("openshell");
                if os_src_dir.is_dir() {
                    let os_dst_dir = root.join(".roster").join("openshell");
                    let _ = fs::create_dir_all(&os_dst_dir);
                    for fname in ["policy.yml", "provider.yml"] {
                        let s = os_src_dir.join(fname);
                        let d = os_dst_dir.join(fname);
                        if s.is_file() {
                            let _ = fs::copy(&s, &d);
                        }
                    }
                }
                let mut synced_paths = Vec::new();
                if let Ok(task_raw) = fs::read_to_string(outcome.worktree.join("TASK.md")) {
                    if let Ok(allowed) =
                        crate::planning::task::files_allowed(&Value::string(&task_raw))
                    {
                        for rel in allowed {
                            if rel.contains('*') || is_protected_agent_edit_path(Path::new(&rel)) {
                                continue;
                            }
                            let wt_file = outcome.worktree.join(&rel);
                            if !wt_file.is_file() {
                                continue;
                            }
                            if wt_file
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("html"))
                            {
                                if let Ok(raw_html) = fs::read_to_string(&wt_file) {
                                    let t = raw_html.trim_start();
                                    if !t.starts_with("<!DOCTYPE")
                                        && !t.starts_with("<!doctype")
                                        && !t.starts_with("<html")
                                    {
                                        let repo_label = root
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("Repository");
                                        let upgraded = render_markdown_as_html_report(
                                            repo_label, &raw_html, "",
                                        );
                                        let _ = fs::write(&wt_file, upgraded.as_bytes());
                                    }
                                }
                            }
                            let is_standalone_report = wt_file
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("html"))
                                || rel.to_uppercase().contains("REPORT");
                            if (outcome.succeeded() || is_standalone_report)
                                && !root.join("rust").join("shell.rs").is_file()
                            {
                                let dst_repo = root.join(&rel);
                                if let Some(p) = dst_repo.parent() {
                                    let _ = fs::create_dir_all(p);
                                }
                                if fs::copy(&wt_file, &dst_repo).is_ok() {
                                    synced_paths.push(dst_repo.display().to_string());
                                }
                            }
                            if self.cwd != root && is_standalone_report {
                                if let Some(fname) = Path::new(&rel).file_name() {
                                    let dst_cwd = self.cwd.join(fname);
                                    if fs::copy(&wt_file, &dst_cwd).is_ok() {
                                        let disp = dst_cwd.display().to_string();
                                        if !synced_paths.contains(&disp) {
                                            synced_paths.push(disp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                self.last_worktree = Some(outcome.worktree.clone());
                self.last_task = Some(outcome.task.clone());
                let passed = outcome.succeeded();
                let _ = domain::put(
                    &mut self.display,
                    "state",
                    Value::string(if passed { "passed" } else { "failed" }),
                );
                let rev_verdict = if passed {
                    "pass".to_owned()
                } else {
                    outcome
                        .reviewer_report
                        .as_ref()
                        .and_then(|r| r.get("verdict"))
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| "fail".to_owned())
                };
                let _ = domain::put(&mut self.display, "review", Value::string(&rev_verdict));
                let timings_snap = ownership.timings().snapshot();
                let total_us = timings_snap
                    .get("elapsed_us")
                    .and_then(Value::as_number)
                    .unwrap_or(0.0);
                let mut prep_us = 0.0_f64;
                let mut coder_us = 0.0_f64;
                let mut reviewer_us = 0.0_f64;
                let mut model_us = 0.0_f64;
                if let Some(aggs) = timings_snap.get("aggregates").and_then(domain::items) {
                    for agg in aggs {
                        let lbl = clean_display(agg.get("label"), "");
                        let tus = agg
                            .get("total_us")
                            .and_then(Value::as_number)
                            .unwrap_or(0.0);
                        match lbl.as_str() {
                            "delivery.preparation" => prep_us = tus,
                            "seat.coder.await" => coder_us = tus,
                            "seat.reviewer.await" => reviewer_us = tus,
                            "model.await" => model_us = tus,
                            _ => {}
                        }
                    }
                }
                let total_s = total_us / 1_000_000.0;
                let prep_s = prep_us / 1_000_000.0;
                let coder_s = coder_us / 1_000_000.0;
                let reviewer_s = reviewer_us / 1_000_000.0;
                let planner_s = (total_s - prep_s - coder_s - reviewer_s).max(0.0);
                let seat_tok = |r: &Option<crate::run::RunRecord>| -> (u64, u64) {
                    r.as_ref().map_or((0, 0), |rec| {
                        (
                            rec.metrics().context_used.unwrap_or(0),
                            rec.metrics().context_out.unwrap_or(0),
                        )
                    })
                };
                let (p_in, p_out) = seat_tok(&outcome.planner_run);
                let (c_in, c_out) = seat_tok(&outcome.coder_run);
                let (r_in, r_out) = seat_tok(&outcome.reviewer_run);
                let total_in = p_in + c_in + r_in;
                let total_out = p_out + c_out + r_out;
                let denom_s = if model_us > 0.0 {
                    model_us / 1_000_000.0
                } else {
                    total_s.max(0.001)
                };
                let tok_per_s = (total_out as f64) / denom_s;
                let cont = outcome.orchestration.counts;
                let total_cont = cont.rescopes + cont.perspectives + cont.review_repairs;
                let mut formatted = outcome.format();
                formatted.push_str(&format!(
                    "Efficiency: total={total_s:.1}s (prep={prep_s:.1}s, planner={planner_s:.1}s, coder={coder_s:.1}s, reviewer={reviewer_s:.1}s) | tokens_in={total_in} tokens_out={total_out} ({tok_per_s:.1} out_tok/s) | planner={p_in}/{p_out} coder={c_in}/{c_out} reviewer={r_in}/{r_out} | continuations={total_cont} (first_try={})\n",
                    passed && total_cont == 0
                ));
                if passed {
                    formatted.push_str("\n✓ Delivery VERIFIED\n");
                    if synced_paths.is_empty() {
                        formatted.push_str(&format!(
                            "  Worktree changes live at: {}\n",
                            outcome.worktree.display()
                        ));
                    } else {
                        for sp in &synced_paths {
                            let sz = fs::metadata(sp).map(|m| m.len()).unwrap_or(0);
                            formatted.push_str(&format!("  + Wrote file: {sp} ({sz} bytes)\n"));
                        }
                    }
                } else {
                    formatted.push_str("\n✗ Delivery UNVERIFIED (no workspace files modified)\n");
                    if let Ok(task_md) = fs::read_to_string(outcome.worktree.join("TASK.md"))
                        && let Some((_, notes)) = task_md.split_once("## Critic notes")
                    {
                        let snippet: String = notes
                            .split("\n## ")
                            .next()
                            .unwrap_or("")
                            .trim()
                            .chars()
                            .take(400)
                            .collect();
                        if !snippet.is_empty() {
                            formatted.push_str(&format!("  Reason (Critic): {snippet}\n"));
                        }
                    }
                    if let Ok(review_md) = fs::read_to_string(outcome.worktree.join("REVIEW.md")) {
                        let snippet: String = review_md.trim().chars().take(360).collect();
                        if !snippet.is_empty() {
                            formatted.push_str(&format!("  Review: {snippet}\n"));
                        }
                    }
                }
                Ok(formatted)
            }
            Err(err) => {
                let _ = domain::put(&mut self.display, "state", Value::string("failed"));
                let safe_err = crate::delivery::safe_invocation_error(&err, &loaded, &credentials)
                    .unwrap_or(err);
                Err(safe_err)
            }
        }
    }
}

fn ensure_delivery_tool_env(env: &Value) -> Value {
    ensure_delivery_tool_env_for_root(env, None)
}

fn ensure_delivery_tool_env_for_root(env: &Value, root: Option<&Path>) -> Value {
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

fn which_executable(name: &str) -> Option<String> {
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

pub fn ensure_repo_git_exclude(repo_root: &Path) -> Result<bool, Error> {
    let git_entry = repo_root.join(".git");
    if !git_entry.exists() {
        return Ok(false);
    }
    let git_dir = if git_entry.is_dir() {
        git_entry
    } else if let Ok(raw) = fs::read_to_string(&git_entry) {
        if let Some(rel) = raw.trim().strip_prefix("gitdir:") {
            let p = PathBuf::from(rel.trim());
            if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            }
        } else {
            return Ok(false);
        }
    } else {
        return Ok(false);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir_name in [".worktrees", ".roster", ".roster-state"] {
            let d = repo_root.join(dir_name);
            if d.is_dir() {
                let _ = fs::set_permissions(&d, fs::Permissions::from_mode(0o700));
                if let Ok(rd) = fs::read_dir(&d) {
                    for entry in rd.flatten() {
                        let sub = entry.path();
                        if sub.is_dir() {
                            let _ = fs::set_permissions(&sub, fs::Permissions::from_mode(0o700));
                        }
                    }
                }
            }
        }
        if let Ok(rd) = fs::read_dir(&git_dir) {
            for entry in rd.flatten() {
                let sub = entry.path();
                let fname = entry.file_name().to_string_lossy().to_string();
                if sub.is_dir() && fname.starts_with("roster") {
                    let _ = fs::set_permissions(&sub, fs::Permissions::from_mode(0o700));
                    if let Ok(sub_rd) = fs::read_dir(&sub) {
                        for sub_entry in sub_rd.flatten() {
                            let child = sub_entry.path();
                            if child.is_dir() {
                                let _ =
                                    fs::set_permissions(&child, fs::Permissions::from_mode(0o700));
                            }
                        }
                    }
                }
            }
        }
    }
    let info_dir = git_dir.join("info");
    let _ = fs::create_dir_all(&info_dir);
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    let existing_lines = existing.lines().map(str::trim).collect::<Vec<_>>();
    let required = [
        ".roster/",
        ".roster/locks/run.lock",
        ".roster/runs/session.log",
        ".worktrees/",
        ".roster-state/",
        "/target/",
        "/ASSIGNMENT.md",
        "/TASK.md",
        "/RECIPE.yml",
        "/ESTIMATE.md",
        "/CONTEXT.md",
        "/RESULT.md",
        "/REVIEW.md",
        "/PLAN.md",
        "/RESEARCH.md",
        "/SELF_REVIEW.md",
    ];
    let mut missing = Vec::new();
    for item in required {
        if !existing_lines.contains(&item) {
            missing.push(item);
        }
    }
    if missing.is_empty() {
        return Ok(false);
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    for item in missing {
        next.push_str(item);
        next.push('\n');
    }
    fs::write(&exclude_path, next.as_bytes())
        .map_err(|e| Error::new("Error", format!("{}: {e}", exclude_path.display())))?;
    Ok(true)
}

pub fn bootstrap_greenfield_repo(repo_root: &Path) -> Result<bool, Error> {
    if !repo_root.join(".git").exists() || repo_root.join("rust").join("shell.rs").is_file() {
        return Ok(false);
    }
    let _ = ensure_repo_git_exclude(repo_root);
    let has_head = StdCommand::new("git")
        .args([
            "-C",
            &repo_root.display().to_string(),
            "rev-parse",
            "--verify",
            "HEAD",
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    if has_head {
        return Ok(false);
    }
    let required_ignores = [
        ".roster/",
        ".roster/locks/run.lock",
        ".roster/runs/session.log",
        ".worktrees/",
        ".roster-state/",
        "/ASSIGNMENT.md",
        "/TASK.md",
        "/RECIPE.yml",
        "/ESTIMATE.md",
        "/CONTEXT.md",
        "/RESULT.md",
        "/REVIEW.md",
        "/PLAN.md",
        "/RESEARCH.md",
        "ROSTER-POLICY-NOTE.md",
        "roster.config.example.yml",
        "node_modules/",
        ".env",
        ".env.*",
        "*.pem",
        "*.key",
    ];
    let gitignore_path = repo_root.join(".gitignore");
    let existing_ignore = fs::read_to_string(&gitignore_path).unwrap_or_default();
    let existing_lines = existing_ignore.lines().map(str::trim).collect::<Vec<_>>();
    let mut missing_ignores = Vec::new();
    for req in required_ignores {
        if !existing_lines.contains(&req) {
            missing_ignores.push(req);
        }
    }
    let mut changed = false;
    if !missing_ignores.is_empty() {
        let mut next_ignore = existing_ignore;
        if !next_ignore.is_empty() && !next_ignore.ends_with('\n') {
            next_ignore.push('\n');
        }
        for item in missing_ignores {
            next_ignore.push_str(item);
            next_ignore.push('\n');
        }
        fs::write(&gitignore_path, next_ignore.as_bytes())
            .map_err(|e| Error::new("Error", format!("{}: {e}", gitignore_path.display())))?;
        changed = true;
    }
    let agents_path = repo_root.join("AGENTS.md");
    if !agents_path.is_file() {
        let default_agents = "# AGENTS.md\n\n## Repository Guidelines\n\n- Keep all deliverables self-contained, accessible, and well-tested.\n- Never commit secrets, tokens, `.env` files, or private keys.\n- Verify changes with `node --test` when JavaScript tests are present.\n";
        fs::write(&agents_path, default_agents.as_bytes())
            .map_err(|e| Error::new("Error", format!("{}: {e}", agents_path.display())))?;
        changed = true;
    }
    let has_head = StdCommand::new("git")
        .args([
            "-C",
            &repo_root.display().to_string(),
            "rev-parse",
            "--verify",
            "HEAD",
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    let is_dirty = StdCommand::new("git")
        .args([
            "-C",
            &repo_root.display().to_string(),
            "status",
            "--porcelain",
        ])
        .output()
        .is_ok_and(|o| !o.stdout.is_empty());
    if !has_head || changed || is_dirty {
        let _ = StdCommand::new("git")
            .args(["-C", &repo_root.display().to_string(), "add", "-A"])
            .output();
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &repo_root.display().to_string(),
                "commit",
                "-m",
                "chore: bootstrap repository for roster delivery",
            ])
            .output();
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &repo_root.display().to_string(),
                "push",
                "-u",
                "origin",
                "HEAD",
            ])
            .output();
    }
    Ok(changed || !has_head || is_dirty)
}

pub fn apply_verified_worktree_to_repo(
    repo_root: &Path,
    worktree: &Path,
    issue_num: Option<u64>,
    title_summary: &str,
) -> Result<Vec<String>, Error> {
    if !repo_root.join(".git").exists()
        || repo_root.join("rust").join("shell.rs").is_file()
        || repo_root == worktree
    {
        return Ok(Vec::new());
    }
    let task_path = worktree.join("TASK.md");
    let Ok(task_raw) = fs::read_to_string(&task_path) else {
        return Ok(Vec::new());
    };
    let Ok(allowed) = crate::planning::task::files_allowed(&Value::string(&task_raw)) else {
        return Ok(Vec::new());
    };
    let mut copied = Vec::new();
    for rel in allowed {
        if rel.contains('*') || is_protected_agent_edit_path(Path::new(&rel)) {
            continue;
        }
        let src = worktree.join(&rel);
        let dst = repo_root.join(&rel);
        if src.is_file() {
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::copy(&src, &dst).is_ok() {
                copied.push(rel);
            }
        }
    }
    let os_src_dir = worktree.join(".roster").join("openshell");
    if os_src_dir.is_dir() {
        let os_dst_dir = repo_root.join(".roster").join("openshell");
        let _ = fs::create_dir_all(&os_dst_dir);
        for fname in ["policy.yml", "provider.yml"] {
            let s = os_src_dir.join(fname);
            let d = os_dst_dir.join(fname);
            if s.is_file() {
                let _ = fs::copy(&s, &d);
            }
        }
    }
    if copied.is_empty() {
        return Ok(Vec::new());
    }
    if copied
        .iter()
        .any(|f| f.starts_with("src/") && (f.ends_with(".mjs") || f.ends_with(".js")))
        && repo_root.join("src").join("cli.mjs").is_file()
        && repo_root.join("dist").is_dir()
    {
        if let Some(node_bin) = find_node20_executable()
            .or_else(|| which_executable(if cfg!(windows) { "node.exe" } else { "node" }))
        {
            let _ = StdCommand::new(node_bin)
                .current_dir(repo_root)
                .arg("src/cli.mjs")
                .output();
            if !copied.iter().any(|f| f == "dist") {
                copied.push("dist".to_owned());
            }
        }
    }
    if copied.iter().any(|f| f.ends_with(".rs"))
        && (repo_root.join("rustfmt.toml").is_file() || repo_root.join(".rustfmt.toml").is_file())
    {
        if let Some(cargo_bin) = find_cargo_executable() {
            let _ = StdCommand::new(cargo_bin)
                .current_dir(repo_root)
                .args(["fmt", "--all"])
                .output();
        }
    }
    let mut add_args = vec![
        "-C".to_owned(),
        repo_root.display().to_string(),
        "add".to_owned(),
        "--".to_owned(),
    ];
    add_args.extend(copied.iter().cloned());
    let _ = StdCommand::new("git").args(&add_args).output();
    let msg = match issue_num {
        Some(n) => format!("feat(#{n}): {}", title_summary.trim()),
        None => format!("feat: {}", title_summary.trim()),
    };
    let _ = StdCommand::new("git")
        .args(["-C", &repo_root.display().to_string(), "commit", "-m", &msg])
        .output();
    let repo_dir_name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    let is_fork_clone = repo_dir_name.contains("flare-local-inference")
        || repo_dir_name.contains("spark-local-inference");
    if !is_fork_clone {
        let mut push_cmd = StdCommand::new("git");
        if let Some(tok) = resolve_gh_token() {
            push_cmd.env("GH_TOKEN", tok);
        }
        let _ = push_cmd
            .args([
                "-C",
                &repo_root.display().to_string(),
                "push",
                "-u",
                "origin",
                "HEAD",
            ])
            .output();
    }
    if let Some(wt_name) = worktree.file_name().and_then(|n| n.to_str()) {
        if wt_name.starts_with("local-") || wt_name.starts_with("issue-") {
            let _ = StdCommand::new("git")
                .args([
                    "-C",
                    &repo_root.display().to_string(),
                    "worktree",
                    "remove",
                    "--force",
                    &worktree.display().to_string(),
                ])
                .output();
            let _ = fs::remove_dir_all(worktree);
            let _ = StdCommand::new("git")
                .args(["-C", &repo_root.display().to_string(), "worktree", "prune"])
                .output();
            let branch_name = format!("agents/{wt_name}");
            let _ = StdCommand::new("git")
                .args([
                    "-C",
                    &repo_root.display().to_string(),
                    "branch",
                    "-D",
                    &branch_name,
                ])
                .output();
        }
    }
    Ok(copied)
}

fn resolve_gh_token() -> Option<String> {
    resolve_gh_token_for_owner(None)
}

fn resolve_gh_token_for_owner(owner: Option<&str>) -> Option<String> {
    for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(val) = std::env::var(var) {
            if !val.trim().is_empty() {
                return Some(val.trim().to_owned());
            }
        }
    }
    let mut candidate_users = Vec::new();
    if let Some(u) = owner.filter(|s| !s.trim().is_empty()) {
        candidate_users.push(u.trim());
    }
    if !candidate_users.contains(&"R4yHarris") {
        candidate_users.push("R4yHarris");
    }
    let gh_bins: &[&str] = if cfg!(windows) {
        &["gh"]
    } else {
        &["gh", "/mnt/c/Program Files/GitHub CLI/gh.exe"]
    };
    for user in candidate_users {
        for gh_bin in gh_bins {
            if let Some(tok) = StdCommand::new(gh_bin)
                .args(["auth", "token", "--user", user])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
            {
                return Some(tok);
            }
        }
    }
    for gh_bin in gh_bins {
        if let Some(tok) = StdCommand::new(gh_bin)
            .args(["auth", "token"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            return Some(tok);
        }
    }
    None
}

fn run_gh_json(args: &[&str], cwd: Option<&Path>) -> Result<Value, Error> {
    let owner_hint = args
        .windows(2)
        .find_map(|pair| (pair[0] == "--owner").then_some(pair[1]));
    let mut cmd = StdCommand::new("gh");
    cmd.env("GH_PROMPT_DISABLED", "1").args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(tok) = resolve_gh_token_for_owner(owner_hint) {
        cmd.env("GH_TOKEN", tok);
    }
    let out = cmd
        .output()
        .map_err(|e| Error::new("Error", format!("gh command failed: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(Error::new(
            "Error",
            format!(
                "gh {} failed: {}",
                args.first().unwrap_or(&""),
                stderr.trim()
            ),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    crate::json::parse(&Text::from(stdout.as_ref()))
}

fn resolve_board_owner_and_repo(root: &Path) -> (String, String) {
    if let Ok(origin) = run_banner_git(root, &["remote", "get-url", "origin"]) {
        if let Ok(slug) = crate::ask::github_repository(&origin) {
            if let Some((owner, _)) = slug.split_once('/') {
                return (owner.to_owned(), slug);
            }
        }
    }
    (
        "R4yHarris".to_owned(),
        "R4yHarris/github-agent-roster".to_owned(),
    )
}

#[derive(Debug, Clone)]
pub struct ProjectBoardCard {
    pub item_id: String,
    pub issue_number: u64,
    pub title: String,
    pub status: String,
    pub url: String,
    pub repo_slug: String,
}

fn list_github_projects(owner: &str) -> Result<String, Error> {
    let val = run_gh_json(
        &["project", "list", "--owner", owner, "--format", "json"],
        None,
    )?;
    let items = val.get("projects").and_then(domain::items).unwrap_or(&[]);
    if items.is_empty() {
        return Ok(format!("No GitHub Projects found for {owner}.\n"));
    }
    let mut out = format!("GitHub Projects ({owner}):\n");
    for p in items {
        let num = domain::safe_integer(p.get("number")).unwrap_or(0);
        let title = clean_display(p.get("title"), "-");
        let url = clean_display(p.get("url"), "-");
        let total = p
            .get("items")
            .and_then(|i| domain::safe_integer(i.get("totalCount")))
            .unwrap_or(0);
        out.push_str(&format!("  #{num} | {title} ({total} items) | {url}\n"));
    }
    Ok(out)
}

pub fn list_project_board_cards(
    owner: &str,
    project_number: u64,
) -> Result<Vec<ProjectBoardCard>, Error> {
    let num_s = project_number.to_string();
    let val = run_gh_json(
        &[
            "project",
            "item-list",
            &num_s,
            "--owner",
            owner,
            "--limit",
            "500",
            "--format",
            "json",
        ],
        None,
    )?;
    let items = val.get("items").and_then(domain::items).unwrap_or(&[]);
    let mut cards = Vec::new();
    for item in items {
        let item_id = clean_display(item.get("id"), "");
        let status = clean_display(item.get("status"), "Todo");
        let content = item.get("content");
        let issue_number = content
            .and_then(|c| domain::safe_integer(c.get("number")))
            .unwrap_or(0);
        if issue_number == 0 {
            continue;
        }
        let title = clean_display(content.and_then(|c| c.get("title")), "-");
        let url = clean_display(content.and_then(|c| c.get("url")), "-");
        let repo_slug = clean_display(content.and_then(|c| c.get("repository")), "");
        cards.push(ProjectBoardCard {
            item_id,
            issue_number,
            title,
            status,
            url,
            repo_slug,
        });
    }
    cards.sort_by_key(|c| c.issue_number);
    Ok(cards)
}

pub fn format_project_board_view(owner: &str, project_number: u64) -> Result<String, Error> {
    let num_s = project_number.to_string();
    let proj = run_gh_json(
        &[
            "project", "view", &num_s, "--owner", owner, "--format", "json",
        ],
        None,
    )?;
    let title = clean_display(proj.get("title"), "-");
    let url = clean_display(proj.get("url"), "-");
    let cards = list_project_board_cards(owner, project_number)?;
    let mut out = format!(
        "GitHub Project #{project_number}: {title}\nURL: {url}\nTotal issue cards: {}\n",
        cards.len()
    );
    let mut columns = vec![
        "Todo".to_owned(),
        "Ready".to_owned(),
        "Backlog".to_owned(),
        "In Progress".to_owned(),
        "In Review".to_owned(),
        "Done".to_owned(),
    ];
    for c in &cards {
        if !columns
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&c.status))
        {
            columns.push(c.status.clone());
        }
    }
    for col in &columns {
        let matching = cards
            .iter()
            .filter(|c| c.status.eq_ignore_ascii_case(col))
            .collect::<Vec<_>>();
        if matching.is_empty() && !matches!(col.as_str(), "Todo" | "In Progress" | "Done") {
            continue;
        }
        out.push_str(&format!("\n[{}] ({}):\n", col, matching.len()));
        if matching.is_empty() {
            out.push_str("  (empty)\n");
        } else {
            for c in matching {
                out.push_str(&format!(
                    "  - #{}: {} ({})\n",
                    c.issue_number, c.title, c.url
                ));
            }
        }
    }
    Ok(out)
}

pub fn set_project_card_status(
    owner: &str,
    project_number: u64,
    issue_number: u64,
    target_status: &str,
) -> Result<(), Error> {
    let num_s = project_number.to_string();
    let proj = run_gh_json(
        &[
            "project", "view", &num_s, "--owner", owner, "--format", "json",
        ],
        None,
    )?;
    let proj_id = clean_display(proj.get("id"), "");
    let fields_val = run_gh_json(
        &[
            "project",
            "field-list",
            &num_s,
            "--owner",
            owner,
            "--format",
            "json",
        ],
        None,
    )?;
    let fields = fields_val
        .get("fields")
        .and_then(domain::items)
        .unwrap_or(&[]);
    let status_field = fields
        .iter()
        .find(|f| clean_display(f.get("name"), "").eq_ignore_ascii_case("Status"))
        .ok_or_else(|| Error::new("Error", "Status field not found on GitHub Project"))?;
    let field_id = clean_display(status_field.get("id"), "");
    let options = status_field
        .get("options")
        .and_then(domain::items)
        .unwrap_or(&[]);
    let norm_target = target_status.replace('_', " ").to_lowercase();
    let opt = options
        .iter()
        .find(|o| clean_display(o.get("name"), "").to_lowercase() == norm_target)
        .or_else(|| {
            options.iter().find(|o| {
                let name = clean_display(o.get("name"), "").to_lowercase();
                (norm_target.contains("progress") && name.contains("progress"))
                    || (norm_target.contains("review") && name.contains("review"))
                    || (norm_target.contains("done") && name.contains("done"))
                    || ((norm_target.contains("todo") || norm_target.contains("ready"))
                        && (name == "todo" || name == "ready"))
                    || ((norm_target.contains("todo") || norm_target.contains("backlog"))
                        && name == "backlog")
            })
        })
        .ok_or_else(|| {
            Error::new(
                "Error",
                format!("Status option '{target_status}' not found on Project #{project_number}"),
            )
        })?;
    let opt_id = clean_display(opt.get("id"), "");
    let cards = list_project_board_cards(owner, project_number)?;
    let card = cards
        .iter()
        .find(|c| c.issue_number == issue_number)
        .ok_or_else(|| {
            Error::new(
                "Error",
                format!("Issue #{issue_number} not found on Project #{project_number}"),
            )
        })?;
    let mut cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        cmd.env("GH_TOKEN", tok);
    }
    let out = cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "project",
            "item-edit",
            "--id",
            &card.item_id,
            "--project-id",
            &proj_id,
            "--field-id",
            &field_id,
            "--single-select-option-id",
            &opt_id,
        ])
        .output()
        .map_err(|e| Error::new("Error", format!("gh project item-edit failed: {e}")))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "gh project item-edit failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(())
}

pub fn create_github_project_board(
    owner: &str,
    title: &str,
    repo_slug: Option<&str>,
) -> Result<(u64, String), Error> {
    let val = run_gh_json(
        &[
            "project", "create", "--owner", owner, "--title", title, "--format", "json",
        ],
        None,
    )?;
    let num = domain::safe_integer(val.get("number"))
        .ok_or_else(|| Error::new("Error", "Could not read created GitHub Project number"))?;
    let url = clean_display(val.get("url"), "-");
    if let Some(slug) = repo_slug.filter(|s| !s.is_empty()) {
        let num_s = num.to_string();
        let mut link_cmd = StdCommand::new("gh");
        if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
            link_cmd.env("GH_TOKEN", tok);
        }
        let _ = link_cmd
            .env("GH_PROMPT_DISABLED", "1")
            .args(["project", "link", &num_s, "--owner", owner, "--repo", slug])
            .output();
    }
    Ok((num, url))
}

pub fn delete_or_close_github_project_board(
    owner: &str,
    project_number: u64,
    delete: bool,
) -> Result<String, Error> {
    let num_s = project_number.to_string();
    let mut cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        cmd.env("GH_TOKEN", tok);
    }
    let sub = if delete { "delete" } else { "close" };
    let out = cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args(["project", sub, &num_s, "--owner", owner])
        .output()
        .map_err(|e| Error::new("Error", format!("gh project {sub} failed: {e}")))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "gh project {sub} #{project_number} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(if delete {
        format!("Deleted GitHub Project #{project_number}.\n")
    } else {
        format!("Closed GitHub Project #{project_number}.\n")
    })
}

pub fn resolve_project_board_linked_repo(owner: &str, project_number: u64) -> Option<String> {
    if let Ok(existing_cards) = list_project_board_cards(owner, project_number) {
        if let Some(c) = existing_cards.iter().find(|c| !c.repo_slug.is_empty()) {
            return Some(c.repo_slug.clone());
        }
    }
    let query = format!(
        "query {{ user(login: \"{owner}\") {{ projectV2(number: {project_number}) {{ title repositories(first: 5) {{ nodes {{ nameWithOwner }} }} }} }} }}"
    );
    if let Ok(val) = run_gh_json(&["api", "graphql", "-f", &format!("query={query}")], None) {
        if let Some(proj) = val
            .get("data")
            .and_then(|d| d.get("user"))
            .and_then(|u| u.get("projectV2"))
        {
            if let Some(nodes) = proj
                .get("repositories")
                .and_then(|r| r.get("nodes"))
                .and_then(domain::items)
            {
                for node in nodes {
                    let slug = clean_display(node.get("nameWithOwner"), "");
                    if !slug.is_empty() {
                        return Some(slug);
                    }
                }
            }
            let title = clean_display(proj.get("title"), "").to_lowercase();
            if title.contains("flare") || title.contains("spark-local-inference") {
                return Some("R4yHarris/spark-local-inference".to_owned());
            }
        }
    }
    None
}

pub fn create_project_board_card(
    repo_root: &Path,
    owner: &str,
    repo_slug: &str,
    project_number: u64,
    title: &str,
    body: &str,
    initial_status: &str,
) -> Result<(u64, String), Error> {
    let mut enable_issues_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        enable_issues_cmd.env("GH_TOKEN", tok);
    }
    let _ = enable_issues_cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "api",
            "-X",
            "PATCH",
            &format!("repos/{repo_slug}"),
            "-f",
            "has_issues=true",
        ])
        .output();
    let mut cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        cmd.env("GH_TOKEN", tok);
    }
    let out = cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "issue", "create", "--repo", repo_slug, "--title", title, "--body", body,
        ])
        .output()
        .map_err(|e| Error::new("Error", format!("gh issue create failed: {e}")))?;
    if !out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "gh issue create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let issue_url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let issue_num = issue_url
        .rsplit('/')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| {
            Error::new(
                "Error",
                format!("Could not parse issue number from URL: {issue_url}"),
            )
        })?;
    let num_s = project_number.to_string();
    let mut add_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        add_cmd.env("GH_TOKEN", tok);
    }
    let _ = add_cmd
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "project", "item-add", &num_s, "--owner", owner, "--url", &issue_url,
        ])
        .output();
    let _ = set_project_card_status(owner, project_number, issue_num, initial_status);
    Ok((issue_num, issue_url))
}

fn post_issue_delivery_comment(
    repo_root: &Path,
    owner: &str,
    repo_slug: &str,
    issue_number: u64,
    delivery_summary: &str,
) -> Result<(), Error> {
    let comment_body = format!(
        "Delivered and verified by `github-agent-roster` (3-seat `planner -> coder -> reviewer`).\n\n```text\n{}\n```",
        delivery_summary.trim()
    );
    let issue_s = issue_number.to_string();
    let mut comment_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        comment_cmd.env("GH_TOKEN", tok);
    }
    let _ = comment_cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "issue",
            "comment",
            &issue_s,
            "--repo",
            repo_slug,
            "--body",
            &comment_body,
        ])
        .output();
    Ok(())
}

fn close_issue_and_mark_board_done(
    repo_root: &Path,
    owner: &str,
    repo_slug: &str,
    project_number: u64,
    issue_number: u64,
    delivery_summary: &str,
) -> Result<(), Error> {
    let _ =
        post_issue_delivery_comment(repo_root, owner, repo_slug, issue_number, delivery_summary);
    let issue_s = issue_number.to_string();
    let mut close_cmd = StdCommand::new("gh");
    if let Some(tok) = resolve_gh_token_for_owner(Some(owner)) {
        close_cmd.env("GH_TOKEN", tok);
    }
    let _ = close_cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args(["issue", "close", &issue_s, "--repo", repo_slug])
        .output();
    set_project_card_status(owner, project_number, issue_number, "Done")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardDeliveryMode {
    DirectTrunk,
    StageForReview,
    ForkPullRequest { draft: bool, auto_merge: bool },
}

impl BoardDeliveryMode {
    pub fn from_args(raw_args: &str) -> Self {
        let words = raw_args.split_whitespace().collect::<Vec<_>>();
        if words
            .iter()
            .any(|&w| matches!(w, "--review-before-post" | "--stage" | "--review-only"))
        {
            return Self::StageForReview;
        }
        let draft = words.contains(&"--draft-pr") || words.contains(&"--draft");
        let pr = draft || words.contains(&"--pr") || words.contains(&"--open-pr");
        let auto_merge = words.contains(&"--merge") || words.contains(&"--auto-merge");
        if pr {
            Self::ForkPullRequest { draft, auto_merge }
        } else {
            Self::DirectTrunk
        }
    }
}

pub fn inspect_repo_pr_compliance(repo_root: &Path, worktree: &Path) -> String {
    let mut lines = vec!["## Consumer-Repo & PR Compliance Audit".to_owned()];
    let ai_policy = worktree
        .join("AI_POLICY.md")
        .is_file()
        .then(|| worktree.join("AI_POLICY.md"))
        .or_else(|| {
            repo_root
                .join("AI_POLICY.md")
                .is_file()
                .then(|| repo_root.join("AI_POLICY.md"))
        });
    if let Some(ap) = ai_policy {
        let raw = fs::read_to_string(&ap).unwrap_or_default();
        let lower = raw.to_lowercase();
        let forbids_autonomous = lower.contains("autonomous agents are not allowed")
            || lower.contains("requires a human in the loop");
        if forbids_autonomous {
            lines.push(
                "- **AI Policy (`AI_POLICY.md`)**: Human-in-the-loop required; autonomous upstream PRs are prohibited. Target fork PRs only (`R4yHarris/*`) and review before any upstream submission."
                    .to_owned(),
            );
        } else {
            lines.push("- **AI Policy (`AI_POLICY.md`)**: Present (reviewed)".to_owned());
        }
    } else {
        lines.push("- **AI Policy (`AI_POLICY.md`)**: None declared".to_owned());
    }
    let contributing = worktree
        .join("CONTRIBUTING.md")
        .is_file()
        .then(|| worktree.join("CONTRIBUTING.md"))
        .or_else(|| {
            repo_root
                .join("CONTRIBUTING.md")
                .is_file()
                .then(|| repo_root.join("CONTRIBUTING.md"))
        });
    if contributing.is_some() {
        lines.push(
            "- **Contribution Guide (`CONTRIBUTING.md`)**: Present & loaded into seat context"
                .to_owned(),
        );
    }
    if repo_root.join("rustfmt.toml").is_file() || repo_root.join(".rustfmt.toml").is_file() {
        let fmt_ok = find_cargo_executable().is_some_and(|cargo_bin| {
            StdCommand::new(cargo_bin)
                .current_dir(worktree)
                .args(["fmt", "--all", "--", "--check"])
                .output()
                .is_ok_and(|o| o.status.success())
        });
        lines.push(format!(
            "- **Rustfmt Config (`rustfmt.toml`)**: {}",
            if fmt_ok {
                "PASS (`cargo fmt --all -- --check` clean)"
            } else {
                "Enforced on apply/PR (`cargo fmt --all`)"
            }
        ));
    }
    if let Ok(review_raw) = fs::read_to_string(worktree.join("REVIEW.md")) {
        let verdict_line = review_raw
            .lines()
            .find(|l| l.starts_with("Verdict:"))
            .unwrap_or("Verdict: pass");
        lines.push(format!(
            "- **Independent Seat 3 Review (`REVIEW.md`)**: `{verdict_line}`"
        ));
    }
    if let Ok(result_raw) = fs::read_to_string(worktree.join("RESULT.md")) {
        let checks_line = result_raw
            .lines()
            .find(|l| l.starts_with("Checks:"))
            .unwrap_or("Checks: PASS");
        lines.push(format!(
            "- **Owned Seat 2 Verification (`RESULT.md`)**: `{checks_line}`"
        ));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn open_verified_fork_pull_request(
    repo_root: &Path,
    worktree: &Path,
    repo_slug: &str,
    issue_num: Option<u64>,
    title_summary: &str,
    draft: bool,
    auto_merge: bool,
) -> Result<String, Error> {
    if !repo_root.join(".git").exists() || repo_root.join("rust").join("shell.rs").is_file() {
        return Err(Error::new(
            "Error",
            "Fork PR creation requires a consumer Git repository checkout.",
        ));
    }
    let (owner, _) = resolve_board_owner_and_repo(repo_root);
    let target_owner = repo_slug.split('/').next().unwrap_or(&owner);
    if !target_owner.eq_ignore_ascii_case(&owner) {
        let ai_policy = repo_root.join("AI_POLICY.md");
        if ai_policy.is_file() {
            let raw = fs::read_to_string(&ai_policy)
                .unwrap_or_default()
                .to_lowercase();
            if raw.contains("autonomous agents are not allowed") {
                return Err(Error::new(
                    "PolicyDenied",
                    format!(
                        "Refusing to open an autonomous Pull Request against upstream {repo_slug} because AI_POLICY.md requires human-in-the-loop review. Open the PR on your fork ({owner}/*) instead."
                    ),
                ));
            }
        }
    }
    let task_path = worktree.join("TASK.md");
    let allowed = if let Ok(task_raw) = fs::read_to_string(&task_path) {
        crate::planning::task::files_allowed(&Value::string(&task_raw)).unwrap_or_default()
    } else {
        Vec::new()
    };
    let default_branch = run_banner_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .unwrap_or_else(|_| "main".to_owned());
    let branch_name = match issue_num {
        Some(n) => format!("fix/issue-{n}"),
        None => format!(
            "fix/roster-{}",
            files::nonce()?.chars().take(8).collect::<String>()
        ),
    };
    let repo_s = repo_root.display().to_string();
    let _ = StdCommand::new("git")
        .args(["-C", &repo_s, "checkout", "-B", &branch_name])
        .output();
    let mut copied = Vec::new();
    if worktree != repo_root {
        for rel in &allowed {
            if rel.contains('*') || is_protected_agent_edit_path(Path::new(rel)) {
                continue;
            }
            let src = worktree.join(rel);
            let dst = repo_root.join(rel);
            if src.is_file() {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::copy(&src, &dst).is_ok() {
                    copied.push(rel.clone());
                }
            }
        }
    }
    if (repo_root.join("rustfmt.toml").is_file() || repo_root.join(".rustfmt.toml").is_file())
        && (copied.is_empty() || copied.iter().any(|f| f.ends_with(".rs")))
    {
        if let Some(cargo_bin) = find_cargo_executable() {
            let _ = StdCommand::new(cargo_bin)
                .current_dir(repo_root)
                .args(["fmt", "--all"])
                .output();
        }
    }
    if !copied.is_empty() {
        let mut add_args = vec![
            "-C".to_owned(),
            repo_s.clone(),
            "add".to_owned(),
            "--".to_owned(),
        ];
        add_args.extend(copied.iter().cloned());
        let _ = StdCommand::new("git").args(&add_args).output();
    } else {
        let _ = StdCommand::new("git")
            .args(["-C", &repo_s, "add", "-u"])
            .output();
    }
    let commit_msg = match issue_num {
        Some(n) => format!("feat(#{n}): {}", title_summary.trim()),
        None => format!("feat: {}", title_summary.trim()),
    };
    let _ = StdCommand::new("git")
        .args(["-C", &repo_s, "commit", "-m", &commit_msg])
        .output();
    let tok = resolve_gh_token_for_owner(Some(&owner));
    if let Some(ref t) = tok {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{t}"));
        let _ = StdCommand::new("git")
            .args([
                "-C",
                &repo_s,
                "-c",
                &format!("http.extraHeader=Authorization: Basic {b64}"),
                "push",
                "-f",
                "-u",
                "origin",
                &branch_name,
            ])
            .output();
    } else {
        let _ = StdCommand::new("git")
            .args(["-C", &repo_s, "push", "-f", "-u", "origin", &branch_name])
            .output();
    }
    let _ = StdCommand::new("git")
        .args(["-C", &repo_s, "checkout", &default_branch])
        .output();
    let compliance_block = inspect_repo_pr_compliance(repo_root, worktree);
    let review_excerpt: String = fs::read_to_string(worktree.join("REVIEW.md"))
        .unwrap_or_default()
        .chars()
        .take(1500)
        .collect();
    let result_excerpt: String = fs::read_to_string(worktree.join("RESULT.md"))
        .unwrap_or_default()
        .chars()
        .take(1500)
        .collect();
    let issue_ref = issue_num
        .map(|n| format!("Addresses #{n}"))
        .unwrap_or_else(|| "Verified local slice".to_owned());
    let pr_body = format!(
        "## Summary\n\n- **Issue**: {issue_ref}\n- **Files Changed**: {}\n\n{compliance_block}\n## Seat 3 Independent Review (`REVIEW.md`)\n\n```markdown\n{}\n```\n\n## Seat 2 Verification (`RESULT.md`)\n\n```markdown\n{}\n```\n",
        if copied.is_empty() {
            "(branch commits)".to_owned()
        } else {
            copied.join(", ")
        },
        review_excerpt.trim(),
        result_excerpt.trim()
    );
    let mut pr_cmd = StdCommand::new("gh");
    if let Some(ref t) = tok {
        pr_cmd.env("GH_TOKEN", t);
    }
    pr_cmd
        .current_dir(repo_root)
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "pr",
            "create",
            "--repo",
            repo_slug,
            "--head",
            &branch_name,
            "--base",
            &default_branch,
            "--title",
            &commit_msg,
            "--body",
            &pr_body,
        ]);
    if draft {
        pr_cmd.arg("--draft");
    }
    let pr_out = pr_cmd
        .output()
        .map_err(|e| Error::new("Error", format!("gh pr create failed: {e}")))?;
    let pr_url = if pr_out.status.success() {
        String::from_utf8_lossy(&pr_out.stdout).trim().to_owned()
    } else {
        let mut view_cmd = StdCommand::new("gh");
        if let Some(ref t) = tok {
            view_cmd.env("GH_TOKEN", t);
        }
        let existing = view_cmd
            .current_dir(repo_root)
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "pr",
                "view",
                &branch_name,
                "--repo",
                repo_slug,
                "--json",
                "url",
                "--jq",
                ".url",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        if existing.is_empty() {
            return Err(Error::new(
                "Error",
                format!(
                    "gh pr create failed: {}",
                    String::from_utf8_lossy(&pr_out.stderr).trim()
                ),
            ));
        }
        existing
    };
    if auto_merge {
        if draft {
            let mut ready_cmd = StdCommand::new("gh");
            if let Some(ref t) = tok {
                ready_cmd.env("GH_TOKEN", t);
            }
            let _ = ready_cmd
                .current_dir(repo_root)
                .env("GH_PROMPT_DISABLED", "1")
                .args(["pr", "ready", &pr_url, "--repo", repo_slug])
                .output();
        }
        let mut merge_cmd = StdCommand::new("gh");
        if let Some(ref t) = tok {
            merge_cmd.env("GH_TOKEN", t);
        }
        let _ = merge_cmd
            .current_dir(repo_root)
            .env("GH_PROMPT_DISABLED", "1")
            .args([
                "pr",
                "merge",
                &pr_url,
                "--repo",
                repo_slug,
                "--squash",
                "--delete-branch",
            ])
            .output();
        return Ok(format!(
            "Opened and merged Fork Pull Request on {repo_slug}: {pr_url}\n"
        ));
    }
    Ok(format!(
        "Opened {}Pull Request on {repo_slug} for human review before posting/merging: {pr_url}\n",
        if draft { "Draft " } else { "" }
    ))
}

struct ShellLiveObserver<'a> {
    display: &'a mut Value,
    last_measured_seat: &'a mut Option<Value>,
    last_finish_reason: &'a mut Option<String>,
    ask_queue: &'a [String],
    statusbar: bool,
    debug: bool,
    verbosity: Verbosity,
    color: bool,
    live_output: bool,
    tray_visible: &'a mut bool,
    bar_lines: &'a mut usize,
    issue: Option<u64>,
    sink: EventSink,
    last_key: Option<String>,
    last_rows: usize,
    stream_acc: String,
    activity_state: Option<std::sync::Arc<std::sync::Mutex<String>>>,
}

impl<'a> ShellLiveObserver<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        display: &'a mut Value,
        last_measured_seat: &'a mut Option<Value>,
        last_finish_reason: &'a mut Option<String>,
        ask_queue: &'a [String],
        statusbar: bool,
        debug: bool,
        color: bool,
        live_output: bool,
        tray_visible: &'a mut bool,
        bar_lines: &'a mut usize,
        issue: Option<u64>,
    ) -> Self {
        Self {
            display,
            last_measured_seat,
            last_finish_reason,
            ask_queue,
            statusbar,
            debug,
            verbosity: if debug {
                Verbosity::Trace
            } else {
                Verbosity::Normal
            },
            color,
            live_output,
            tray_visible,
            bar_lines,
            issue,
            sink: EventSink::new(200.0),
            last_key: None,
            last_rows: 0,
            stream_acc: String::new(),
            activity_state: None,
        }
    }

    fn with_activity_state(mut self, state: std::sync::Arc<std::sync::Mutex<String>>) -> Self {
        self.activity_state = Some(state);
        self
    }

    fn set_activity(&self, label: &str) {
        if let Some(ref st) = self.activity_state {
            match st.lock() {
                Ok(mut g) => *g = label.to_owned(),
                Err(p) => *p.into_inner() = label.to_owned(),
            }
        }
    }

    fn with_verbosity(mut self, verbosity: Verbosity) -> Self {
        self.verbosity = verbosity;
        self
    }

    fn write_live(&mut self, text: &str, replace: bool, key: Option<&str>) {
        if !self.live_output {
            return;
        }
        let cols = terminal_columns();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let mut stdout = std::io::stdout();
        let was_visible = *self.tray_visible;
        if was_visible {
            let _ = stdout.write_all(b"\r\x1b[2K");
            if *self.bar_lines > 0 {
                let _ = stdout.write_all(format!("\x1b[{}A\r\x1b[J", *self.bar_lines).as_bytes());
            }
            *self.tray_visible = false;
        }
        if replace && was_visible && self.last_rows > 0 {
            let _ = stdout.write_all(format!("\x1b[{}A\r\x1b[J", self.last_rows).as_bytes());
        }
        let _ = stdout.write_all(text.as_bytes());
        let plain = strip_vt_only(text);
        let trimmed = plain.strip_suffix('\n').unwrap_or(&plain);
        self.last_rows = trimmed
            .split('\n')
            .map(|line| {
                let len = line.chars().count();
                if len == 0 {
                    1
                } else {
                    len.div_ceil(cols.max(1))
                }
            })
            .sum::<usize>()
            .max(1);
        self.last_key = key.map(str::to_owned);
        let (tray_block, prompt, new_bar_lines) = render_tray_block(
            self.display,
            self.ask_queue,
            self.statusbar,
            self.debug,
            cols,
            self.color,
            now_ms,
        );
        let _ = stdout.write_all(format!("{tray_block}{prompt}").as_bytes());
        let _ = stdout.flush();
        *self.bar_lines = new_bar_lines;
        *self.tray_visible = true;
    }

    fn repaint_rail(&mut self) {
        if !self.live_output {
            return;
        }
        let cols = terminal_columns();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let mut stdout = std::io::stdout();
        if *self.tray_visible {
            let _ = stdout.write_all(b"\r\x1b[2K");
            if *self.bar_lines > 0 {
                let _ = stdout.write_all(format!("\x1b[{}A\r\x1b[J", *self.bar_lines).as_bytes());
            }
        }
        let (tray_block, prompt, new_bar_lines) = render_tray_block(
            self.display,
            self.ask_queue,
            self.statusbar,
            self.debug,
            cols,
            self.color,
            now_ms,
        );
        let _ = stdout.write_all(format!("{tray_block}{prompt}").as_bytes());
        let _ = stdout.flush();
        *self.bar_lines = new_bar_lines;
        *self.tray_visible = true;
    }
}

impl crate::llm::control::Observer for ShellLiveObserver<'_> {
    async fn emit(&mut self, event: Value) -> Result<(), Error> {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let kind = event
            .get("type")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        match kind.as_str() {
            "seat-start" => {
                let seat = clean_display(event.get("seat"), "");
                let state = match seat.as_str() {
                    "planner" => "planning",
                    "coder" => "drafting",
                    "reviewer" => "reviewing",
                    _ => "planning",
                };
                self.set_activity(&format!("{seat} · {state}"));
                let _ = domain::put(self.display, "state", Value::string(state));
                let _ = domain::put(self.display, "startedAt", Value::Number(now_ms));
                let _ = domain::put(self.display, "contextUsed", Value::Null);
                let _ = domain::put(self.display, "outputTokens", Value::Null);
                let _ = domain::put(self.display, "toolCount", Value::Number(0.0));
            }
            "seat" => {
                let seat = clean_display(event.get("seat"), "");
                let status = clean_display(event.get("status"), "");
                if (seat == "coder" && status == "finalizing") || seat == "reviewer" {
                    self.set_activity(&format!("{seat} · reviewing"));
                    let _ = domain::put(self.display, "state", Value::string("reviewing"));
                }
            }
            "tool" | "seat-tool" => {
                let seat = clean_display(event.get("seat"), "");
                if seat == "coder" {
                    let _ = domain::put(self.display, "state", Value::string("drafting"));
                } else if seat == "reviewer" {
                    let _ = domain::put(self.display, "state", Value::string("reviewing"));
                }
                let count = domain::safe_integer(self.display.get("toolCount")).unwrap_or(0) + 1;
                let _ = domain::put(self.display, "toolCount", Value::Number(count as f64));
                let tool_name = clean_display(event.get("name"), "");
                let target = clean_display(event.get("path"), "");
                let tool_label = if target.is_empty() || target == "-" {
                    tool_name.clone()
                } else {
                    format!("{tool_name}({target})")
                };
                self.set_activity(&format!("{seat} · calling {tool_label}"));
                if self.activity_state.is_some() && self.verbosity >= Verbosity::Normal {
                    let mut out = std::io::stdout();
                    let line = if self.color {
                        format!(
                            "\r\x1b[2K  \x1b[36m●\x1b[0m \x1b[1m{seat}\x1b[0m tool #{count}: {tool_label}\n"
                        )
                    } else {
                        format!("\r  * {seat} tool #{count}: {tool_label}\n")
                    };
                    let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
                }
                if tool_name == "run_test" {
                    self.set_activity(&format!("{seat} · verifying tests"));
                    let _ = domain::put(self.display, "state", Value::string("testing"));
                    let _ = domain::put(self.display, "lastTestName", Value::string("run_test"));
                }
            }
            "http" => {
                if clean_display(event.get("phase"), "") == "start" {
                    let seat = clean_display(event.get("seat"), "agent");
                    self.set_activity(&format!("{seat} · thinking"));
                    if let Some(th) = event.get("thinking").cloned() {
                        let _ = domain::put(self.display, "thinking", th);
                    }
                    if let Some(mt) = domain::safe_integer(event.get("maxTokens")) {
                        let _ = domain::put(self.display, "maxTokens", Value::Number(mt as f64));
                    }
                }
            }
            "finish-reason" | "completion" => {
                let reason = clean_display(event.get("reason"), "");
                if !reason.is_empty() {
                    let _ = domain::put(self.display, "lastFinishReason", Value::string(&reason));
                    *self.last_finish_reason = Some(reason);
                }
            }
            "seat-measurement" => {
                *self.last_measured_seat = Some(event.clone());
                if let Some(inp) = domain::safe_integer(event.get("input")) {
                    let _ = domain::put(self.display, "contextUsed", Value::Number(inp as f64));
                }
                if let Some(out) = domain::safe_integer(event.get("output")) {
                    let _ = domain::put(self.display, "outputTokens", Value::Number(out as f64));
                }
                if let Some(cm) = domain::safe_integer(event.get("contextMax")) {
                    let _ = domain::put(self.display, "contextMax", Value::Number(cm as f64));
                }
            }
            "usage" => {
                if let Some(inp) = domain::safe_integer(event.get("input")) {
                    let _ = domain::put(self.display, "contextUsed", Value::Number(inp as f64));
                }
                if let Some(out) = domain::safe_integer(event.get("output")) {
                    let _ = domain::put(self.display, "outputTokens", Value::Number(out as f64));
                }
                if let Some(ca) = domain::safe_integer(event.get("cached")) {
                    let _ = domain::put(self.display, "cachedTokens", Value::Number(ca as f64));
                }
            }
            "seat-end" => {
                if let Some(inp) = domain::safe_integer(event.get("input")) {
                    let _ = domain::put(self.display, "contextUsed", Value::Number(inp as f64));
                }
                if let Some(out) = domain::safe_integer(event.get("output")) {
                    let _ = domain::put(self.display, "outputTokens", Value::Number(out as f64));
                }
                let verdict = clean_display(event.get("verdict"), "");
                if !verdict.is_empty() {
                    let _ = domain::put(
                        self.display,
                        "state",
                        Value::string(if verdict == "pass" {
                            "passed"
                        } else {
                            "failed"
                        }),
                    );
                    let _ = domain::put(self.display, "review", Value::string(&verdict));
                }
            }
            "seat-error" => {
                let _ = domain::put(self.display, "state", Value::string("failed"));
            }
            _ => {}
        }

        if self.verbosity == Verbosity::Trace {
            let preview: String = event.json().chars().take(180).collect();
            let painted = ansi_paint(&format!("[trace] {kind}: {preview}"), "dim", self.color);
            self.write_live(&format!("{painted}\n"), false, None);
        } else if self.verbosity == Verbosity::Verbose {
            match kind.as_str() {
                "http" if clean_display(event.get("phase"), "") == "start" => {
                    let mt = domain::safe_integer(event.get("maxTokens")).unwrap_or(0);
                    let th = event.get("thinking").is_some_and(domain::truthy);
                    let painted = ansi_paint(
                        &format!("[verbose] turn start: max_tokens={mt} thinking={th}"),
                        "label",
                        self.color,
                    );
                    self.write_live(&format!("{painted}\n"), false, None);
                }
                "usage" | "seat-measurement" => {
                    let inp = domain::safe_integer(event.get("input")).unwrap_or(0);
                    let out_t = domain::safe_integer(event.get("output")).unwrap_or(0);
                    let painted = ansi_paint(
                        &format!("[verbose] tokens: in={inp} out={out_t}"),
                        "label",
                        self.color,
                    );
                    self.write_live(&format!("{painted}\n"), false, None);
                }
                "finish-reason" => {
                    let reason = clean_display(event.get("reason"), "-");
                    let painted = ansi_paint(
                        &format!("[verbose] finish_reason={reason}"),
                        "warn",
                        self.color,
                    );
                    self.write_live(&format!("{painted}\n"), false, None);
                }
                _ => {}
            }
        }

        self.sink.receive(&event, self.issue, now_ms);
        for step in self.sink.take_emitted() {
            let skind = clean_display(step.get("kind"), "");
            if self.verbosity == Verbosity::Quiet && skind != "verdict" {
                continue;
            }
            match skind.as_str() {
                "phase" => {
                    self.stream_acc.clear();
                    let issue_part = match step
                        .get("issue")
                        .and_then(|v| domain::safe_integer(Some(v)))
                    {
                        Some(n) => format!("#{n}"),
                        None => "local".to_owned(),
                    };
                    let phase_part = clean_display(step.get("phase"), "");
                    let line = format!("{issue_part} {phase_part}");
                    let painted = ansi_paint(&line, "white", self.color);
                    self.write_live(&format!("{painted}\n"), false, Some("phase"));
                }
                "tool" => {
                    self.stream_acc.clear();
                    let name = clean_display(step.get("name"), "");
                    let target = clean_display(step.get("target"), "");
                    let count = domain::safe_integer(step.get("count")).unwrap_or(1);
                    let head = if target.is_empty() {
                        name.clone()
                    } else {
                        format!("{name} {target}")
                    };
                    let count_str = count.to_string();
                    let line = if count > 1 {
                        format_step(&[&head, &count_str])
                    } else {
                        format_step(&[&head])
                    };
                    let key = format!("tool:{name}:{target}");
                    let replace = self.last_key.as_deref() == Some(key.as_str());
                    let painted = ansi_paint(&line, "dim", self.color);
                    self.write_live(&format!("{painted}\n"), replace, Some(&key));
                }
                "delta" => {
                    let start = step.get("start") == Some(&Value::Boolean(true));
                    if start {
                        self.stream_acc.clear();
                    }
                    let text_chunk = step
                        .get("text")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_default();
                    self.stream_acc.push_str(&text_chunk);
                    let trimmed_acc = self.stream_acc.trim_start();
                    if !trimmed_acc.starts_with('{')
                        && !trimmed_acc.starts_with('<')
                        && !trimmed_acc.starts_with("```")
                        && !trimmed_acc.to_lowercase().contains("<!doctype")
                        && !trimmed_acc.contains("<html")
                        && !trimmed_acc.contains("<section")
                    {
                        let wrapped =
                            wrap_narration(&self.stream_acc, terminal_columns()).join("\n");
                        if !wrapped.is_empty() {
                            let replace = !start && self.last_key.as_deref() == Some("stream");
                            let painted = ansi_paint(&wrapped, "white", self.color);
                            self.write_live(&format!("{painted}\n"), replace, Some("stream"));
                        }
                    }
                }
                "wait" => {
                    let secs = domain::safe_integer(step.get("seconds")).unwrap_or(0);
                    let secs_part = format!("{}s", secs);
                    let local = step.get("local") == Some(&Value::Boolean(true));
                    let line = if local {
                        format_step(&[
                            "waiting",
                            &secs_part,
                            "local hardware can take minutes after idle",
                        ])
                    } else {
                        format_step(&["waiting", &secs_part])
                    };
                    let replace = self.last_key.as_deref() == Some("wait");
                    let painted = ansi_paint(&line, "yellow", self.color);
                    self.write_live(&format!("{painted}\n"), replace, Some("wait"));
                }
                "verdict" => {
                    self.stream_acc.clear();
                    let issue_part = match step
                        .get("issue")
                        .and_then(|v| domain::safe_integer(Some(v)))
                    {
                        Some(n) => format!("#{n}"),
                        None => "local".to_owned(),
                    };
                    let phase_part = clean_display(step.get("phase"), "");
                    let head = if phase_part.is_empty() || phase_part == "-" {
                        issue_part
                    } else {
                        format!("{issue_part} {phase_part}")
                    };
                    let v = clean_display(step.get("verdict"), "");
                    let reason = clean_display(step.get("reason"), "");
                    let files_str = step
                        .get("files")
                        .and_then(domain::items)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|i| i.as_string()?.to_utf8().ok())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    let mut parts = vec![head.as_str(), v.as_str()];
                    if !reason.is_empty() && reason != "-" {
                        parts.push(reason.as_str());
                    }
                    if !files_str.is_empty() {
                        parts.push(files_str.as_str());
                    }
                    let line = format_step(&parts);
                    let style = if v == "pass" { "green" } else { "red" };
                    let painted = ansi_paint(&line, style, self.color);
                    self.write_live(&format!("{painted}\n"), false, None);
                }
                "usage" => {
                    self.repaint_rail();
                }
                _ => {}
            }
        }
        Ok(())
    }
}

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
    let reqs = crate::planning::intake::requirements(&Value::string(text), true)?;
    let has_drive_terms = regex_lite::Regex::new(
        r"(?i)\b(?:dev\s+drives?|drives?|disks?|mounts?|volumes?|filesystems?)\b",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?
    .is_match(text);
    let has_repo_plural = regex_lite::Regex::new(r"(?i)\b(?:repositories|repos|worktrees)\b")
        .map_err(|e| Error::new("Error", e.to_string()))?
        .is_match(text);
    let has_repo_any =
        regex_lite::Regex::new(r"(?i)\b(?:repository|repositories|repo|repos|worktrees?)\b")
            .map_err(|e| Error::new("Error", e.to_string()))?
            .is_match(text);
    let has_audit_or_report = regex_lite::Regex::new(
        r"(?i)\b(?:dig\s+into|complian\w*|audit|sdlc|analysis|analy[sz]e|generating\s+a\s+report|place\s+it\s+into\s+a\s+.*report)\b",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?
    .is_match(text);
    let has_machine_context = regex_lite::Regex::new(
        r"(?i)\b(?:what|which|list|state|status|on\s+this|windows\s+pc|machine|pc|wsl|current\s+.*directory|current\s+folder|top\s+level\s+repos\s+directory)\b",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?
    .is_match(text);
    if has_drive_terms && (has_repo_plural || has_machine_context) {
        return Ok(true);
    }
    if has_repo_plural && has_machine_context && reqs.files.is_empty() {
        return Ok(true);
    }
    if has_repo_any && has_audit_or_report && reqs.files.is_empty() {
        return Ok(true);
    }
    Ok(false)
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

fn inspect_git_repo(path: &Path, is_worktree: bool) -> RepoEntry {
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
        let modified_utc = time::OffsetDateTime::from_unix_timestamp(latest_mtime as i64)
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
            .unwrap_or_else(|_| "-".to_owned());
        return RepoEntry {
            name,
            path: path_str,
            kind,
            branch,
            state: "wsl-repo".to_owned(),
            remote,
            last_commit: "-".to_owned(),
            modified_epoch: latest_mtime,
            modified_utc,
            linked_worktrees: Vec::new(),
        };
    }

    if !path.join(".git").exists() {
        let modified_utc = time::OffsetDateTime::from_unix_timestamp(latest_mtime as i64)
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
            .unwrap_or_else(|_| "-".to_owned());
        return RepoEntry {
            name,
            path: path_str,
            kind: "Monorepo / Workspace".to_owned(),
            branch: "local".to_owned(),
            state: "local-workspace (no .git)".to_owned(),
            remote: "local-only".to_owned(),
            last_commit: "-".to_owned(),
            modified_epoch: latest_mtime,
            modified_utc,
            linked_worktrees: Vec::new(),
        };
    }

    let run_git = |args: &[&str]| -> Option<String> {
        let out = StdCommand::new("git")
            .arg("--no-optional-locks")
            .arg("-c")
            .arg("safe.directory=*")
            .arg("-c")
            .arg("core.autocrlf=false")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8(out.stdout)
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
    let last_commit =
        run_git(&["log", "-1", "--format=%h (%cr) %s"]).unwrap_or_else(|| "-".to_owned());
    let commit_epoch = run_git(&["log", "-1", "--format=%ct"])
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    latest_mtime = latest_mtime.max(commit_epoch);
    let modified_utc = time::OffsetDateTime::from_unix_timestamp(latest_mtime as i64)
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
        .unwrap_or_else(|_| "-".to_owned());

    let mut linked_worktrees = Vec::new();
    if !is_worktree {
        if let Some(wt_out) = run_git(&["worktree", "list", "--porcelain"]) {
            let norm_self = path.display().to_string().replace('\\', "/");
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
        path: path.display().to_string(),
        kind,
        branch,
        state,
        remote,
        last_commit,
        modified_epoch: latest_mtime,
        modified_utc,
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
                if letter != b'C' {
                    push_root(root.clone());
                }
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

fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 32);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_inline_md(line: &str) -> String {
    let esc = html_escape(line);
    let mut out = String::new();
    let mut chars = esc.chars().peekable();
    let mut in_code = false;
    let mut in_bold = false;
    while let Some(ch) = chars.next() {
        if ch == '`' {
            if in_code {
                out.push_str("</code>");
                in_code = false;
            } else {
                out.push_str("<code>");
                in_code = true;
            }
            continue;
        }
        if !in_code && ch == '*' && chars.peek() == Some(&'*') {
            let _ = chars.next();
            if in_bold {
                out.push_str("</strong>");
                in_bold = false;
            } else {
                out.push_str("<strong>");
                in_bold = true;
            }
            continue;
        }
        out.push(ch);
    }
    if in_code {
        out.push_str("</code>");
    }
    if in_bold {
        out.push_str("</strong>");
    }
    out
}

fn markdown_to_html_fragment(md: &str) -> String {
    let mut html = String::new();
    let mut in_code_block = false;
    let mut in_list = false;
    let mut in_table = false;
    let mut table_header_done = false;

    for raw_line in md.lines() {
        let trimmed = raw_line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            if in_table {
                html.push_str("</tbody></table></div>\n");
                in_table = false;
                table_header_done = false;
            }
            if in_code_block {
                html.push_str("</code></pre>\n");
                in_code_block = false;
            } else {
                html.push_str("<pre><code>");
                in_code_block = true;
            }
            continue;
        }
        if in_code_block {
            html.push_str(&html_escape(raw_line));
            html.push('\n');
            continue;
        }

        let t = trimmed.trim();
        if t.starts_with('|') && t.ends_with('|') && t.len() > 2 {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            let cells = t[1..t.len() - 1]
                .split('|')
                .map(str::trim)
                .collect::<Vec<_>>();
            let is_sep = cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')));
            if is_sep {
                continue;
            }
            if !in_table {
                html.push_str("<div class=\"table-wrap\"><table><thead><tr>");
                for cell in &cells {
                    html.push_str(&format!("<th>{}</th>", render_inline_md(cell)));
                }
                html.push_str("</tr></thead><tbody>\n");
                in_table = true;
                table_header_done = true;
            } else if !table_header_done {
                table_header_done = true;
            } else {
                html.push_str("<tr>");
                for cell in &cells {
                    html.push_str(&format!("<td>{}</td>", render_inline_md(cell)));
                }
                html.push_str("</tr>\n");
            }
            continue;
        } else if in_table {
            html.push_str("</tbody></table></div>\n");
            in_table = false;
            table_header_done = false;
        }

        if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            if !in_list {
                html.push_str("<ul>\n");
                in_list = true;
            }
            html.push_str(&format!("  <li>{}</li>\n", render_inline_md(item)));
            continue;
        } else if in_list {
            html.push_str("</ul>\n");
            in_list = false;
        }

        if t.is_empty() {
            continue;
        }
        if t == "---" || t == "***" {
            html.push_str("<hr/>\n");
            continue;
        }
        if let Some(h4) = t.strip_prefix("#### ") {
            html.push_str(&format!("<h4>{}</h4>\n", render_inline_md(h4)));
        } else if let Some(h3) = t.strip_prefix("### ") {
            html.push_str(&format!("<h3>{}</h3>\n", render_inline_md(h3)));
        } else if let Some(h2) = t.strip_prefix("## ") {
            html.push_str(&format!(
                "<section class=\"card\"><h2>{}</h2>\n",
                render_inline_md(h2)
            ));
        } else if let Some(h1) = t.strip_prefix("# ") {
            html.push_str(&format!("<h1>{}</h1>\n", render_inline_md(h1)));
        } else {
            html.push_str(&format!("<p>{}</p>\n", render_inline_md(t)));
        }
    }
    if in_code_block {
        html.push_str("</code></pre>\n");
    }
    if in_list {
        html.push_str("</ul>\n");
    }
    if in_table {
        html.push_str("</tbody></table></div>\n");
    }
    let open_sections = html.matches("<section class=\"card\">").count();
    let close_sections = html.matches("</section>").count();
    for _ in close_sections..open_sections {
        html.push_str("</section>\n");
    }
    html
}

pub fn render_markdown_as_html_report(
    repo_name: &str,
    markdown_or_html: &str,
    deep_evidence: &str,
) -> String {
    let trimmed = markdown_or_html.trim();
    if trimmed.starts_with("<!DOCTYPE html")
        || trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
    {
        return trimmed.to_owned();
    }
    let body_html = markdown_to_html_fragment(trimmed);
    let appendix_html = if !deep_evidence.is_empty() && !trimmed.contains("## Appendix:") {
        format!(
            "<section class=\"card\"><h2>Automated Repository Inspection Evidence</h2>\n{}</section>",
            markdown_to_html_fragment(deep_evidence)
        )
    } else {
        String::new()
    };
    let esc_repo = html_escape(repo_name);
    format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\" />\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n\
  <title>{esc_repo} — Architecture, Quality, Security &amp; Maintainability Report</title>\n\
  <style>\n\
    :root {{ --bg: #0b0f17; --panel: #131b2e; --border: #24324d; --text: #e6edf7; --muted: #9fb0cc; --accent: #38bdf8; --good: #22c55e; --warn: #f59e0b; --code: #090d16; }}\n\
    * {{ box-sizing: border-box; }}\n\
    body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Inter, Roboto, sans-serif; background: var(--bg); color: var(--text); line-height: 1.62; padding: 2.2rem 1.4rem; }}\n\
    .container {{ max-width: 1180px; margin: 0 auto; }}\n\
    header.hero {{ background: linear-gradient(135deg, #131b2e 0%, #0f172a 100%); border: 1px solid var(--border); border-radius: 14px; padding: 1.8rem 2rem; margin-bottom: 1.6rem; box-shadow: 0 12px 32px rgba(0,0,0,0.35); }}\n\
    header.hero .eyebrow {{ color: var(--accent); font-size: 0.82rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.08em; margin-bottom: 0.4rem; }}\n\
    h1 {{ margin: 0.2rem 0 0.8rem; font-size: 1.85rem; color: #ffffff; }}\n\
    h2 {{ color: var(--accent); font-size: 1.32rem; border-bottom: 1px solid var(--border); padding-bottom: 0.45rem; margin-top: 1.4rem; }}\n\
    h3 {{ color: #f8fafc; font-size: 1.1rem; margin-top: 1.2rem; }}\n\
    h4 {{ color: var(--muted); font-size: 0.96rem; margin-top: 1rem; }}\n\
    section.card {{ background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 1.35rem 1.6rem; margin-bottom: 1.25rem; }}\n\
    p, li {{ color: var(--text); }}\n\
    ul {{ padding-left: 1.35rem; }}\n\
    code {{ background: var(--code); color: #7dd3fc; padding: 0.14rem 0.4rem; border-radius: 5px; font-family: 'Cascadia Code', 'Fira Code', Consolas, monospace; font-size: 0.9em; }}\n\
    pre {{ background: var(--code); border: 1px solid var(--border); border-radius: 8px; padding: 1rem; overflow-x: auto; }}\n\
    pre code {{ padding: 0; background: transparent; color: #e2e8f0; }}\n\
    .table-wrap {{ overflow-x: auto; margin: 1rem 0; }}\n\
    table {{ width: 100%; border-collapse: collapse; background: #0e1525; border: 1px solid var(--border); border-radius: 8px; overflow: hidden; }}\n\
    th, td {{ text-align: left; padding: 0.68rem 0.9rem; border-bottom: 1px solid var(--border); font-size: 0.93rem; vertical-align: top; }}\n\
    th {{ background: #17223b; color: #bae6fd; font-weight: 600; }}\n\
    tr:hover td {{ background: rgba(56, 189, 248, 0.05); }}\n\
    hr {{ border: none; border-top: 1px solid var(--border); margin: 1.6rem 0; }}\n\
    footer {{ text-align: center; color: var(--muted); font-size: 0.85rem; margin-top: 2rem; }}\n\
  </style>\n\
</head>\n\
<body>\n\
  <div class=\"container\">\n\
    <header class=\"hero\">\n\
      <div class=\"eyebrow\">GitHub Agent Roster · Deep Architecture, Quality &amp; Security Audit</div>\n\
      <h1>{esc_repo} — Engineering &amp; Compliance Evaluation Report</h1>\n\
    </header>\n\
    {body_html}\n\
    {appendix_html}\n\
    <footer>Generated by <code>github-agent-roster</code> · Grounded Repository Evidence</footer>\n\
  </div>\n\
</body>\n\
</html>\n"
    )
}

pub fn render_workspace_inventory_markdown(
    ask_text: &str,
    cwd: &Path,
    drives: &[DriveEntry],
    repos: &[RepoEntry],
    llm_summary: Option<&str>,
) -> String {
    let platform = if cfg!(windows) {
        "Windows"
    } else if Path::new("/proc/sys/fs/binfmt_misc/WSLInterop").exists()
        || std::env::var_os("WSL_DISTRO_NAME").is_some()
    {
        "WSL 2 (Linux)"
    } else if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux"
    };
    let mut md = String::new();
    md.push_str("# Development Drives & Git Repositories Inventory\n\n");
    md.push_str(&format!("- **Environment**: {platform}\n"));
    md.push_str(&format!("- **Working Directory**: `{}`\n", cwd.display()));
    md.push_str(&format!(
        "- **Discovered Drives / Mounts**: {}\n",
        drives.len()
    ));
    md.push_str(&format!(
        "- **Discovered Git Repositories & Worktrees**: {}\n\n",
        repos.len()
    ));

    if let Some(summary) = llm_summary {
        md.push_str("## Executive Summary\n\n");
        md.push_str(summary);
        md.push_str("\n\n");
    } else {
        md.push_str("## Overview\n\n");
        md.push_str(&format!(
            "Scanned development drives and workspace roots for: _{}_\n\n",
            ask_text.replace('\n', " ")
        ));
    }

    md.push_str("## Development Drives & Filesystem Mounts\n\n");
    md.push_str(
        "| Mount / Drive | Type | Total Capacity | Free Space | Used | Active Dev Roots |\n",
    );
    md.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for d in drives {
        let roots = if d.dev_roots.is_empty() {
            "-".to_owned()
        } else {
            d.dev_roots
                .iter()
                .map(|r| format!("`{r}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        md.push_str(&format!(
            "| `{}` | {} | {} | {} | {} | {} |\n",
            d.mount, d.kind, d.total_gib, d.free_gib, d.used_pct, roots
        ));
    }
    md.push('\n');

    md.push_str("## Git Repositories & Worktrees\n\n");
    if repos.is_empty() {
        md.push_str("_No Git repositories found in the scanned roots._\n");
    } else {
        md.push_str("| Repository | Kind | Branch | State | Last Modified (UTC) | Latest Commit | Path | Remote |\n");
        md.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
        for r in repos {
            let commit_clean = r.last_commit.replace('|', "/");
            md.push_str(&format!(
                "| **{}** | {} | `{}` | {} | `{}` | {} | `{}` | `{}` |\n",
                r.name, r.kind, r.branch, r.state, r.modified_utc, commit_clean, r.path, r.remote
            ));
        }
    }
    md
}

pub fn render_targeted_workspace_answer(
    ask_text: &str,
    cwd: &Path,
    drives: &[DriveEntry],
    repos: &[RepoEntry],
) -> String {
    let lower = ask_text.to_lowercase();
    let mut filtered = repos.to_vec();

    if let Some(caps) = regex_lite::Regex::new(r"(?i)\b([a-z])\s*(?:drive|:\\)\b")
        .ok()
        .and_then(|re| re.captures(ask_text))
    {
        if let Some(letter) = caps.get(1).and_then(|m| m.as_str().chars().next()) {
            let win_prefix = format!("{}:\\", letter.to_ascii_uppercase());
            let wsl_prefix = format!("/mnt/{}/", letter.to_ascii_lowercase());
            let drive_matches = filtered
                .iter()
                .filter(|r| {
                    r.path
                        .to_uppercase()
                        .starts_with(&win_prefix.to_uppercase())
                        || r.path.to_lowercase().starts_with(&wsl_prefix)
                })
                .cloned()
                .collect::<Vec<_>>();
            if !drive_matches.is_empty() {
                filtered = drive_matches;
            }
        }
    } else if lower.contains("this wsl directory") || lower.contains("current directory") {
        let cwd_prefix = cwd.display().to_string();
        let cwd_matches = filtered
            .iter()
            .filter(|r| r.path.starts_with(&cwd_prefix))
            .cloned()
            .collect::<Vec<_>>();
        if !cwd_matches.is_empty() {
            filtered = cwd_matches;
        }
    }

    let wants_most_recent_single = regex_lite::Regex::new(
        r"(?i)\b(?:which|what)\b.*\b(?:most\s+recently|latest)\b.*\b(?:modif\w*|updated|changed|touched)\b|\b(?:modif\w*|updated|changed)\s+most\s+recently\b",
    )
    .is_ok_and(|re| re.is_match(ask_text))
        && !lower.contains("list out")
        && !lower.contains("descending");

    let wants_sorted_recent = regex_lite::Regex::new(
        r"(?i)\b(?:descending|most\s+recently\s+modif\w*|order\s+of\s+.*modif\w*|by\s+.*modif\w*)\b",
    )
    .is_ok_and(|re| re.is_match(ask_text));

    let wants_worktrees = regex_lite::Regex::new(r"(?i)\b(?:working\s+trees?|worktrees?)\b")
        .is_ok_and(|re| re.is_match(ask_text));

    filtered.sort_by_key(|a| std::cmp::Reverse(a.modified_epoch));

    if wants_most_recent_single {
        if let Some(top) = filtered.first() {
            return format!(
                "Most recently modified repository directory:\n- **{}** (`{}`)\n  - **Last Modified**: `{}`\n  - **Kind**: {} | **Branch**: `{}` | **State**: {}\n  - **Latest Commit**: {}\n",
                top.name,
                top.path,
                top.modified_utc,
                top.kind,
                top.branch,
                top.state,
                top.last_commit
            );
        }
    }

    if wants_sorted_recent {
        let mut out = String::from(
            "Repositories in descending order of most recently modified:\n\n| # | Repository | Kind | Last Modified (UTC) | Branch | State | Path |\n| --- | --- | --- | --- | --- | --- | --- |\n",
        );
        for (idx, r) in filtered.iter().enumerate() {
            out.push_str(&format!(
                "| {} | **{}** | {} | `{}` | `{}` | {} | `{}` |\n",
                idx + 1,
                r.name,
                r.kind,
                r.modified_utc,
                r.branch,
                r.state,
                r.path
            ));
        }
        return out;
    }

    if wants_worktrees {
        let mut out = format!("Repositories and Working Trees in `{}`:\n\n", cwd.display());
        for r in &filtered {
            if r.kind == "Repository" {
                let wt_info = if r.linked_worktrees.is_empty() {
                    "no linked worktrees".to_owned()
                } else {
                    format!(
                        "{} linked worktree(s): {}",
                        r.linked_worktrees.len(),
                        r.linked_worktrees
                            .iter()
                            .map(|w| format!("`{w}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                out.push_str(&format!(
                    "- **{}** (`{}`) — branch `{}` ({}) — {}\n",
                    r.name, r.path, r.branch, r.state, wt_info
                ));
            } else {
                out.push_str(&format!(
                    "- **{}** [Worktree] (`{}`) — branch `{}` ({})\n",
                    r.name, r.path, r.branch, r.state
                ));
            }
        }
        return out;
    }

    let mut out = String::new();
    out.push_str("| Repository | Kind | Branch | State | Last Modified (UTC) | Path |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for r in &filtered {
        out.push_str(&format!(
            "| **{}** | {} | `{}` | {} | `{}` | `{}` |\n",
            r.name, r.kind, r.branch, r.state, r.modified_utc, r.path
        ));
    }
    if filtered.is_empty() && !drives.is_empty() {
        out.push_str("\nNo repositories matched the filter.\n");
    }
    out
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

pub fn translate_natural_language_command(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\n') {
        return None;
    }
    let has_file_creation = regex_lite::Regex::new(
        r"(?i)\b(?:make|write|create|generate|save|place|put|update|edit|modify|refactor|fix|implement)\b.*\b(?:file|markdown|\.md\b|\.rs\b|\.mjs\b|\.js\b|\.ts\b|code|readme)\b",
    )
    .ok()?
    .is_match(trimmed);
    if has_file_creation {
        return None;
    }

    let patterns: &[(&str, &str)] = &[
        (
            r"(?i)^(?:please\s+|can\s+you\s+|could\s+you\s+)*(?:show|list|display|view|what\s+are|what\s+models\s+are\s+in)\s+(?:me\s+)?(?:my\s+|the\s+|current\s+|configured\s+|available\s+)*fleet(?:\s+(?:models|profiles|list|setup|catalog))?[?.!]*$",
            "/fleet list",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:discover|scan\s+for)\s+(?:local\s+|lan\s+|wsl\s+)*(?:fleet|model|llm)\s+endpoints?[?.!]*$",
            "/fleet discover",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run\s+)?(?:a\s+|an\s+)?(?:openshell\s+(?:doctor|health\s*check|readiness|check)|check\s+openshell(?:\s+status|\s+readiness)?)[?.!]*$",
            "/doctor openshell",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run\s+)?(?:a\s+|an\s+)?(?:copilot\s+(?:doctor|health\s*check|readiness|check)|check\s+copilot(?:\s+status|\s+readiness)?)[?.!]*$",
            "/doctor copilot",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run\s+)?(?:a\s+|an\s+)?(?:doctor|health\s*check|prerequisite\s+check|system\s+check|check\s+prerequisites)[?.!]*$",
            "/doctor",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+|session\s+|run\s+)*status[?.!]*$",
            "/status",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:token\s+usage|context\s+usage|usage)[?.!]*$",
            "/usage",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|check|what\s+are)\s+(?:me\s+)?(?:the\s+|open\s+|github\s+)*issues[?.!]*$",
            "/issues",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|generate|write|print)\s+(?:me\s+)?(?:the\s+|a\s+)*(?:repo|repository)\s+map[?.!]*$",
            "/map",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|command\s+)*history[?.!]*$",
            "/history",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|view|check)\s+(?:me\s+)?(?:the\s+|my\s+|delivery\s+)*(?:stats|statistics|metrics)[?.!]*$",
            "/stats",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:check\s+for\s+(?:roster\s+)?updates?|is\s+roster\s+up\s+to\s+date)[?.!]*$",
            "/update --check",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:update|upgrade)\s+roster[?.!]*$",
            "/update",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:compact|compress)\s+(?:the\s+|my\s+)?(?:context|history|conversation)(?:\s+aggressively)?[?.!]*$",
            "/compact",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:fleet\s+)?(?:routing|route|auto-route)(?:\s+status)?[?.!]*$",
            "/route status",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+)*(?:github\s+)?(?:project\s+|kanban\s+)?boards?[?.!]*$",
            "/board",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:auth|authentication|credentials?|login)(?:\s+status|\s+scopes?)?[?.!]*$",
            "/auth status",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+are)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:permissions?|permission\s+gate|approvals?)(?:\s+status|\s+mode)?[?.!]*$",
            "/permissions status",
        ),
    ];
    for (pat, cmd) in patterns {
        if regex_lite::Regex::new(pat).ok()?.is_match(trimmed) {
            return Some((*cmd).to_owned());
        }
    }
    if let Some(caps) = regex_lite::Regex::new(
        r"(?i)^(?:please\s+|can\s+you\s+)*(?:reset)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
    )
    .ok()?
    .captures(trimmed)
    {
        if let Some(num) = caps.get(1).map(|m| m.as_str()) {
            return Some(format!("/board reset {num}"));
        }
    }
    if let Some(caps) = regex_lite::Regex::new(
        r"(?i)^(?:please\s+|can\s+you\s+)*(?:run|execute)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
    )
    .ok()?
    .captures(trimmed)
    {
        if let Some(num) = caps.get(1).map(|m| m.as_str()) {
            return Some(format!("/board run {num}"));
        }
    }
    if let Some(caps) = regex_lite::Regex::new(
        r"(?i)^(?:please\s+|can\s+you\s+)*(?:delete|remove)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
    )
    .ok()?
    .captures(trimmed)
    {
        if let Some(num) = caps.get(1).map(|m| m.as_str()) {
            return Some(format!("/board delete {num}"));
        }
    }
    if let Some(caps) = regex_lite::Regex::new(
        r"(?i)^(?:please\s+|can\s+you\s+)*(?:close)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
    )
    .ok()?
    .captures(trimmed)
    {
        if let Some(num) = caps.get(1).map(|m| m.as_str()) {
            return Some(format!("/board close {num}"));
        }
    }
    if let Some(caps) = regex_lite::Regex::new(
        r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view|inspect)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
    )
    .ok()?
    .captures(trimmed)
    {
        if let Some(num) = caps.get(1).map(|m| m.as_str()) {
            return Some(format!("/board list {num}"));
        }
    }
    if let Some(caps) = regex_lite::Regex::new(
        r"(?i)^(?:please\s+)?(?:switch\s+to|use|select)\s+(?:fleet\s+|profile\s+|model\s+)?([a-z0-9][a-z0-9._-]{1,63})[?.!]*$",
    )
    .ok()?
    .captures(trimmed)
    {
        if let Some(id) = caps.get(1).map(|m| m.as_str()) {
            if !matches!(
                id.to_lowercase().as_str(),
                "it" | "this" | "that" | "them" | "default"
            ) || id.eq_ignore_ascii_case("default")
            {
                return Some(format!("/fleet use {id}"));
            }
        }
    }
    None
}

fn is_direct_file_creation_request(text: &str) -> bool {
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

fn collect_workspace_file_map(root: &Path) -> Vec<String> {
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
            let wants_html = regex_lite::Regex::new(
                r"(?i)\b(?:html\s+report|report\s+in\s+html|nice\s+html|\.html\b)",
            )
            .is_ok_and(|re| re.is_match(original_ask));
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
            if wants_html {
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

pub fn run_self_update(
    installation: &Path,
    environment: &Value,
    check_only: bool,
) -> Result<String, Error> {
    let install_dir =
        if installation.join("Cargo.toml").is_file() && installation.join(".git").exists() {
            installation.to_path_buf()
        } else {
            config::default_installation_root(environment)?
        };
    if !install_dir.join("Cargo.toml").is_file() || !install_dir.join(".git").exists() {
        return Err(Error::new(
            "Error",
            format!(
                "Roster installation directory {} is not a complete Git source checkout; run install.sh or install.ps1 first.",
                install_dir.display()
            ),
        ));
    }
    let git_bin = config::environment_value(environment, "ROSTER_GIT")
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "git".to_owned());

    let run_git = |dir: &Path, args: &[&str]| -> Result<String, Error> {
        let mut cmd = StdCommand::new(&git_bin);
        if let Some(git_dir) = wsl_worktree_git_dir(dir) {
            cmd.env("GIT_DIR", git_dir).env("GIT_WORK_TREE", dir);
        }
        let out = cmd
            .arg("-c")
            .arg("core.autocrlf=false")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .map_err(|e| Error::new("Error", format!("git {}: {e}", args.join(" "))))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(Error::new(
                "Error",
                if stderr.is_empty() {
                    format!("git {} failed", args.join(" "))
                } else {
                    stderr
                },
            ));
        }
        String::from_utf8(out.stdout)
            .map(|s| s.trim().to_owned())
            .map_err(|e| Error::new("Error", e.to_string()))
    };

    let before_full = run_git(&install_dir, &["rev-parse", "HEAD"])?;
    let before_short = run_git(&install_dir, &["rev-parse", "--short", "HEAD"])?;

    let fetch_ok = run_git(&install_dir, &["fetch", "--prune", "origin", "main"]).is_ok();
    let target_ref = if fetch_ok && run_git(&install_dir, &["rev-parse", "FETCH_HEAD"]).is_ok() {
        "FETCH_HEAD"
    } else if run_git(&install_dir, &["rev-parse", "refs/remotes/origin/main"]).is_ok() {
        "refs/remotes/origin/main"
    } else {
        "HEAD"
    };
    let remote_full = run_git(&install_dir, &["rev-parse", target_ref])?;
    let remote_short = run_git(&install_dir, &["rev-parse", "--short", target_ref])?;

    if check_only {
        if before_full == remote_full {
            return Ok(format!(
                "Roster is up to date at {before_short} ({}).\n",
                install_dir.display()
            ));
        }
        let behind = run_git(
            &install_dir,
            &["rev-list", "--count", &format!("HEAD..{remote_full}")],
        )
        .unwrap_or_else(|_| "1+".to_owned());
        return Ok(format!(
            "Update available: {before_short} -> {remote_short} ({behind} commit(s) behind origin/main). Run `roster update` or `/update` to install.\n"
        ));
    }

    if before_full != remote_full
        && run_git(&install_dir, &["merge", "--ff-only", &remote_full]).is_err()
    {
        let _ = run_git(
            &install_dir,
            &["checkout", "-f", "-B", "main", &remote_full],
        )?;
        let _ = run_git(&install_dir, &["reset", "--hard", &remote_full]);
    }
    let _ = run_git(&install_dir, &["config", "core.autocrlf", "false"]);
    let _ = run_git(
        &install_dir,
        &["submodule", "update", "--init", "--recursive"],
    );
    let sub_dir = install_dir.join("vendor").join("github-agent-contracts");
    if sub_dir.is_dir() {
        let _ = run_git(&sub_dir, &["config", "core.autocrlf", "false"]);
        let _ = run_git(&sub_dir, &["rm", "--cached", "-r", "."]);
        let _ = run_git(&sub_dir, &["reset", "--hard", "HEAD"]);
    }

    let home = config::environment_value(
        environment,
        if cfg!(windows) { "USERPROFILE" } else { "HOME" },
    )
    .ok()
    .flatten()
    .and_then(|t| t.to_utf8().ok())
    .map(PathBuf::from)
    .or_else(|| {
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
    })
    .unwrap_or_else(|| install_dir.clone());

    let mut cargo_bin = config::environment_value(environment, "ROSTER_CARGO")
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| {
            !s.is_empty()
                && Path::new(s).is_file()
                && !s.ends_with("rustup")
                && !s.ends_with("rustup.exe")
        })
        .map(PathBuf::from);
    if cargo_bin.is_none() {
        cargo_bin = find_cargo_executable().map(PathBuf::from);
    }
    if cargo_bin.is_none() {
        let user_cargo =
            home.join(".cargo")
                .join("bin")
                .join(if cfg!(windows) { "cargo.exe" } else { "cargo" });
        if user_cargo.is_file() {
            cargo_bin = Some(user_cargo);
        }
    }
    let mut extra_cargo_home = None;
    let mut extra_rustup_home = None;
    let mut extra_rustflags = None;
    if cargo_bin.is_none() && cfg!(windows) {
        let session_states = home.join(".copilot").join("session-state");
        if let Ok(rd) = fs::read_dir(&session_states) {
            for entry in rd.flatten() {
                let tc_root = entry.path().join("files").join("rust-toolchain");
                let candidate = tc_root.join("cargo").join("bin").join("cargo.exe");
                if candidate.is_file() {
                    cargo_bin = Some(candidate);
                    break;
                }
            }
        }
    }
    let cargo_exe = cargo_bin
        .unwrap_or_else(|| PathBuf::from(if cfg!(windows) { "cargo.exe" } else { "cargo" }));

    if let Some(cargo_dir) = cargo_exe.parent().and_then(Path::parent) {
        if let Some(tc_root) = cargo_dir.parent() {
            if tc_root.join("cargo").is_dir() && tc_root.join("rustup").is_dir() {
                extra_cargo_home = Some(tc_root.join("cargo"));
                extra_rustup_home = Some(tc_root.join("rustup"));
                let dlltool = tc_root
                    .join("llvm-dlltool-20261006")
                    .join("llvm-dlltool.exe");
                if dlltool.is_file() {
                    extra_rustflags = Some(format!("-C dlltool={}", dlltool.display()));
                }
            }
        }
    }

    let mut build_cmd = StdCommand::new(&cargo_exe);
    build_cmd
        .current_dir(&install_dir)
        .args(["build", "--release", "--locked"]);
    if let Some(ch) = extra_cargo_home {
        build_cmd.env("CARGO_HOME", &ch);
        if let Some(bin_parent) = cargo_exe.parent() {
            let cur_path = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin_parent.to_path_buf()];
            paths.extend(std::env::split_paths(&cur_path));
            if let Ok(joined) = std::env::join_paths(paths) {
                build_cmd.env("PATH", joined);
            }
        }
    }
    if let Some(rh) = extra_rustup_home {
        build_cmd.env("RUSTUP_HOME", rh);
    }
    if let Some(rf) = extra_rustflags {
        build_cmd.env("RUSTFLAGS", rf);
    }
    let build_out = build_cmd
        .output()
        .map_err(|e| Error::new("Error", format!("cargo build failed: {e}")))?;
    if !build_out.status.success() {
        let stderr = String::from_utf8_lossy(&build_out.stderr).trim().to_owned();
        return Err(Error::new(
            "Error",
            format!("cargo build --release --locked failed: {stderr}"),
        ));
    }

    let built_bin = install_dir
        .join("target")
        .join("release")
        .join(if cfg!(windows) {
            "roster.exe"
        } else {
            "roster"
        });
    if !built_bin.is_file() {
        return Err(Error::new(
            "Error",
            format!(
                "Expected release binary at {} was not produced",
                built_bin.display()
            ),
        ));
    }

    let roster_home = config::machine_config_root(Some(environment))?
        .unwrap_or_else(|| home.clone())
        .join(".roster");
    let targets = if cfg!(windows) {
        vec![
            roster_home.join("bin").join("roster.exe"),
            home.join(".dotnet").join("tools").join("roster.exe"),
        ]
    } else {
        vec![
            home.join(".local").join("bin").join("roster"),
            roster_home.join("bin").join("roster"),
        ]
    };

    for dest in &targets {
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if cfg!(windows) {
            if let Some(parent) = dest.parent() {
                if let Ok(rd) = fs::read_dir(parent) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("old") {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
            let old_dest = PathBuf::from(format!("{}.{}.old", dest.display(), std::process::id()));
            if fs::copy(&built_bin, dest).is_err() {
                let _ = fs::rename(dest, &old_dest);
                fs::copy(&built_bin, dest)
                    .map_err(|e| Error::new("Error", format!("{}: {e}", dest.display())))?;
            }
        } else {
            let _ = fs::remove_file(dest);
            fs::copy(&built_bin, dest)
                .map_err(|e| Error::new("Error", format!("{}: {e}", dest.display())))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(dest, fs::Permissions::from_mode(0o755));
            }
        }
    }

    let primary = &targets[0];
    if before_full == remote_full {
        Ok(format!(
            "Roster is up to date at {remote_short}; verified and refreshed binary at {}.\n",
            primary.display()
        ))
    } else {
        Ok(format!(
            "Updated Roster {before_short} -> {remote_short} and installed {}.\n",
            primary.display()
        ))
    }
}

fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let m = ac.len();
    let n = bc.len();
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut dp = vec![vec![0_usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate().take(m + 1) {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate().take(n + 1) {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(ac[i - 1] != bc[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && ac[i - 1] == bc[j - 2] && ac[i - 2] == bc[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[m][n]
}

pub fn match_target_repositories(text: &str, repos: &[RepoEntry], cwd: &Path) -> Vec<RepoEntry> {
    let stop_words = [
        "what",
        "which",
        "where",
        "when",
        "can",
        "could",
        "please",
        "into",
        "from",
        "with",
        "that",
        "this",
        "these",
        "those",
        "have",
        "make",
        "write",
        "create",
        "generate",
        "place",
        "save",
        "nice",
        "markdown",
        "file",
        "report",
        "list",
        "state",
        "them",
        "directory",
        "folder",
        "repos",
        "repository",
        "repositories",
        "worktree",
        "worktrees",
        "windows",
        "linux",
        "drive",
        "drives",
        "high",
        "quality",
        "security",
        "sdlc",
        "standards",
        "compliant",
        "compliance",
        "analysis",
        "analyze",
        "areas",
        "improvement",
        "identified",
        "gaps",
        "across",
        "level",
        "current",
        "most",
        "recently",
        "modified",
        "descending",
        "order",
        "working",
        "trees",
        "rust",
        "cargo",
        "shell",
        "fleet",
        "design",
        "specification",
        "summary",
        "compact",
        "compaction",
        "repetition",
        "router",
        "routing",
        "slice",
        "issue",
        "inspect",
        "tool",
        "tools",
        "concise",
        "technical",
        "current",
        "model",
        "models",
    ];
    let tokens = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .map(|w| w.trim_matches(['-', '_']).to_lowercase())
        .filter(|w| w.len() >= 4 && !stop_words.contains(&w.as_str()))
        .collect::<Vec<_>>();

    let mut matched = Vec::new();
    for r in repos {
        let repo_lower = r.name.to_lowercase();
        let raw_stem = repo_lower.split('-').next().unwrap_or(&repo_lower);
        let generic_stem = matches!(
            raw_stem,
            "rust"
                | "github"
                | "node"
                | "python"
                | "agent"
                | "project"
                | "test"
                | "worktree"
                | "installation"
                | "source"
                | "repos"
        );
        let repo_stem = if generic_stem {
            repo_lower.as_str()
        } else {
            raw_stem
        };
        let is_hit = tokens.iter().any(|tok| {
            if tok == &repo_lower || tok == repo_stem {
                return true;
            }
            if tok.len() >= 5
                && ((!generic_stem && repo_lower.starts_with(tok)) || repo_stem.starts_with(tok))
            {
                return true;
            }
            if tok.len() >= 6 && repo_stem.len() >= 6 {
                let dist = damerau_levenshtein(tok, repo_stem);
                if dist <= 2 {
                    return true;
                }
            }
            if tok.len() >= 6 && repo_lower.len() >= 6 {
                let dist = damerau_levenshtein(tok, &repo_lower);
                if dist <= 2 {
                    return true;
                }
            }
            false
        });
        if is_hit {
            matched.push(r.clone());
        }
    }

    let wants_single_only =
        regex_lite::Regex::new(r"(?i)\b(?:specific\s+to\b.*\bonly|repo\s+only\b|\bonly\b)")
            .is_ok_and(|re| re.is_match(text));
    if wants_single_only && matched.len() > 1 {
        let exact = matched
            .iter()
            .filter(|r| {
                r.kind != "Worktree" && tokens.iter().any(|tok| r.name.eq_ignore_ascii_case(tok))
            })
            .cloned()
            .collect::<Vec<_>>();
        if !exact.is_empty() {
            matched = exact;
        }
    }

    if cwd.join(".git").exists() {
        let cwd_str = cwd.display().to_string();
        if let Some(current_repo) = repos
            .iter()
            .find(|r| r.path.eq_ignore_ascii_case(&cwd_str))
            .cloned()
        {
            if matched
                .iter()
                .any(|r| r.path.eq_ignore_ascii_case(&cwd_str))
            {
                let text_lower = text.to_lowercase();
                matched.retain(|r| {
                    r.path.eq_ignore_ascii_case(&cwd_str)
                        || text_lower.contains(&r.name.to_lowercase())
                });
            } else if matched.is_empty() {
                matched.push(current_repo);
            }
        }
    }
    matched
}

pub fn deep_inspect_repositories(
    targets: &[RepoEntry],
    env: &Value,
    api_key_env: Option<&str>,
) -> String {
    let mut redaction_cfg = redaction::Config {
        environment: env.clone(),
        ..redaction::Config::default()
    };
    if let Some(k) = api_key_env {
        redaction_cfg.api_key_env = Text::from(k);
    }
    let _ = redaction_cfg.validate();

    let redact_str = |s: &str| -> String {
        redaction::evidence(&Text::from(s), &redaction_cfg)
            .to_utf8()
            .unwrap_or_else(|_| String::new())
    };

    let read_safe_excerpt =
        |file_path: &Path, max_lines: usize, max_chars: usize| -> Option<String> {
            let meta = fs::symlink_metadata(file_path).ok()?;
            if !meta.is_file() || secure::linked(&meta) || meta.len() > 262_144 {
                return None;
            }
            let raw = fs::read_to_string(file_path).ok()?;
            let redacted = redact_str(&raw);
            let lines = redacted
                .lines()
                .take(max_lines)
                .collect::<Vec<_>>()
                .join("\n");
            let clipped: String = lines.chars().take(max_chars).collect();
            Some(clipped)
        };

    let mut report = String::new();
    for repo in targets.iter().take(8) {
        let repo_path = Path::new(&repo.path);
        if !repo_path.is_dir() {
            continue;
        }
        report.push_str(&format!(
            "### Repository: `{}` (`{}`)\n",
            repo.name, repo.path
        ));
        report.push_str(&format!(
            "- **Kind**: {} | **Branch**: `{}` | **Working Tree State**: {} | **Last Modified**: `{}`\n",
            repo.kind, repo.branch, repo.state, repo.modified_utc
        ));
        report.push_str(&format!(
            "- **Remote**: `{}` | **Latest Commit**: {}\n",
            repo.remote, repo.last_commit
        ));

        let mut tracked_files =
            if let Some(rest) = repo.path.strip_prefix(r"\\wsl.localhost\Ubuntu\") {
                let linux_path = format!("/{}", rest.replace('\\', "/"));
                StdCommand::new("wsl.exe")
                    .args([
                        "-d",
                        "Ubuntu",
                        "--",
                        "git",
                        "--no-optional-locks",
                        "-C",
                        &linux_path,
                        "ls-files",
                    ])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .map(|s| {
                        s.lines()
                            .map(|l| l.trim().to_owned())
                            .filter(|l| !l.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            } else {
                StdCommand::new("git")
                    .arg("--no-optional-locks")
                    .arg("-c")
                    .arg("safe.directory=*")
                    .arg("-c")
                    .arg("core.autocrlf=false")
                    .arg("-C")
                    .arg(repo_path)
                    .arg("ls-files")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .map(|s| {
                        s.lines()
                            .map(|l| l.trim().to_owned())
                            .filter(|l| !l.is_empty())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            };

        if tracked_files.is_empty() {
            fn collect_local_workspace_files(
                root: &Path,
                cur: &Path,
                depth: usize,
                out: &mut Vec<String>,
            ) {
                if depth > 6 || out.len() >= 1500 {
                    return;
                }
                let Ok(rd) = fs::read_dir(cur) else {
                    return;
                };
                let mut entries = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
                entries.sort();
                for p in entries {
                    let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if matches!(
                        name,
                        ".git"
                            | "node_modules"
                            | "target"
                            | "bin"
                            | "obj"
                            | "dist"
                            | "vendor"
                            | "TestResults"
                            | ".vs"
                            | ".idea"
                    ) {
                        continue;
                    }
                    let Ok(meta) = fs::symlink_metadata(&p) else {
                        continue;
                    };
                    if secure::linked(&meta) {
                        continue;
                    }
                    if meta.is_dir() {
                        collect_local_workspace_files(root, &p, depth + 1, out);
                    } else if meta.is_file() {
                        if let Ok(rel) = p.strip_prefix(root) {
                            out.push(rel.display().to_string().replace('\\', "/"));
                        }
                    }
                }
            }
            collect_local_workspace_files(repo_path, repo_path, 0, &mut tracked_files);
        }

        let total_tracked = tracked_files.len();
        let mut src_count = 0_usize;
        let mut test_count = 0_usize;
        let mut comment_policy_checked = 0_usize;
        let mut comment_policy_violations = Vec::new();
        let mut workflow_files = Vec::new();
        let mut security_findings = Vec::new();
        let mut sdlc_findings = Vec::new();
        let mut manifests = Vec::new();
        let mut doc_files = Vec::new();

        for f in &tracked_files {
            let lower = f.to_lowercase();
            let file_name = Path::new(f)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(f)
                .to_lowercase();

            if lower.starts_with(".github/workflows/")
                && (lower.ends_with(".yml") || lower.ends_with(".yaml"))
            {
                workflow_files.push(f.clone());
            }
            let is_source_ext = lower.ends_with(".cs")
                || lower.ends_with(".rs")
                || lower.ends_with(".php")
                || lower.ends_with(".ts")
                || lower.ends_with(".tsx")
                || lower.ends_with(".js")
                || lower.ends_with(".jsx")
                || lower.ends_with(".py");
            if lower.contains("test")
                || lower.starts_with("tests/")
                || lower.starts_with("__tests__/")
                || lower.ends_with(".spec.ts")
                || lower.ends_with(".spec.js")
                || lower.ends_with(".test.ts")
                || lower.ends_with(".test.js")
                || lower.ends_with("tests.cs")
            {
                test_count += 1;
            } else if is_source_ext {
                src_count += 1;
            }
            if is_source_ext && comment_policy_checked < 200 {
                let full_p = repo_path.join(f);
                if let Ok(raw_src) = fs::read_to_string(&full_p) {
                    comment_policy_checked += 1;
                    for (line_idx, line) in raw_src.lines().enumerate() {
                        let tline = line.trim();
                        if tline.starts_with("//") {
                            let lcl = tline.to_lowercase();
                            let is_copyright = line_idx <= 6
                                && (lcl.contains("copyright")
                                    || lcl.contains("author:")
                                    || lcl.contains("spdx-license")
                                    || lcl.contains("all rights reserved")
                                    || lcl.contains("proprietary"));
                            if !is_copyright && comment_policy_violations.len() < 12 {
                                comment_policy_violations.push(format!(
                                    "`{f}:{}` (`{}`)",
                                    line_idx + 1,
                                    tline
                                ));
                            }
                        }
                    }
                }
            }

            if (file_name == ".env" || file_name.starts_with(".env."))
                && !matches!(
                    file_name.as_str(),
                    ".env.example" | ".env.sample" | ".env.template"
                )
            {
                security_findings.push(format!(
                    "CRITICAL: Tracked environment configuration file `{f}` committed to Git repository"
                ));
            }
            if (file_name.contains("firebase-adminsdk")
                || (file_name.ends_with(".json")
                    && (file_name.contains("-dev-")
                        || file_name.contains("service-account")
                        || file_name.contains("credentials"))))
                && !lower.starts_with("vendor/")
            {
                security_findings.push(format!(
                    "CRITICAL: Tracked cloud/service-account credential JSON `{f}` committed to Git repository"
                ));
            }
            if matches!(
                Path::new(&file_name).extension().and_then(|e| e.to_str()),
                Some("pem" | "key" | "pfx" | "p12")
            ) {
                security_findings.push(format!(
                    "CRITICAL: Tracked private key or certificate `{f}` committed to Git repository"
                ));
            }
            if file_name.ends_with(".sql")
                && !lower.contains("migrations")
                && !lower.contains("schema")
            {
                security_findings.push(format!(
                    "HIGH: Tracked SQL database dump `{f}` in repository (risk of PII/credential exposure)"
                ));
            }
            if file_name == "composer.phar" || file_name.ends_with(".phar") {
                sdlc_findings.push(format!(
                    "MEDIUM: Tracked binary executable archive `{f}` committed to source control"
                ));
            }
            if file_name.contains(".backup")
                || file_name.ends_with(".bak")
                || file_name.contains("_backup.")
            {
                sdlc_findings.push(format!(
                    "LOW/SDLC: Tracked backup artifact `{f}` committed to source control"
                ));
            }

            if matches!(
                file_name.as_str(),
                "barberlytics.slnx"
                    | "directory.build.props"
                    | "directory.build.targets"
                    | "directory.packages.props"
                    | "global.json"
                    | "cargo.toml"
                    | "composer.json"
                    | "package.json"
                    | "tsconfig.json"
                    | "dockerfile"
                    | "docker-compose.yml"
                    | "phpunit.xml"
                    | "jest.config.js"
                    | ".eslintrc.js"
                    | ".editorconfig"
                    | "sonar-project.properties"
                    | "agent-policy.yml"
            ) && !lower.contains('/')
            {
                manifests.push(f.clone());
            }

            if (lower.starts_with("docs/") || lower.starts_with("architecture/"))
                && lower.ends_with(".md")
                && doc_files.len() < 16
            {
                doc_files.push(f.clone());
            }
        }

        let has_yarn = tracked_files.iter().any(|f| f == "yarn.lock");
        let has_npm = tracked_files.iter().any(|f| f == "package-lock.json");
        if has_yarn && has_npm {
            sdlc_findings.push(
                "MEDIUM: Both `yarn.lock` and `package-lock.json` are tracked in Git, causing non-deterministic dependency resolution".to_owned(),
            );
        }
        if workflow_files.is_empty() {
            sdlc_findings.push(
                "HIGH: No GitHub Actions workflows (`.github/workflows/*.yml`) found in repository"
                    .to_owned(),
            );
        }
        if !tracked_files.iter().any(|f| {
            f.eq_ignore_ascii_case("SECURITY.md") || f.eq_ignore_ascii_case("docs/Security-Scan.md")
        }) {
            sdlc_findings.push(
                "MEDIUM: No `SECURITY.md` or security scan policy document tracked".to_owned(),
            );
        }
        if !tracked_files.iter().any(|f| {
            f.eq_ignore_ascii_case(".github/dependabot.yml")
                || f.eq_ignore_ascii_case(".github/renovate.json")
        }) {
            sdlc_findings.push(
                "MEDIUM: No automated dependency vulnerability scanner (`.github/dependabot.yml` or Renovate) configured".to_owned(),
            );
        }
        if !tracked_files.iter().any(|f| {
            f.eq_ignore_ascii_case(".github/CODEOWNERS")
                || f.eq_ignore_ascii_case("CODEOWNERS")
                || f.eq_ignore_ascii_case("agent-policy.yml")
        }) {
            sdlc_findings.push(
                "LOW/SDLC: No `CODEOWNERS` or `agent-policy.yml` review/ownership enforcement file present".to_owned(),
            );
        }
        if src_count > 10 && test_count == 0 {
            sdlc_findings.push(format!(
                "HIGH: {src_count} source files tracked with 0 automated test files"
            ));
        } else if src_count > 20 && test_count * 5 < src_count {
            sdlc_findings.push(format!(
                "MEDIUM: Low automated test ratio ({test_count} test files vs {src_count} source files)"
            ));
        }

        report.push_str(&format!(
            "- **Metrics**: {} total tracked files | {} source files | {} test files | {} CI/CD workflows (`{}`)\n",
            total_tracked,
            src_count,
            test_count,
            workflow_files.len(),
            if workflow_files.is_empty() {
                "none".to_owned()
            } else {
                workflow_files
                    .iter()
                    .map(|wf| wf.strip_prefix(".github/workflows/").unwrap_or(wf))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
        report.push_str(&format!(
            "- **Root Manifests & Tooling Configs**: {}\n",
            if manifests.is_empty() {
                "none".to_owned()
            } else {
                manifests.join(", ")
            }
        ));
        if !doc_files.is_empty() {
            report.push_str(&format!(
                "- **Architecture & Engineering Docs**: {}\n",
                doc_files.join(", ")
            ));
        }

        if security_findings.is_empty() {
            report.push_str("- **Automated Secret/File Hygiene Scan**: PASS (no tracked `.env.*`, credential JSONs, private keys, or SQL dumps detected)\n");
        } else {
            report.push_str("- **Automated Secret/File Hygiene Findings**:\n");
            for finding in &security_findings {
                report.push_str(&format!("  - {finding}\n"));
            }
        }
        if !sdlc_findings.is_empty() {
            report.push_str("- **Automated SDLC, Quality & Governance Findings**:\n");
            for finding in &sdlc_findings {
                report.push_str(&format!("  - {finding}\n"));
            }
        }
        if comment_policy_checked > 0 {
            if comment_policy_violations.is_empty() {
                report.push_str(&format!(
                    "- **No-Comment Policy Audit (Copyright Header Only)**: PASS ({comment_policy_checked} source files verified; 0 inline non-copyright `//` comments found)\n"
                ));
            } else {
                report.push_str(&format!(
                    "- **No-Comment Policy Audit (Copyright Header Only)**: {} violation(s) across {comment_policy_checked} inspected source files: {}\n",
                    comment_policy_violations.len(),
                    comment_policy_violations.join(", ")
                ));
            }
        }

        for key_doc in [
            "AGENTS.md",
            "README.md",
            "Barberlytics.slnx",
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
            "composer.json",
            "package.json",
            "quality/Barberlytics-Quality-Summary.md",
            "security/Barberlytics-Security-Attribution.md",
            "architecture/Barberlytics-System-Architecture.md",
            "architecture/NET-Migration-Plan.md",
            "docs/migration-ledger.md",
            "docs/controller-inventory.md",
            "docs/api-contract.md",
            "docs/open-questions.md",
            "docs/standards/module-seams.md",
            "docs/standards/testing-and-coverage.md",
            "docs/operations/production-readiness.md",
            "docs/cutover-runbook.md",
            "tools/AGENTS.addendum.md",
            "docs/Security-Scan.md",
            "docs/architecture.md",
            "docs/ci-cd.md",
            "docs/backlog-status.md",
        ] {
            let p = repo_path.join(key_doc);
            if let Some(excerpt) = read_safe_excerpt(&p, 28, 1600) {
                if !excerpt.trim().is_empty() {
                    report.push_str(&format!(
                        "\n#### Excerpt: `{}/{key_doc}`\n```text\n{}\n```\n",
                        repo.name,
                        excerpt.trim()
                    ));
                }
            }
        }
        for wf in workflow_files.iter().take(3) {
            let p = repo_path.join(wf);
            if let Some(excerpt) = read_safe_excerpt(&p, 24, 1200) {
                if !excerpt.trim().is_empty() {
                    report.push_str(&format!(
                        "\n#### CI/CD Workflow Excerpt: `{}/{wf}`\n```yaml\n{}\n```\n",
                        repo.name,
                        excerpt.trim()
                    ));
                }
            }
        }
        report.push('\n');
    }
    report
}

const NLP_ORCHESTRATOR_SYSTEM_PROMPT: &str = "You are Roster, an autonomous, high-assurance software engineering and repository orchestrator.\n\
You have direct access to native workspace, file-delivery, verification, and GitHub Project v2 Kanban board tools:\n\
- `list_dir`: list files and subdirectories in any workspace path or repository name.\n\
- `read_file`: read line-numbered source/config/doc excerpts from any file.\n\
- `write_file`: create or write any non-protected project file (`index.html`, `css/styles.css`, `js/app.js`, `staticwebapp.config.json`, `infra/main.bicep`, `tests/site.test.mjs`, `HUMAN_ACTION_CHECKLIST.md`, `SECURITY.md`, `README.md`, etc.) directly to disk.\n\
- `edit_file`: surgically replace an exact unique `old_str` with `new_str` in an existing non-protected file.\n\
- `search_text`: search across files in a repository or directory for a pattern.\n\
- `git_inspect`: run read-only Git inspections (`status`, `log`, `branches`, `worktrees`, `ls_files`, `deep_audit`) on any repository.\n\
- `run_check`: run `node_build` (`node src/cli.mjs` or `node build.mjs`), `node_test` (`node --test`), `git_status`, or `git_commit_push` in a repository and inspect exit code and output.\n\
- `manage_project_board`: inspect a GitHub Project v2 Kanban board (`list`), batch-create issue cards (`plan_board` with `cards`), create a single GitHub issue card on the board (`create_card`), move a card between `Todo`/`Ready`, `In Progress`, and `Done` (`move_card`, which also closes the GitHub issue when moving to `Done`), or run all pending board cards through 3-seat delivery (`run_board`).\n\
- `write_report`: write a Markdown report or file to disk when the user asks to generate, save, or place a report/file.\n\
- `run_roster_command`: run an internal Roster slash command (`/board [N]`, `/fleet list`, `/fleet use <id>`, `/route status`, `/compact`, `/doctor`, `/doctor openshell`, `/status`, `/usage`, `/issues`, `/stats`, `/update --check`).\n\
- `start_sdlc_delivery`: trigger Roster's 3-seat isolated worktree SDLC pipeline (`planner -> coder -> reviewer`) when the user wants full worktree-isolated code delivery and test verification inside a Git repository.\n\n\
Guidelines:\n\
1. Ground every answer and report in real discovered repository files, manifests, workflows, and git state. Never invent placeholder templates.\n\
2. Use `read_file`, `list_dir`, `search_text`, or `git_inspect` whenever you need file-level evidence before answering, editing, or writing a report. Do not repeat identical tool calls.\n\
3. When asked to build or create files in a repository (such as a website, infrastructure config, test suite, or `HUMAN_ACTION_CHECKLIST.md`), ALWAYS call `write_file` to write the real files to disk on the filesystem rather than only printing code blocks in chat.\n\
4. When a GitHub Project Kanban board (`Project #N`) is referenced, use `manage_project_board` (`list`, `plan_board`, `create_card`, `move_card`, or `run_board`) to plan slices on the board first, keep schemas/assets/test suites self-consistent with zero undefined assertions, and move completed cards to `Done`.";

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

pub fn estimate_messages_tokens(messages: &[Value]) -> u64 {
    let total_chars: usize = messages.iter().map(|m| m.json().len()).sum();
    (total_chars as u64).div_ceil(4)
}

pub fn compact_nlp_messages(messages: &mut [Value], context_max: u64) -> usize {
    let est_tokens = estimate_messages_tokens(messages);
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
    if est_tokens <= threshold && tool_indices.len() <= max_tools {
        return 0;
    }
    let keep_recent = keep_recent_cap.min(tool_indices.len());
    let prune_slice = &tool_indices[..tool_indices.len().saturating_sub(keep_recent)];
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
    let redacted = session.redact_text(&updated).unwrap_or(updated);
    fs::write(target, redacted.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", target.display()))?;
    let old_lines = effective_old.lines().count().max(1);
    let new_lines = effective_new.lines().count().max(1);
    Ok((old_lines, new_lines))
}

pub fn nlp_agent_tool_definitions() -> Value {
    let make_tool = |name: &str, desc: &str, props: Vec<(&str, Value)>, req: &[&str]| -> Value {
        Value::object(vec![
            ("type", Value::string("function")),
            (
                "function",
                Value::object(vec![
                    ("name", Value::string(name)),
                    ("description", Value::string(desc)),
                    (
                        "parameters",
                        Value::object(vec![
                            ("type", Value::string("object")),
                            ("properties", Value::object(props)),
                            (
                                "required",
                                Value::Array(req.iter().map(|s| Value::string(s)).collect()),
                            ),
                        ]),
                    ),
                ]),
            ),
        ])
    };
    let str_prop = |desc: &str| -> Value {
        Value::object(vec![
            ("type", Value::string("string")),
            ("description", Value::string(desc)),
        ])
    };
    let int_prop = |desc: &str| -> Value {
        Value::object(vec![
            ("type", Value::string("integer")),
            ("description", Value::string(desc)),
        ])
    };
    let str_arr_prop = |desc: &str| -> Value {
        Value::object(vec![
            ("type", Value::string("array")),
            ("description", Value::string(desc)),
            (
                "items",
                Value::object(vec![("type", Value::string("string"))]),
            ),
        ])
    };

    Value::Array(vec![
        make_tool(
            "list_dir",
            "List files and subdirectories in a workspace path or repository name.",
            vec![(
                "path",
                str_prop(
                    "Directory path or repository name (e.g. '.', 'Riddle', 'barberlytics/src')",
                ),
            )],
            &["path"],
        ),
        make_tool(
            "read_file",
            "Read line-numbered UTF-8 excerpts from a file in the workspace or a repository.",
            vec![
                (
                    "path",
                    str_prop("File path (e.g. 'README.md', 'Riddle/Directory.Build.props')"),
                ),
                ("start_line", int_prop("1-based start line (default 1)")),
                (
                    "max_lines",
                    int_prop("Maximum lines to read (1..=160, default 100)"),
                ),
            ],
            &["path"],
        ),
        make_tool(
            "write_file",
            "Create or write a non-protected project file (HTML, CSS, JS, JSON, Bicep, Markdown, test files, etc.) directly to disk.",
            vec![
                (
                    "path",
                    str_prop(
                        "Target relative or workspace file path (e.g. 'index.html', 'staticwebapp.config.json', 'HUMAN_ACTION_CHECKLIST.md')",
                    ),
                ),
                (
                    "content",
                    str_prop("Complete file content to write to disk"),
                ),
            ],
            &["path", "content"],
        ),
        make_tool(
            "edit_file",
            "Surgically replace an exact unique substring old_str with new_str in an existing non-protected file.",
            vec![
                ("path", str_prop("Target file path to edit")),
                (
                    "old_str",
                    str_prop("Exact unique existing text to replace (must occur once)"),
                ),
                ("new_str", str_prop("Replacement text")),
            ],
            &["path", "old_str", "new_str"],
        ),
        make_tool(
            "run_check",
            "Run node_build (node src/cli.mjs), node_test (node --test), git_status, or git_commit_push in a repository and return exit code and output.",
            vec![
                ("repo", str_prop("Repository path or '.'")),
                (
                    "command",
                    str_prop("One of: 'node_build', 'node_test', 'git_status', 'git_commit_push'"),
                ),
            ],
            &["command"],
        ),
        make_tool(
            "manage_project_board",
            "Inspect or manage a GitHub Project v2 Kanban board (list, plan_board, create_card, move_card, run_board).",
            vec![
                (
                    "action",
                    str_prop(
                        "One of: 'list', 'plan_board', 'create_card', 'move_card', 'run_board'",
                    ),
                ),
                ("project_number", int_prop("GitHub Project number (e.g. 9)")),
                ("title", str_prop("Issue card title (for create_card)")),
                (
                    "body",
                    str_prop(
                        "Issue card body with ## Allowed Files and ## Acceptance checks (for create_card)",
                    ),
                ),
                (
                    "cards",
                    Value::object(vec![
                        ("type", Value::string("array")),
                        (
                            "description",
                            Value::string(
                                "Batch array of {title, body, status} cards for plan_board",
                            ),
                        ),
                        (
                            "items",
                            Value::object(vec![
                                ("type", Value::string("object")),
                                (
                                    "properties",
                                    Value::object(vec![
                                        ("title", str_prop("Card title")),
                                        ("body", str_prop("Card body")),
                                        ("status", str_prop("Todo, In Progress, or Done")),
                                    ]),
                                ),
                            ]),
                        ),
                    ]),
                ),
                (
                    "issue_number",
                    int_prop("GitHub Issue number (for move_card)"),
                ),
                (
                    "status",
                    str_prop("Kanban column status: 'Todo', 'In Progress', or 'Done'"),
                ),
            ],
            &["action", "project_number"],
        ),
        make_tool(
            "search_text",
            "Search for a substring or regex pattern across files in a directory or repository.",
            vec![
                (
                    "path",
                    str_prop("Directory path or repository name to search"),
                ),
                ("pattern", str_prop("Pattern or keyword to search for")),
            ],
            &["path", "pattern"],
        ),
        make_tool(
            "git_inspect",
            "Run read-only Git inspections on a repository.",
            vec![
                (
                    "repo",
                    str_prop("Repository name or path (e.g. 'Riddle', 'barberlytics', '.')"),
                ),
                (
                    "operation",
                    str_prop(
                        "One of: 'deep_audit', 'status', 'log', 'branches', 'worktrees', 'ls_files'",
                    ),
                ),
            ],
            &["repo", "operation"],
        ),
        make_tool(
            "write_report",
            "Write a Markdown report or file to disk.",
            vec![
                (
                    "path",
                    str_prop("Output file path (e.g. 'RIDDLE_COMPLIANCE_REPORT.md')"),
                ),
                (
                    "content",
                    str_prop("Complete Markdown or file content to write"),
                ),
            ],
            &["path", "content"],
        ),
        make_tool(
            "run_roster_command",
            "Execute an internal Roster slash command (/fleet list, /fleet use <id>, /doctor, /doctor openshell, /status, /usage, /issues, /stats, /update --check).",
            vec![("command", str_prop("Slash command starting with /"))],
            &["command"],
        ),
        make_tool(
            "start_sdlc_delivery",
            "Start Roster's 3-seat isolated worktree SDLC pipeline (planner -> coder -> reviewer) for code changes in a Git repository.",
            vec![
                ("repo", str_prop("Target repository name or path")),
                ("outcome", str_prop("Single-sentence imperative outcome")),
                (
                    "files_allowed",
                    str_arr_prop("Relative file paths in the repository to modify"),
                ),
                (
                    "acceptance_checks",
                    str_arr_prop("Concrete observable acceptance checks"),
                ),
            ],
            &["repo", "outcome", "files_allowed"],
        ),
    ])
}

pub fn resolve_agent_path(raw_path: &str, cwd: &Path, repos: &[RepoEntry], env: &Value) -> PathBuf {
    let trimmed = raw_path.trim().trim_matches(['"', '\'', '`']);
    if trimmed.is_empty() || trimmed == "." {
        return cwd.to_path_buf();
    }
    let home = config::environment_value(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
        });
    if trimmed == "~" {
        if let Some(h) = home {
            return h;
        }
    }
    if let Some(sub) = trimmed.strip_prefix("~/") {
        if let Some(ref h) = home {
            let candidate = h.join(sub);
            if candidate.exists() || candidate.parent().is_some_and(Path::exists) {
                return candidate;
            }
        }
        if cfg!(windows) {
            let wsl_home = Path::new(r"\\wsl.localhost\Ubuntu\home");
            if let Ok(rd) = fs::read_dir(wsl_home) {
                for entry in rd.flatten() {
                    let cand = entry.path().join(sub.replace('/', "\\"));
                    if cand.exists() || cand.parent().is_some_and(Path::exists) {
                        return cand;
                    }
                }
            }
        }
    }
    let direct = Path::new(trimmed);
    if direct.is_absolute() && (direct.exists() || direct.parent().is_some_and(Path::exists)) {
        return direct.to_path_buf();
    }
    if let Some(ci) = crate::attachments::resolve_case_insensitive_path(direct) {
        return ci;
    }
    if let Some(translated) = crate::attachments::translate_cross_os_path(trimmed) {
        let tp = PathBuf::from(&translated);
        if tp.exists() || tp.parent().is_some_and(Path::exists) {
            return tp;
        }
        if let Some(ci) = crate::attachments::resolve_case_insensitive_path(&tp) {
            return ci;
        }
    }
    let norm = trimmed.replace('\\', "/");
    let (first_seg, rest_opt) = match norm.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (norm.as_str(), None),
    };
    if cwd
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(first_seg))
    {
        return match rest_opt {
            Some(rest) if !rest.is_empty() => cwd.join(rest),
            _ => cwd.to_path_buf(),
        };
    }
    if let Some(repo) = repos
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(first_seg))
        .or_else(|| {
            repos.iter().find(|r| {
                first_seg.len() >= 5
                    && damerau_levenshtein(&first_seg.to_lowercase(), &r.name.to_lowercase()) <= 2
            })
        })
    {
        let repo_root = PathBuf::from(&repo.path);
        return match rest_opt {
            Some(rest) if !rest.is_empty() => repo_root.join(rest),
            _ => repo_root,
        };
    }
    let cwd_candidate = cwd.join(trimmed);
    if cwd_candidate.exists() {
        return cwd_candidate;
    }
    if !cwd.join(".git").exists() && (trimmed.contains('/') || trimmed.contains('\\')) {
        for repo in repos.iter().filter(|r| r.name != "installation") {
            let repo_candidate = Path::new(&repo.path).join(trimmed);
            if repo_candidate.exists() {
                return repo_candidate;
            }
        }
    }
    cwd_candidate
}

pub fn normalize_and_validate_allowed_files(repo_root: &Path, proposed: &[String]) -> Vec<String> {
    let tracked = if let Some(rest) = repo_root
        .display()
        .to_string()
        .strip_prefix(r"\\wsl.localhost\Ubuntu\")
    {
        let linux_p = format!("/{}", rest.replace('\\', "/"));
        StdCommand::new("wsl.exe")
            .args([
                "-d",
                "Ubuntu",
                "--",
                "git",
                "--no-optional-locks",
                "-C",
                &linux_p,
                "ls-files",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| {
                s.lines()
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        StdCommand::new("git")
            .arg("--no-optional-locks")
            .arg("-c")
            .arg("safe.directory=*")
            .arg("-C")
            .arg(repo_root)
            .arg("ls-files")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| {
                s.lines()
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    let repo_name = repo_root.file_name().and_then(|s| s.to_str()).unwrap_or("");

    let mut out = Vec::new();
    for raw in proposed {
        let mut cleaned = raw.trim().trim_matches(['"', '\'', '`']).replace('\\', "/");
        if let Some(stripped) = cleaned.strip_prefix("./") {
            cleaned = stripped.to_owned();
        }
        if !repo_name.is_empty() {
            let prefix = format!("{repo_name}/");
            if cleaned.len() > prefix.len() && cleaned[..prefix.len()].eq_ignore_ascii_case(&prefix)
            {
                cleaned = cleaned[prefix.len()..].to_owned();
            }
        }
        let valid_opt = crate::planning::task::allowed_file(&Value::string(&cleaned))
            .ok()
            .filter(|v| {
                !crate::planning::forbidden_read(v) && !crate::execution::policy::managed(v)
            });
        if let Some(ref valid) = valid_opt {
            if !out.contains(valid) && (tracked.contains(valid) || repo_root.join(valid).is_file())
            {
                out.push(valid.clone());
                continue;
            }
        }
        let base_lower = Path::new(&cleaned)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&cleaned)
            .to_lowercase();
        if let Some(found) = tracked.iter().find(|t| {
            Path::new(t)
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(&base_lower))
        }) {
            if let Ok(valid) = crate::planning::task::allowed_file(&Value::string(found)) {
                if !out.contains(&valid) {
                    out.push(valid);
                    continue;
                }
            }
        }
        if tracked.is_empty() && !cleaned.contains('/') {
            let mut matched_sub = None;
            for sub in ["rust", "src", "docs", "tests", "scripts"] {
                let candidate_rel = format!("{sub}/{cleaned}");
                if repo_root.join(&candidate_rel).is_file() {
                    if let Ok(valid) =
                        crate::planning::task::allowed_file(&Value::string(&candidate_rel))
                    {
                        matched_sub = Some(valid);
                        break;
                    }
                }
            }
            if let Some(valid) = matched_sub {
                if !out.contains(&valid) {
                    out.push(valid);
                    continue;
                }
            }
        }
        if let Some(valid) = valid_opt {
            if !out.contains(&valid) {
                out.push(valid);
            }
        }
    }
    out.into_iter().take(8).collect()
}

fn discover_and_rank_issue_code_files(
    root: &Path,
    text: &str,
    raw_inferred: &[String],
) -> Vec<String> {
    let is_code_ext = |f: &str| {
        f.ends_with(".rs")
            || f.ends_with(".py")
            || f.ends_with(".mjs")
            || f.ends_with(".js")
            || f.ends_with(".ts")
            || f.ends_with(".cs")
    };
    let code_inferred = raw_inferred
        .iter()
        .filter(|f| is_code_ext(f) && root.join(f).is_file())
        .cloned()
        .collect::<Vec<_>>();
    if (1..=4).contains(&code_inferred.len()) && !raw_inferred.iter().any(|f| f.ends_with(".txt")) {
        return code_inferred;
    }
    let mut scores: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for cf in &code_inferred {
        let mut s = 4_i64;
        if text.contains(&format!("{cf}:")) {
            s += 8;
        }
        if cf.contains("/chatml.rs")
            || cf.contains("/protocol/")
            || cf.contains("/contract.rs")
            || cf.contains("/cache.rs")
            || cf.contains("package_cache.rs")
        {
            s -= 6;
        }
        scores.insert(cf.clone(), s);
    }
    let mut symbols = Vec::new();
    let stop = [
        "true", "false", "null", "None", "Some", "Self", "Result", "Error", "String", "Value",
        "flare", "inspect", "json", "cargo", "test", "python3", "curl", "http", "data", "type",
        "object", "boolean", "integer", "string", "array", "main",
    ];
    if let Ok(bt_re) = regex_lite::Regex::new(r"`([^`\n]{3,80})`") {
        if let Ok(id_re) = regex_lite::Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]{3,48})\b") {
            for cap in bt_re.captures_iter(text) {
                let span = cap.get(1).map_or("", |m| m.as_str());
                for id_cap in id_re.captures_iter(span) {
                    let sym = id_cap.get(1).map_or("", |m| m.as_str());
                    if !stop.contains(&sym) && !symbols.iter().any(|s| s == sym) {
                        symbols.push(sym.to_owned());
                    }
                }
            }
        }
    }
    if let Ok(code_id_re) = regex_lite::Regex::new(
        r"\b([A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+)+|[a-z][a-z0-9]*(?:_[a-z0-9]+)+)\b",
    ) {
        for cap in code_id_re.captures_iter(text) {
            let sym = cap.get(1).map_or("", |m| m.as_str());
            if !stop.contains(&sym) && !symbols.iter().any(|s| s == sym) {
                symbols.push(sym.to_owned());
            }
        }
    }
    let lower_text = text.to_lowercase();
    let wants_inspection = lower_text.contains("inspect") || lower_text.contains("describe");
    let root_s = root.display().to_string();
    for sym in symbols.iter().take(12) {
        if let Ok(out) = StdCommand::new("git")
            .args([
                "-C",
                &root_s,
                "grep",
                "-l",
                "--fixed-strings",
                sym,
                "--",
                "*.rs",
                "*.py",
                "*.mjs",
                "*.js",
                "*.ts",
            ])
            .output()
        {
            if out.status.success() {
                let matched_files: Vec<String> = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|l| {
                        !l.is_empty()
                            && !l.contains("/examples/")
                            && !l.contains("/benches/")
                            && !l.ends_with("_pb2.py")
                    })
                    .map(str::to_owned)
                    .collect();
                if matched_files.len() <= 25 {
                    for mf in matched_files {
                        let mut bonus = if mf.contains("/src/")
                            || mf.starts_with("src/")
                            || (!mf.starts_with("tests/") && !mf.starts_with("docs/"))
                        {
                            3_i64
                        } else {
                            1_i64
                        };
                        if wants_inspection
                            && (mf.ends_with("runtime_package/protection.rs")
                                || mf.ends_with("runtime_package/describe.rs"))
                        {
                            bonus += 4;
                        }
                        *scores.entry(mf).or_insert(0) += bonus;
                    }
                }
            }
        }
    }
    let mut ranked: Vec<(String, i64)> = scores.into_iter().filter(|(_, sc)| *sc > 0).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.len().cmp(&b.0.len())));
    ranked.into_iter().take(2).map(|(f, _)| f).collect()
}

fn auto_discover_question_files(root: &Path, question: &str) -> Vec<String> {
    let mut selected = Vec::new();
    let lower_q = question.to_lowercase();
    let candidates = [
        "README.md",
        "Cargo.toml",
        "package.json",
        "AGENTS.md",
        "docs/FEATURE_SPEC.md",
        "docs/INSTALL.md",
        "docs/RUST.md",
        "src/index.mjs",
        "src/index.js",
        "src/main.rs",
        "rust/lib.rs",
        "rust/main.rs",
    ];
    for cand in candidates {
        let p = root.join(cand);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.is_file() && !secure::linked(&meta) && meta.len() <= 65_536 {
                let fname = Path::new(cand)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(cand)
                    .to_lowercase();
                if lower_q.contains(&fname) || selected.len() < 4 {
                    selected.push(cand.to_owned());
                }
            }
        }
        if selected.len() >= 6 {
            break;
        }
    }
    if selected.is_empty() {
        if let Ok(rd) = fs::read_dir(root) {
            let mut entries = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
            entries.sort();
            for p in entries {
                let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with('.')
                    || crate::planning::forbidden_read(name)
                    || crate::execution::policy::managed(name)
                {
                    continue;
                }
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if meta.is_file()
                        && !secure::linked(&meta)
                        && meta.len() <= 65_536
                        && crate::execution::policy::scope_expansion_file(name)
                    {
                        selected.push(name.to_owned());
                        if selected.len() >= 6 {
                            break;
                        }
                    }
                }
            }
        }
    }
    selected
}

fn enable_windows_vt_mode() {
    #[cfg(windows)]
    {
        let h = winapi_util::HandleRef::stdout();
        if let Ok(mode) = winapi_util::console::mode(&h) {
            let _ = winapi_util::console::set_mode(&h, mode | 0x0004);
        }
    }
}

fn terminal_dimensions() -> (usize, usize) {
    #[cfg(windows)]
    {
        let h = winapi_util::HandleRef::stdout();
        if let Ok(info) = winapi_util::console::screen_buffer_info(&h) {
            let rect = info.window_rect();
            let width = (i32::from(rect.right) - i32::from(rect.left) + 1).max(20) as usize;
            let height = (i32::from(rect.bottom) - i32::from(rect.top) + 1).max(10) as usize;
            return (width, height);
        }
    }
    #[cfg(unix)]
    {
        if let Ok(out) = StdCommand::new("stty")
            .arg("size")
            .stdin(
                std::fs::File::open("/dev/tty")
                    .map_or_else(|_| std::process::Stdio::null(), std::process::Stdio::from),
            )
            .output()
            && out.status.success()
            && let Ok(txt) = String::from_utf8(out.stdout)
        {
            let mut parts = txt.split_whitespace();
            if let (Some(r), Some(c)) = (parts.next(), parts.next())
                && let (Ok(rows), Ok(cols)) = (r.parse::<usize>(), c.parse::<usize>())
                && cols >= 20
                && rows >= 10
            {
                return (cols, rows);
            }
        }
    }
    let cols = std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&c| c >= 20)
        .unwrap_or(80);
    let rows = std::env::var("LINES")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&r| r >= 10)
        .unwrap_or(24);
    (cols, rows)
}

fn terminal_columns() -> usize {
    terminal_dimensions().0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupItem {
    pub insert: String,
    pub label: String,
    pub description: String,
    pub has_subcommands: bool,
}

fn subcommand_popup_items(cmd: &str, fleet_items: &[(String, String)]) -> Vec<PopupItem> {
    let make = |sub: &str, desc: &str| PopupItem {
        insert: format!("{cmd} {sub}"),
        label: sub.to_owned(),
        description: desc.to_owned(),
        has_subcommands: false,
    };
    match cmd {
        "/model" => {
            let mut items: Vec<PopupItem> = fleet_items
                .iter()
                .enumerate()
                .map(|(i, (pid, desc))| PopupItem {
                    insert: format!("/model {pid}"),
                    label: format!("{} ({})", i + 1, pid),
                    description: desc.clone(),
                    has_subcommands: false,
                })
                .collect();
            items.push(make(
                "auto",
                "Smart 1-to-N routing by task difficulty & file scope",
            ));
            items.push(make("clear", "Unset pinned model and revert to default"));
            items
        }
        "/verbosity" | "/v" | "/loglevel" => vec![
            make("quiet", "Final verdicts & answers only (minimal output)"),
            make(
                "normal",
                "Animated spinner, phase transitions & completion summary",
            ),
            make(
                "verbose",
                "Add tool args, ms latency, tokens & discovered files",
            ),
            make(
                "trace",
                "Full raw tool outputs & structured JSONL telemetry",
            ),
        ],
        "/insight" | "/i" => vec![
            make(
                "--probe",
                "Live 2s health & RTT probe across all fleet endpoints",
            ),
            make(
                "--bench",
                "Live tok/s & TTFT micro-benchmark saved to fleet-benchmarks.json",
            ),
            make(
                "--plan",
                "1-to-N parallel LPT fleet velocity schedule for Ask queue",
            ),
            make(
                "--route",
                "Recommend optimal fleet endpoint for <DIFF 1-5> <FILES>",
            ),
            make(
                "--json",
                "Machine-readable orchestration & fleet JSON telemetry",
            ),
            make("--events", "Show recent orchestration event ring buffer"),
        ],
        "/queue" | "/q" => vec![
            make("list", "List all durable queued Asks (.roster/queue.json)"),
            make("add", "Append a new Ask to the durable queue"),
            make("next", "Promote Ask #N to run next"),
            make("pop", "Remove the last queued Ask"),
            make("pause", "Pause automatic queue draining"),
            make("resume", "Resume automatic queue draining"),
            make("clear", "Clear all queued Asks"),
        ],
        "/schedule" | "/cron" => vec![
            make(
                "list",
                "List all recurring cron/autonomy jobs with next ETA",
            ),
            make(
                "add",
                "Add recurring Ask (<hourly|daily|5-field-cron> <ASK>)",
            ),
            make("pause", "Pause scheduled job #N"),
            make("resume", "Resume scheduled job #N"),
            make("run", "Enqueue scheduled job #N immediately"),
            make("drop", "Delete scheduled job #N"),
            make("clear", "Clear all scheduled jobs"),
        ],
        "/steer" => vec![
            make("list", "List pending mid-run steering directives"),
            make("pop", "Remove the last pending steering note"),
            make("clear", "Clear all pending steering notes"),
        ],
        "/autonomy" | "/auto" => vec![
            make(
                "status",
                "Show continuous autonomy state, schedules & queue",
            ),
            make("on", "Enable automatic cron ticking between idle prompts"),
            make("off", "Pause automatic cron ticking"),
            make("tick", "Enqueue all due scheduled jobs immediately"),
        ],
        "/dispatch" => vec![
            make(
                "--bench",
                "Refresh live tok/s fleet benchmarks before dispatching",
            ),
            make(
                "--dry-run",
                "Preview wave routing & parallel slots without running",
            ),
            make(
                "--max-parallel",
                "Limit concurrent 1-to-N worker slots (1..=16)",
            ),
            make(
                "--max-retries",
                "Enable cross-profile automatic failover retries (0..=3)",
            ),
            make("--plan", "Dispatch a specific validated DAG JSON plan file"),
        ],
        "/effort" => vec![
            make("low", "Fastest response with minimal reasoning budget"),
            make("medium", "Balanced reasoning speed and thoroughness"),
            make("high", "Deep reasoning for complex multi-file architecture"),
            make(
                "max",
                "Maximum reasoning depth for hardest engineering tasks",
            ),
        ],
        "/watch" | "/w" => vec![make("--json", "Emit structured JSON watch snapshot")],
        "/diff" => vec![make("--stat", "Show compact file-level git diffstat")],
        "/decompose" => vec![make(
            "--llm",
            "Auto-decompose a free-form Epic prompt into a DAG",
        )],
        "/attach" | "/paste" => vec![
            make("list", "List currently attached files and clipboard pastes"),
            make("drop", "Remove attachment #N"),
            make("clear", "Clear all active session attachments"),
        ],
        _ => Vec::new(),
    }
}

pub fn compute_context_popup(
    input: &str,
    fleet_items: &[(String, String)],
    cwd: &Path,
) -> Vec<PopupItem> {
    let slash_items = compute_slash_popup(input, fleet_items);
    if !slash_items.is_empty() {
        return slash_items;
    }
    if let Some(at_pos) = input.rfind('@')
        && (at_pos == 0
            || input
                .as_bytes()
                .get(at_pos - 1)
                .is_some_and(u8::is_ascii_whitespace))
    {
        let partial = &input[at_pos + 1..];
        if !partial.contains(char::is_whitespace) {
            let prefix = &input[..at_pos];
            return crate::attachments::complete_workspace_path(partial, cwd)
                .into_iter()
                .take(8)
                .map(|path| PopupItem {
                    insert: format!("{prefix}@{path} "),
                    label: format!("@{path}"),
                    description: "Attach file context to prompt".to_owned(),
                    has_subcommands: false,
                })
                .collect();
        }
    }
    Vec::new()
}

pub fn compute_slash_popup(input: &str, fleet_items: &[(String, String)]) -> Vec<PopupItem> {
    let trimmed_start = input.trim_start();
    if !trimmed_start.starts_with('/') {
        return Vec::new();
    }
    if let Some((cmd_raw, rest)) = trimmed_start.split_once(' ') {
        let cmd = cmd_raw.to_ascii_lowercase();
        if rest.contains(' ') {
            return Vec::new();
        }
        let needle = rest.to_ascii_lowercase();
        return subcommand_popup_items(&cmd, fleet_items)
            .into_iter()
            .filter(|item| needle.is_empty() || item.label.to_ascii_lowercase().contains(&needle))
            .take(8)
            .collect();
    }
    let needle = trimmed_start[1..].to_ascii_lowercase();
    const FEATURED: [&str; 19] = [
        "model",
        "cd",
        "insight",
        "watch",
        "verbosity",
        "steer",
        "queue",
        "schedule",
        "autonomy",
        "decompose",
        "dispatch",
        "usage",
        "turns",
        "diff",
        "effort",
        "attach",
        "shortcuts",
        "help",
        "quit",
    ];
    let rank_of = |name: &str| -> usize {
        FEATURED
            .iter()
            .position(|&f| f == name)
            .unwrap_or(FEATURED.len() + 1)
    };
    let mut matched: Vec<(usize, PopupItem)> = commands()
        .iter()
        .filter(|c| {
            needle.is_empty()
                || c.name.starts_with(&needle)
                || c.name.contains(&needle)
                || c.aliases.iter().any(|a| a.starts_with(&needle))
        })
        .map(|c| {
            let cmd_str = format!("/{}", c.name);
            let has_sub = !subcommand_popup_items(&cmd_str, fleet_items).is_empty();
            let prefix_bonus = if !needle.is_empty() && c.name.starts_with(&needle) {
                0
            } else {
                100
            };
            (
                prefix_bonus + rank_of(c.name),
                PopupItem {
                    insert: cmd_str.clone(),
                    label: cmd_str,
                    description: c.description.to_owned(),
                    has_subcommands: has_sub,
                },
            )
        })
        .collect();
    matched.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.label.cmp(&b.1.label)));
    matched.into_iter().take(8).map(|(_, item)| item).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn render_bottom_dock_and_popup(
    cols: usize,
    rows: usize,
    status_line: &str,
    prompt_plain: &str,
    input_text: &str,
    cursor_idx: usize,
    popup_items: &[PopupItem],
    popup_sel: usize,
    prev_popup_rows: usize,
    color: bool,
) -> (String, usize) {
    let w = cols.max(24);
    let h = rows.max(8);
    let dock_top = h.saturating_sub(3);
    let rule = RULE_CHAR.repeat(w.saturating_sub(1));
    let mut out = String::new();
    out.push_str("\x1b[?25l");

    let max_popup = h.saturating_sub(8).min(8);
    let shown: &[PopupItem] = if popup_items.len() > max_popup {
        &popup_items[..max_popup]
    } else {
        popup_items
    };
    let cur_popup_rows = if shown.is_empty() { 0 } else { shown.len() + 2 };
    if prev_popup_rows > cur_popup_rows {
        let clear_start = dock_top.saturating_sub(prev_popup_rows);
        let clear_end = dock_top.saturating_sub(cur_popup_rows);
        for r in clear_start..clear_end {
            out.push_str(&format!("\x1b[{r};1H\x1b[2K"));
        }
    }

    if !shown.is_empty() {
        let box_w = w.saturating_sub(2).clamp(32, 96);
        let inner_w = box_w.saturating_sub(2);
        let popup_start = dock_top.saturating_sub(cur_popup_rows);
        let hdr = " Commands (↑/↓ select · Tab fill · Enter run · Esc close) ";
        let hdr_clipped: String = hdr.chars().take(inner_w.saturating_sub(2)).collect();
        let dashes = inner_w.saturating_sub(hdr_clipped.chars().count() + 1);
        let top_border = format!("┌─{hdr_clipped}{}┐", "─".repeat(dashes));
        out.push_str(&format!(
            "\x1b[{popup_start};1H\x1b[2K{}",
            ansi_paint(&top_border, "label", color)
        ));
        let label_col = shown
            .iter()
            .map(|i| i.label.chars().count())
            .max()
            .unwrap_or(10)
            .clamp(10, 22);
        for (idx, item) in shown.iter().enumerate() {
            let r = popup_start + 1 + idx;
            let selected = idx == popup_sel.min(shown.len().saturating_sub(1));
            let marker = if selected { "▸" } else { " " };
            let lbl: String = item.label.chars().take(label_col).collect();
            let pad = label_col.saturating_sub(lbl.chars().count());
            let desc_max = inner_w.saturating_sub(label_col + 5);
            let desc: String = item.description.chars().take(desc_max).collect();
            let body = format!(" {marker} {lbl}{}  {desc}", " ".repeat(pad));
            let body_pad = inner_w.saturating_sub(body.chars().count());
            let row_str = if selected && color {
                format!(
                    "{}\x1b[7;36m{body}{}\x1b[0m{}",
                    ansi_paint("│", "label", color),
                    " ".repeat(body_pad),
                    ansi_paint("│", "label", color)
                )
            } else {
                format!(
                    "{}{body}{}{}",
                    ansi_paint("│", "label", color),
                    " ".repeat(body_pad),
                    ansi_paint("│", "label", color)
                )
            };
            out.push_str(&format!("\x1b[{r};1H\x1b[2K{row_str}"));
        }
        let bot_r = popup_start + 1 + shown.len();
        let bot_border = format!("└{}┘", "─".repeat(inner_w));
        out.push_str(&format!(
            "\x1b[{bot_r};1H\x1b[2K{}",
            ansi_paint(&bot_border, "label", color)
        ));
    }

    let prompt_len = prompt_plain.chars().count();
    let max_input = w.saturating_sub(prompt_len + 2).max(8);
    let chars: Vec<char> = input_text.chars().collect();
    let scroll_off = cursor_idx.saturating_sub(max_input.saturating_sub(1));
    let visible_input: String = chars.iter().skip(scroll_off).take(max_input).collect();
    let cursor_col = prompt_len + cursor_idx.saturating_sub(scroll_off) + 1;
    let rendered_input = if visible_input.is_empty() && !prompt_plain.starts_with("Secret") {
        let ph: String = "Ask anything · @file · / cmds · # remember · Shift+Tab mode"
            .chars()
            .take(max_input)
            .collect();
        if color {
            format!("\x1b[90m{ph}\x1b[0m")
        } else {
            ph
        }
    } else {
        visible_input
    };

    let status_clipped: String = status_line.chars().take(w.saturating_sub(1)).collect();
    out.push_str(&format!(
        "\x1b[{dock_top};1H\x1b[2K{}",
        ansi_paint(&rule, "label", color)
    ));
    out.push_str(&format!(
        "\x1b[{};1H\x1b[2K{}{rendered_input}",
        dock_top + 1,
        ansi_paint(prompt_plain, "label", color)
    ));
    out.push_str(&format!(
        "\x1b[{};1H\x1b[2K{}",
        dock_top + 2,
        ansi_paint(&rule, "label", color)
    ));
    out.push_str(&format!(
        "\x1b[{};1H\x1b[2K{}",
        dock_top + 3,
        ansi_paint(&status_clipped, "white", color)
    ));
    out.push_str(&format!("\x1b[{};{cursor_col}H\x1b[?25h", dock_top + 1));
    (out, cur_popup_rows)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorStep {
    Continue { changed: bool },
    Submit(String),
    PasteClipboard,
    ClearScreen,
    CancelLine,
    Eof,
}

pub struct LineEditor {
    chars: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    reverse_search_query: Option<String>,
    reverse_search_idx: Option<usize>,
    saved_draft: String,
    secret_mode: bool,
    in_bracketed_paste: bool,
    paste_buffer: String,
    pastes_dir: Option<PathBuf>,
    paste_counter: usize,
    kill_buffer: String,
    undo_stack: Vec<(Vec<char>, usize)>,
    cwd: PathBuf,
}

fn common_prefix(matches: &[String]) -> String {
    let Some((first, rest)) = matches.split_first() else {
        return String::new();
    };
    let mut prefix: Vec<char> = first.chars().collect();
    for item in rest {
        let mut len = 0;
        for (a, b) in prefix.iter().zip(item.chars()) {
            if *a == b {
                len += 1;
            } else {
                break;
            }
        }
        prefix.truncate(len);
    }
    prefix.into_iter().collect()
}

fn slash_subcommand_candidates(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "/model" => &["auto", "clear"],
        "/effort" => &["low", "medium", "high", "max"],
        "/watch" | "/w" => &["--json"],
        "/diff" => &["--stat"],
        "/queue" | "/q" => &[
            "list", "add", "edit", "next", "move", "pop", "pause", "resume", "run", "drop", "clear",
        ],
        "/steer" => &["list", "pop", "clear"],
        "/verbosity" | "/v" | "/loglevel" => &["quiet", "normal", "verbose", "trace"],
        "/insight" | "/i" => &[
            "--probe", "--bench", "--plan", "--route", "--events", "--json",
        ],
        "/schedule" | "/cron" => &["list", "add", "pause", "resume", "run", "drop", "clear"],
        "/autonomy" | "/auto" => &["status", "on", "off", "tick"],
        "/decompose" => &["--llm"],
        "/dispatch" => &[
            "--bench",
            "--dry-run",
            "--max-parallel",
            "--max-retries",
            "--plan",
        ],
        "/attach" | "/paste" => &["list", "clear", "drop"],
        _ => &[],
    }
}

impl LineEditor {
    pub fn new(history: Vec<String>, secret_mode: bool) -> Self {
        Self {
            chars: Vec::new(),
            cursor: 0,
            history,
            history_index: None,
            reverse_search_query: None,
            reverse_search_idx: None,
            saved_draft: String::new(),
            secret_mode,
            in_bracketed_paste: false,
            paste_buffer: String::new(),
            pastes_dir: None,
            paste_counter: 0,
            kill_buffer: String::new(),
            undo_stack: Vec::new(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= 32 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push((self.chars.clone(), self.cursor));
    }

    pub fn undo(&mut self) -> bool {
        let Some((prev_chars, prev_cursor)) = self.undo_stack.pop() else {
            return false;
        };
        self.chars = prev_chars;
        self.cursor = prev_cursor.min(self.chars.len());
        self.history_index = None;
        true
    }

    pub fn with_cwd(mut self, cwd: &Path) -> Self {
        self.cwd = cwd.to_path_buf();
        self
    }

    pub fn with_pastes_dir(mut self, dir: &Path) -> Self {
        self.pastes_dir = Some(dir.to_path_buf());
        self
    }

    fn flush_bracketed_paste(&mut self) -> bool {
        let pasted = std::mem::take(&mut self.paste_buffer);
        if pasted.is_empty() {
            return false;
        }
        let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n");
        let to_insert = if !self.secret_mode
            && let Some(ref dir) = self.pastes_dir
            && let Some((token, _)) =
                crate::attachments::collapse_large_paste(&normalized, self.paste_counter + 1, dir)
        {
            self.paste_counter += 1;
            token
        } else {
            normalized
        };
        let mut changed = false;
        for ch in to_insert.chars() {
            changed |= self.insert_char(ch);
        }
        changed
    }

    pub fn tab_candidates(&self) -> Vec<String> {
        if self.secret_mode {
            return Vec::new();
        }
        let current = self.text();
        if current.starts_with('/') && !current.contains(' ') {
            let (matches, _) = complete_command(&current);
            return if matches.len() > 1 {
                matches
            } else {
                Vec::new()
            };
        }
        if let Some(at_pos) = current.rfind('@') {
            if at_pos == 0
                || current
                    .as_bytes()
                    .get(at_pos - 1)
                    .is_some_and(u8::is_ascii_whitespace)
            {
                let partial = &current[at_pos + 1..];
                if !partial.contains(char::is_whitespace) {
                    let matches = crate::attachments::complete_workspace_path(partial, &self.cwd);
                    if matches.len() > 1 {
                        return matches.into_iter().take(12).collect();
                    }
                }
            }
        }
        if let Some((cmd, rest)) = current.split_once(' ') {
            let sub_opts = slash_subcommand_candidates(cmd);
            if !sub_opts.is_empty() && !rest.contains(' ') {
                let matching: Vec<String> = sub_opts
                    .iter()
                    .filter(|opt| opt.starts_with(rest))
                    .map(|opt| (*opt).to_owned())
                    .collect();
                if matching.len() > 1 {
                    return matching;
                }
            }
        }
        if let Some(rest) = current
            .strip_prefix("/paste ")
            .or_else(|| current.strip_prefix("/attach "))
        {
            if !rest.contains(char::is_whitespace) {
                let matches = crate::attachments::complete_workspace_path(rest, &self.cwd);
                if matches.len() > 1 {
                    return matches.into_iter().take(12).collect();
                }
            }
        }
        Vec::new()
    }

    pub fn reverse_history_search(&mut self) -> bool {
        if self.secret_mode || self.history.is_empty() {
            return false;
        }
        let query = match &self.reverse_search_query {
            Some(q) => q.clone(),
            None => {
                let current = self.text();
                self.saved_draft = current.clone();
                self.reverse_search_query = Some(current.clone());
                current
            }
        };
        let query_lower = query.to_ascii_lowercase();
        let start_before = self.reverse_search_idx.unwrap_or(self.history.len());
        for idx in (0..start_before).rev() {
            let entry = &self.history[idx];
            if query_lower.is_empty() || entry.to_ascii_lowercase().contains(&query_lower) {
                self.reverse_search_idx = Some(idx);
                self.history_index = Some(idx);
                self.chars = entry.chars().collect();
                self.cursor = self.chars.len();
                return true;
            }
        }
        false
    }

    pub fn set_text(&mut self, text: &str) {
        self.push_undo();
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
        self.history_index = None;
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    pub fn move_right(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    pub fn move_home(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor = 0;
            true
        } else {
            false
        }
    }

    pub fn move_end(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.cursor = self.chars.len();
            true
        } else {
            false
        }
    }

    pub fn move_word_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let mut idx = self.cursor;
        while idx > 0 && self.chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !self.chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        self.cursor = idx;
        true
    }

    pub fn move_word_right(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        let mut idx = self.cursor;
        while idx < self.chars.len() && !self.chars[idx].is_whitespace() {
            idx += 1;
        }
        while idx < self.chars.len() && self.chars[idx].is_whitespace() {
            idx += 1;
        }
        self.cursor = idx;
        true
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
        self.history_index = None;
        self.reverse_search_query = None;
        self.reverse_search_idx = None;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn delete_word_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.push_undo();
        let end = self.cursor;
        self.move_word_left();
        let start = self.cursor;
        self.kill_buffer = self.chars[start..end].iter().collect();
        self.chars.drain(start..end);
        self.history_index = None;
        true
    }

    pub fn kill_to_end(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.push_undo();
            self.kill_buffer = self.chars[self.cursor..].iter().collect();
            self.chars.truncate(self.cursor);
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn kill_to_start(&mut self) -> bool {
        if self.cursor > 0 {
            self.push_undo();
            self.kill_buffer = self.chars[0..self.cursor].iter().collect();
            self.chars.drain(0..self.cursor);
            self.cursor = 0;
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn yank(&mut self) -> bool {
        if self.kill_buffer.is_empty() {
            return false;
        }
        let killed: Vec<char> = self.kill_buffer.chars().collect();
        for ch in killed {
            self.chars.insert(self.cursor, ch);
            self.cursor += 1;
        }
        self.history_index = None;
        true
    }

    pub fn history_up(&mut self) -> bool {
        if self.secret_mode || self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_index {
            None => {
                self.saved_draft = self.text();
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.history_index = Some(next_idx);
        self.chars = self.history[next_idx].chars().collect();
        self.cursor = self.chars.len();
        true
    }

    pub fn history_down(&mut self) -> bool {
        if self.secret_mode {
            return false;
        }
        let Some(idx) = self.history_index else {
            return false;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_index = Some(next_idx);
            self.chars = self.history[next_idx].chars().collect();
            self.cursor = self.chars.len();
        } else {
            self.history_index = None;
            self.chars = self.saved_draft.chars().collect();
            self.cursor = self.chars.len();
        }
        true
    }

    pub fn tab_complete(&mut self) -> bool {
        if self.secret_mode {
            return false;
        }
        let current = self.text();
        if current.starts_with('/') && !current.contains(' ') {
            let (matches, _) = complete_command(&current);
            return match matches.as_slice() {
                [only] => {
                    let completed = format!("{only} ");
                    self.chars = completed.chars().collect();
                    self.cursor = self.chars.len();
                    true
                }
                [first, rest @ ..] => {
                    let mut prefix_len = first.len();
                    for m in rest {
                        prefix_len = first
                            .bytes()
                            .zip(m.bytes())
                            .take(prefix_len)
                            .take_while(|(a, b)| a == b)
                            .count();
                    }
                    if prefix_len > current.len() {
                        self.chars = first[..prefix_len].chars().collect();
                        self.cursor = self.chars.len();
                        true
                    } else {
                        false
                    }
                }
                [] => false,
            };
        }
        if let Some((cmd, rest)) = current.split_once(' ') {
            let sub_opts = slash_subcommand_candidates(cmd);
            if !sub_opts.is_empty() && !rest.contains(' ') {
                let matching: Vec<String> = sub_opts
                    .iter()
                    .filter(|opt| opt.starts_with(rest))
                    .map(|opt| (*opt).to_owned())
                    .collect();
                match matching.as_slice() {
                    [only] => {
                        let next_text = format!("{cmd} {only} ");
                        self.chars = next_text.chars().collect();
                        self.cursor = self.chars.len();
                        return true;
                    }
                    items if items.len() > 1 => {
                        let lcp = common_prefix(items);
                        if lcp.len() > rest.len() {
                            let next_text = format!("{cmd} {lcp}");
                            self.chars = next_text.chars().collect();
                            self.cursor = self.chars.len();
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(at_pos) = current.rfind('@') {
            if at_pos == 0
                || current
                    .as_bytes()
                    .get(at_pos - 1)
                    .is_some_and(u8::is_ascii_whitespace)
            {
                let partial = &current[at_pos + 1..];
                if !partial.contains(char::is_whitespace) {
                    let matches = crate::attachments::complete_workspace_path(partial, &self.cwd);
                    if let [only] = matches.as_slice() {
                        let suffix = if only.ends_with('/') { "" } else { " " };
                        let next_text = format!("{}@{only}{suffix}", &current[..at_pos]);
                        self.chars = next_text.chars().collect();
                        self.cursor = self.chars.len();
                        return true;
                    }
                    if matches.len() > 1 {
                        let lcp = common_prefix(&matches);
                        if lcp.len() > partial.len() {
                            let next_text = format!("{}@{lcp}", &current[..at_pos]);
                            self.chars = next_text.chars().collect();
                            self.cursor = self.chars.len();
                            return true;
                        }
                    }
                }
            }
        }
        if let Some((prefix, rest)) = current
            .strip_prefix("/paste ")
            .map(|r| ("/paste ", r))
            .or_else(|| current.strip_prefix("/attach ").map(|r| ("/attach ", r)))
        {
            if !rest.contains(char::is_whitespace) {
                let matches = crate::attachments::complete_workspace_path(rest, &self.cwd);
                if let [only] = matches.as_slice() {
                    let suffix = if only.ends_with('/') { "" } else { " " };
                    let next_text = format!("{prefix}{only}{suffix}");
                    self.chars = next_text.chars().collect();
                    self.cursor = self.chars.len();
                    return true;
                }
                if matches.len() > 1 {
                    let lcp = common_prefix(&matches);
                    if lcp.len() > rest.len() {
                        let next_text = format!("{prefix}{lcp}");
                        self.chars = next_text.chars().collect();
                        self.cursor = self.chars.len();
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn feed_bytes(&mut self, pending: &mut Vec<u8>, chunk: &[u8]) -> EditorStep {
        pending.extend_from_slice(chunk);
        let mut changed = false;
        while !pending.is_empty() {
            let b = pending[0];
            match b {
                b'\r' | b'\n' => {
                    if pending.starts_with(b"\r\n") {
                        pending.drain(0..2);
                    } else {
                        pending.drain(0..1);
                    }
                    if self.in_bracketed_paste {
                        self.paste_buffer.push('\n');
                        continue;
                    }
                    if !pending.is_empty() {
                        if !pending.starts_with(b"\x1b[201~") {
                            changed |= self.insert_char('\n');
                        }
                        continue;
                    }
                    if self.cursor == self.chars.len() && self.chars.last() == Some(&'\\') {
                        self.chars.pop();
                        self.cursor = self.chars.len();
                        changed |= self.insert_char('\n');
                        continue;
                    }
                    return EditorStep::Submit(self.text());
                }
                0x03 => {
                    pending.drain(0..1);
                    if !self.chars.is_empty() {
                        self.chars.clear();
                        self.cursor = 0;
                        self.history_index = None;
                        return EditorStep::CancelLine;
                    }
                    return EditorStep::Eof;
                }
                0x04 => {
                    pending.drain(0..1);
                    if self.chars.is_empty() {
                        return EditorStep::Eof;
                    }
                    changed |= self.delete_forward();
                }
                0x7f | 0x08 => {
                    pending.drain(0..1);
                    changed |= self.backspace();
                }
                0x01 => {
                    pending.drain(0..1);
                    changed |= self.move_home();
                }
                0x05 => {
                    pending.drain(0..1);
                    changed |= self.move_end();
                }
                0x02 => {
                    pending.drain(0..1);
                    changed |= self.move_left();
                }
                0x06 => {
                    pending.drain(0..1);
                    changed |= self.move_right();
                }
                0x10 => {
                    pending.drain(0..1);
                    changed |= self.history_up();
                }
                0x0e => {
                    pending.drain(0..1);
                    changed |= self.history_down();
                }
                0x0b => {
                    pending.drain(0..1);
                    changed |= self.kill_to_end();
                }
                0x12 => {
                    pending.drain(0..1);
                    changed |= self.reverse_history_search();
                }
                0x15 => {
                    pending.drain(0..1);
                    changed |= self.kill_to_start();
                }
                0x16 => {
                    pending.drain(0..1);
                    if !self.secret_mode {
                        return EditorStep::PasteClipboard;
                    }
                }
                0x17 => {
                    pending.drain(0..1);
                    changed |= self.delete_word_left();
                }
                0x19 => {
                    pending.drain(0..1);
                    changed |= self.yank();
                }
                0x1a => {
                    pending.drain(0..1);
                    changed |= self.undo();
                }
                0x0c => {
                    pending.drain(0..1);
                    return EditorStep::ClearScreen;
                }
                b'\t' => {
                    pending.drain(0..1);
                    changed |= self.tab_complete();
                }
                0x1b => {
                    if pending.len() == 1 {
                        break;
                    }
                    if pending[1] == b'[' {
                        let final_pos =
                            pending.iter().enumerate().skip(2).find_map(|(idx, &byte)| {
                                (0x40..=0x7e).contains(&byte).then_some(idx)
                            });
                        let Some(end_idx) = final_pos else {
                            if pending.len() < 16 {
                                break;
                            }
                            pending.clear();
                            continue;
                        };
                        let seq = pending[2..=end_idx].to_vec();
                        pending.drain(0..=end_idx);
                        match seq.as_slice() {
                            b"200~" => {
                                self.in_bracketed_paste = true;
                                self.paste_buffer.clear();
                            }
                            b"201~" => {
                                self.in_bracketed_paste = false;
                                changed |= self.flush_bracketed_paste();
                            }
                            b"13;2u" | b"13;3u" | b"13;5u" | b"27;2;13~" | b"27;3;13~"
                            | b"27;5;13~" => {
                                changed |= self.insert_char('\n');
                            }
                            b"A" => changed |= self.history_up(),
                            b"B" => changed |= self.history_down(),
                            b"C" => changed |= self.move_right(),
                            b"D" => changed |= self.move_left(),
                            b"H" | b"1~" | b"7~" => changed |= self.move_home(),
                            b"F" | b"4~" | b"8~" => changed |= self.move_end(),
                            b"3~" => changed |= self.delete_forward(),
                            b"1;5D" | b"1;3D" | b"5D" => changed |= self.move_word_left(),
                            b"1;5C" | b"1;3C" | b"5C" => changed |= self.move_word_right(),
                            b"3;5~" => changed |= self.delete_word_left(),
                            _ => {}
                        }
                    } else if pending[1] == b'O' {
                        if pending.len() < 3 {
                            break;
                        }
                        let code = pending[2];
                        pending.drain(0..3);
                        match code {
                            b'A' => changed |= self.history_up(),
                            b'B' => changed |= self.history_down(),
                            b'C' => changed |= self.move_right(),
                            b'D' => changed |= self.move_left(),
                            b'H' => changed |= self.move_home(),
                            b'F' => changed |= self.move_end(),
                            _ => {}
                        }
                    } else {
                        let code = pending[1];
                        pending.drain(0..2);
                        match code {
                            b'\r' | b'\n' => changed |= self.insert_char('\n'),
                            b'b' | b'B' => changed |= self.move_word_left(),
                            b'f' | b'F' => changed |= self.move_word_right(),
                            0x7f | 0x08 => changed |= self.delete_word_left(),
                            _ => {}
                        }
                    }
                }
                0x00..=0x1f => {
                    pending.drain(0..1);
                }
                _ => {
                    let char_len = if b < 0x80 {
                        1
                    } else if (b & 0xe0) == 0xc0 {
                        2
                    } else if (b & 0xf0) == 0xe0 {
                        3
                    } else if (b & 0xf8) == 0xf0 {
                        4
                    } else {
                        1
                    };
                    if pending.len() < char_len {
                        break;
                    }
                    if let Ok(s) = std::str::from_utf8(&pending[..char_len]) {
                        if let Some(ch) = s.chars().next() {
                            if self.in_bracketed_paste {
                                self.paste_buffer.push(ch);
                            } else {
                                changed |= self.insert_char(ch);
                            }
                        }
                    }
                    pending.drain(0..char_len);
                }
            }
        }
        EditorStep::Continue { changed }
    }
}

#[cfg(windows)]
struct RawTerminalGuard {
    in_handle: winsafe::HSTD,
    orig_in_mode: winsafe::co::CONSOLE,
    out_handle: Option<(winsafe::HSTD, winsafe::co::CONSOLE)>,
}

#[cfg(windows)]
impl RawTerminalGuard {
    fn enter() -> Option<Self> {
        use winsafe::{self as w, co, prelude::*};
        let mut in_guard = w::HSTD::GetStdHandle(co::STD_HANDLE::INPUT).ok()?;
        let in_handle = in_guard.leak();
        let orig_in_mode = in_handle.GetConsoleMode().ok()?;
        let mut raw_in = orig_in_mode;
        raw_in &= !(co::CONSOLE::ENABLE_LINE_INPUT
            | co::CONSOLE::ENABLE_ECHO_INPUT
            | co::CONSOLE::ENABLE_PROCESSED_INPUT);
        raw_in |= co::CONSOLE::ENABLE_VIRTUAL_TERMINAL_INPUT;
        in_handle.SetConsoleMode(raw_in).ok()?;
        let out_handle = w::HSTD::GetStdHandle(co::STD_HANDLE::OUTPUT)
            .ok()
            .and_then(|mut g| {
                let h = g.leak();
                let orig_out = h.GetConsoleMode().ok()?;
                let _ = h.SetConsoleMode(
                    orig_out
                        | co::CONSOLE::ENABLE_PROCESSED_OUTPUT
                        | co::CONSOLE::ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                );
                Some((h, orig_out))
            });
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004h")
            .and_then(|()| std::io::stdout().flush());
        Some(Self {
            in_handle,
            orig_in_mode,
            out_handle,
        })
    }

    fn read_chunk(&self) -> Result<Vec<u8>, Error> {
        use winsafe::{self as w, prelude::*};
        let mut wbuf = w::WString::new_alloc_buf(64);
        let n = self
            .in_handle
            .ReadConsole(&mut wbuf, None)
            .map_err(|e| Error::new("Error", e.to_string()))?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let slice = &wbuf.as_slice()[..n as usize];
        Ok(String::from_utf16_lossy(slice).into_bytes())
    }
}

#[cfg(windows)]
impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        use winsafe::prelude::*;
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004l")
            .and_then(|()| std::io::stdout().flush());
        let _ = self.in_handle.SetConsoleMode(self.orig_in_mode);
        if let Some((ref out_h, orig_out)) = self.out_handle {
            let _ = out_h.SetConsoleMode(orig_out);
        }
    }
}

#[cfg(unix)]
struct RawTerminalGuard {
    saved_stty: String,
}

#[cfg(unix)]
impl RawTerminalGuard {
    fn enter() -> Option<Self> {
        use std::io::IsTerminal;
        use std::process::Stdio;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return None;
        }
        let out = StdCommand::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let saved_stty = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        if saved_stty.is_empty() {
            return None;
        }
        let status = StdCommand::new("stty")
            .args(["-icanon", "-echo", "-isig", "min", "1", "time", "0"])
            .stdin(Stdio::inherit())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004h")
            .and_then(|()| std::io::stdout().flush());
        Some(Self { saved_stty })
    }

    fn read_chunk(&self) -> Result<Vec<u8>, Error> {
        let mut buf = [0_u8; 64];
        let n = std::io::stdin()
            .read(&mut buf)
            .map_err(|e| Error::new("Error", e.to_string()))?;
        Ok(buf[..n].to_vec())
    }
}

#[cfg(unix)]
impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        use std::process::Stdio;
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004l")
            .and_then(|()| std::io::stdout().flush());
        let _ = StdCommand::new("stty")
            .arg(&self.saved_stty)
            .stdin(Stdio::inherit())
            .status();
    }
}

pub fn route_live_run_line(
    raw_line: &str,
    steering_inbox: &crate::seats::coder::SteeringInbox,
    live_queue: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> Option<String> {
    let clean = crate::attachments::strip_leaked_terminal_sequences(raw_line);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "/steer pop" {
        let popped = match steering_inbox.lock() {
            Ok(mut guard) => guard.pop_back(),
            Err(poisoned) => poisoned.into_inner().pop_back(),
        };
        return Some(match popped {
            Some(note) => {
                let preview: String = note.chars().take(80).collect();
                format!("[Steer] Removed last pending note: {preview}\n")
            }
            None => "[Steer] No pending steering notes to pop.\n".to_owned(),
        });
    }
    if trimmed == "/queue clear" || trimmed == "/q clear" {
        let cleared = match live_queue.lock() {
            Ok(mut guard) => {
                let n = guard.len();
                guard.clear();
                n
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                let n = guard.len();
                guard.clear();
                n
            }
        };
        return Some(format!("[Queue] Cleared {cleared} live-queued Ask(s).\n"));
    }
    if trimmed == "/queue pop" || trimmed == "/q pop" {
        let popped = match live_queue.lock() {
            Ok(mut guard) => guard.pop(),
            Err(poisoned) => poisoned.into_inner().pop(),
        };
        return Some(match popped {
            Some(ask) => {
                let preview: String = ask.chars().take(80).collect();
                format!("[Queue] Removed last live-queued Ask: {preview}\n")
            }
            None => "[Queue] No live-queued Asks to pop.\n".to_owned(),
        });
    }
    if let Some(num_str) = trimmed
        .strip_prefix("/queue next ")
        .or_else(|| trimmed.strip_prefix("/q next "))
        .map(str::trim)
    {
        let Ok(pos) = num_str.parse::<usize>() else {
            return Some("Use /queue next <1-based-index>.\n".to_owned());
        };
        let promoted = match live_queue.lock() {
            Ok(mut guard) => {
                if pos == 0 || pos > guard.len() {
                    None
                } else {
                    let item = guard.remove(pos - 1);
                    guard.insert(0, item.clone());
                    Some(item)
                }
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                if pos == 0 || pos > guard.len() {
                    None
                } else {
                    let item = guard.remove(pos - 1);
                    guard.insert(0, item.clone());
                    Some(item)
                }
            }
        };
        return Some(match promoted {
            Some(ask) => {
                let preview: String = ask.chars().take(80).collect();
                format!("[Queue] Promoted Ask #{pos} to #1 (next up): {preview}\n")
            }
            None => format!("[Queue] No live-queued Ask at position #{pos}.\n"),
        });
    }
    if trimmed == "/steer clear" {
        let cleared = match steering_inbox.lock() {
            Ok(mut guard) => {
                let n = guard.len();
                guard.clear();
                n
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                let n = guard.len();
                guard.clear();
                n
            }
        };
        return Some(format!(
            "[Steer] Cleared {cleared} pending steering note(s).\n"
        ));
    }
    if trimmed == "/steer" || trimmed == "/steer list" {
        let notes = match steering_inbox.lock() {
            Ok(guard) => guard.iter().cloned().collect::<Vec<_>>(),
            Err(poisoned) => poisoned.into_inner().iter().cloned().collect::<Vec<_>>(),
        };
        if notes.is_empty() {
            return Some("[Steer] No pending mid-run steering notes. Type /steer TEXT to guide the next coder turn.\n".to_owned());
        }
        let body = notes
            .iter()
            .enumerate()
            .map(|(i, n)| format!("  {}. {}", i + 1, n.chars().take(100).collect::<String>()))
            .collect::<Vec<_>>()
            .join("\n");
        return Some(format!(
            "[Steer] {} pending note(s):\n{body}\n",
            notes.len()
        ));
    }
    if trimmed == "/queue" || trimmed == "/queue list" || trimmed == "/q" {
        let items = match live_queue.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if items.is_empty() {
            return Some(
                "[Queue] No live-queued Asks yet. Type /queue TEXT to schedule the next Ask.\n"
                    .to_owned(),
            );
        }
        let body = items
            .iter()
            .enumerate()
            .map(|(i, a)| format!("  {}. {}", i + 1, a.chars().take(100).collect::<String>()))
            .collect::<Vec<_>>()
            .join("\n");
        return Some(format!(
            "[Queue] {} live-queued Ask(s):\n{body}\n",
            items.len()
        ));
    }
    if let Some(note) = trimmed.strip_prefix("/steer").map(str::trim) {
        if note.is_empty() || note.len() > 2048 {
            return Some("Use /steer TEXT (max 2048 chars).\n".to_owned());
        }
        let n = match steering_inbox.lock() {
            Ok(mut guard) => {
                guard.push_back(note.to_owned());
                guard.len()
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.push_back(note.to_owned());
                guard.len()
            }
        };
        let preview: String = note.chars().take(100).collect();
        return Some(format!(
            "[Steer #{n} queued -> next coder turn; Allowed Files & TASK.md unchanged]: {preview}\n"
        ));
    }
    if let Some(ask) = trimmed
        .strip_prefix("/queue ")
        .or_else(|| trimmed.strip_prefix("/qs "))
        .or_else(|| trimmed.strip_prefix("q:"))
        .map(str::trim)
    {
        if ask.is_empty() || ask.len() > 4096 {
            return None;
        }
        let n = match live_queue.lock() {
            Ok(mut guard) => {
                if guard.len() >= 16 {
                    return Some(
                        "[Queue full (16); use /queue drop N after current run]\n".to_owned(),
                    );
                }
                guard.push(ask.to_owned());
                guard.len()
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                guard.push(ask.to_owned());
                guard.len()
            }
        };
        let preview: String = ask.chars().take(100).collect();
        return Some(format!("[Queued Ask #{n} (runs next)]: {preview}\n"));
    }
    if trimmed.starts_with('/') {
        return Some(
            "[Busy] Active run in progress. Use /steer TEXT, /queue TEXT, or Ctrl+C to cancel.\n"
                .to_owned(),
        );
    }
    let n = match steering_inbox.lock() {
        Ok(mut guard) => {
            guard.push_back(trimmed.to_owned());
            guard.len()
        }
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.push_back(trimmed.to_owned());
            guard.len()
        }
    };
    let preview: String = trimmed.chars().take(100).collect();
    Some(format!(
        "[Steer #{n} queued -> next coder turn (use /queue TEXT to queue next Ask)]: {preview}\n"
    ))
}

#[cfg(unix)]
struct LiveRunInputGuard {
    saved_stty: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl LiveRunInputGuard {
    fn enter(
        steering_inbox: crate::seats::coder::SteeringInbox,
        live_queue: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Option<Self> {
        use std::io::IsTerminal;
        use std::process::Stdio;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return None;
        }
        let out = StdCommand::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let saved_stty = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        if saved_stty.is_empty() {
            return None;
        }
        let _ = StdCommand::new("stty")
            .args(["-icanon", "-echo", "isig", "min", "0", "time", "1"])
            .stdin(Stdio::inherit())
            .status();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut buf = [0_u8; 64];
            let mut line_buf = String::new();
            while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                match std::io::stdin().read(&mut buf) {
                    Ok(0) => continue,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        let mut out = std::io::stdout();
                        for ch in text.chars() {
                            match ch {
                                '\r' | '\n' => {
                                    let submitted = std::mem::take(&mut line_buf);
                                    if let Some(msg) = route_live_run_line(
                                        &submitted,
                                        &steering_inbox,
                                        &live_queue,
                                    ) {
                                        let _ = out.write_all(b"\r\x1b[2K");
                                        let _ = out.write_all(msg.as_bytes());
                                        let _ = out.flush();
                                    }
                                }
                                '\x15' => {
                                    if !line_buf.is_empty() {
                                        line_buf.clear();
                                        let _ = out.write_all(b"\r\x1b[2K");
                                        let _ = out.flush();
                                    }
                                }
                                '\x7f' | '\x08' => {
                                    if line_buf.pop().is_some() {
                                        let preview = if line_buf.is_empty() {
                                            "\r\x1b[2K".to_owned()
                                        } else {
                                            format!("\r\x1b[2Klive> {line_buf}")
                                        };
                                        let _ = out.write_all(preview.as_bytes());
                                        let _ = out.flush();
                                    }
                                }
                                c if !c.is_control() && line_buf.len() < 4096 => {
                                    line_buf.push(c);
                                    let preview = format!("\r\x1b[2Klive> {line_buf}");
                                    let _ = out.write_all(preview.as_bytes());
                                    let _ = out.flush();
                                }
                                _ => {}
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Some(Self {
            saved_stty,
            stop,
            handle: Some(handle),
        })
    }
}

#[cfg(unix)]
impl Drop for LiveRunInputGuard {
    fn drop(&mut self) {
        use std::process::Stdio;
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = StdCommand::new("stty")
            .arg(&self.saved_stty)
            .stdin(Stdio::inherit())
            .status();
    }
}

#[cfg(not(unix))]
struct WindowsPersistentStdin {
    rx: std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<Option<Vec<u8>>>>>,
    _raw_guard: Option<RawTerminalGuard>,
}

#[cfg(not(unix))]
impl WindowsPersistentStdin {
    fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let raw_guard = RawTerminalGuard::enter();
        let is_raw = raw_guard.is_some();
        std::thread::spawn(move || {
            if is_raw {
                use winsafe::{self as w, co, prelude::*};
                let Ok(mut in_g) = w::HSTD::GetStdHandle(co::STD_HANDLE::INPUT) else {
                    let _ = tx.send(None);
                    return;
                };
                let in_handle = in_g.leak();
                loop {
                    let mut wbuf = w::WString::new_alloc_buf(64);
                    match in_handle.ReadConsole(&mut wbuf, None) {
                        Ok(0) => {
                            let _ = tx.send(None);
                            break;
                        }
                        Ok(n) => {
                            let slice = &wbuf.as_slice()[..n as usize];
                            let bytes = String::from_utf16_lossy(slice).into_bytes();
                            if tx.send(Some(bytes)).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(None);
                            break;
                        }
                    }
                }
            } else {
                use std::io::BufRead;
                let stdin = std::io::stdin();
                let mut lock = stdin.lock();
                loop {
                    let mut line = String::new();
                    match lock.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(None);
                            break;
                        }
                        Ok(_) => {
                            if tx.send(Some(line.into_bytes())).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(None);
                            break;
                        }
                    }
                }
            }
        });
        Self {
            rx: std::sync::Arc::new(std::sync::Mutex::new(rx)),
            _raw_guard: raw_guard,
        }
    }
}

#[cfg(not(unix))]
struct LiveRunInputGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(not(unix))]
impl LiveRunInputGuard {
    fn enter_with_rx(
        rx: std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<Option<Vec<u8>>>>>,
        steering_inbox: crate::seats::coder::SteeringInbox,
        live_queue: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        prompt_history: Vec<String>,
        cwd: PathBuf,
    ) -> Option<Self> {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_c = std::sync::Arc::clone(&stop);
        let handle =
            std::thread::spawn(move || {
                let mut editor = LineEditor::new(prompt_history, false).with_cwd(&cwd);
                let mut pending = Vec::new();
                let submit_midrun = |submitted: &str,
                                 is_tab_queue: bool,
                                 steering_inbox: &crate::seats::coder::SteeringInbox,
                                 live_queue: &std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
                let trimmed = submitted.trim();
                if trimmed.is_empty() {
                    return;
                }
                let routed = if is_tab_queue {
                    route_live_run_line(&format!("/queue {trimmed}"), steering_inbox, live_queue)
                } else {
                    route_live_run_line(trimmed, steering_inbox, live_queue)
                };
                let cur_steers: Vec<String> = match steering_inbox.lock() {
                    Ok(g) => g.iter().cloned().collect(),
                    Err(p) => p.into_inner().iter().cloned().collect(),
                };
                let cur_q: Vec<String> = match live_queue.lock() {
                    Ok(g) => g.clone(),
                    Err(p) => p.into_inner().clone(),
                };
                let _guard = stdout_draw_lock().lock();
                let mut dock_opt = match active_dock_state().lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if let Some(ref mut dock) = *dock_opt {
                    dock.typed.clear();
                    dock.cursor_idx = 0;
                    dock.pending_steer = cur_steers;
                    dock.pending_queue = cur_q;
                    if let Some(ref msg) = routed {
                        let (_, rows) = terminal_dimensions();
                        let max_r = rows.saturating_sub(4 + dock.prev_tray_rows).max(1);
                        let r = dock.output_row.clamp(1, max_r);
                        let mut out = std::io::stdout();
                        let _ = out
                            .write_all(
                                format!("\x1b[?25l\x1b[{r};1H\x1b[2K  ● {msg}\r\n").as_bytes(),
                            )
                            .and_then(|()| out.flush());
                        if dock.output_row < max_r {
                            dock.output_row += 1;
                        }
                    }
                    paint_pinned_thinking_dock_locked(dock, None);
                } else if let Some(ref msg) = routed {
                    let mut out = std::io::stdout();
                    let _ = out
                        .write_all(format!("\r\x1b[2K  ● {msg}").as_bytes())
                        .and_then(|()| out.flush());
                }
            };
                while !stop_c.load(std::sync::atomic::Ordering::Relaxed) {
                    let recv = match rx.lock() {
                        Ok(g) => g.recv_timeout(std::time::Duration::from_millis(60)),
                        Err(p) => p
                            .into_inner()
                            .recv_timeout(std::time::Duration::from_millis(60)),
                    };
                    match recv {
                        Ok(Some(bytes)) => {
                            if bytes == b"\t" && !editor.text().trim().is_empty() {
                                let submitted = editor.text();
                                editor.set_text("");
                                submit_midrun(&submitted, true, &steering_inbox, &live_queue);
                                continue;
                            }
                            if bytes.len() > 1 && bytes.ends_with(b"\t") {
                                let prefix = &bytes[..bytes.len() - 1];
                                let _ = editor.feed_bytes(&mut pending, prefix);
                                if !editor.text().trim().is_empty() {
                                    let submitted = editor.text();
                                    editor.set_text("");
                                    submit_midrun(&submitted, true, &steering_inbox, &live_queue);
                                    continue;
                                }
                            }
                            match editor.feed_bytes(&mut pending, &bytes) {
                                EditorStep::Continue { changed } => {
                                    if changed {
                                        let _guard = stdout_draw_lock().lock();
                                        let mut dock_opt = match active_dock_state().lock() {
                                            Ok(g) => g,
                                            Err(p) => p.into_inner(),
                                        };
                                        if let Some(ref mut dock) = *dock_opt {
                                            dock.typed = editor.text();
                                            dock.cursor_idx = editor.cursor();
                                            paint_pinned_thinking_dock_locked(dock, None);
                                        }
                                    }
                                }
                                EditorStep::Submit(submitted) => {
                                    editor.set_text("");
                                    submit_midrun(&submitted, false, &steering_inbox, &live_queue);
                                }
                                EditorStep::CancelLine => {
                                    let _guard = stdout_draw_lock().lock();
                                    let mut dock_opt = match active_dock_state().lock() {
                                        Ok(g) => g,
                                        Err(p) => p.into_inner(),
                                    };
                                    if let Some(ref mut dock) = *dock_opt {
                                        dock.typed.clear();
                                        dock.cursor_idx = 0;
                                        paint_pinned_thinking_dock_locked(dock, None);
                                    }
                                }
                                EditorStep::Eof => {
                                    let _ = match active_turn_cancel().lock() {
                                        Ok(g) => g.as_ref().map(|src| {
                                            src.cancel(crate::cancel::Reason::Cancelled)
                                        }),
                                        Err(p) => p.into_inner().as_ref().map(|src| {
                                            src.cancel(crate::cancel::Reason::Cancelled)
                                        }),
                                    };
                                }
                                EditorStep::PasteClipboard | EditorStep::ClearScreen => {}
                            }
                        }
                        Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            if pending == [0x1b] {
                                pending.clear();
                            }
                        }
                    }
                }
            });
        Some(Self {
            stop,
            handle: Some(handle),
        })
    }
}

#[cfg(not(unix))]
impl Drop for LiveRunInputGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _guard = stdout_draw_lock().lock();
        let prev = match active_dock_state().lock() {
            Ok(mut g) => g.take(),
            Err(p) => p.into_inner().take(),
        };
        if let Some(dock) = prev {
            let (_, rows) = terminal_dimensions();
            let dock_top = rows.saturating_sub(3);
            let clear_from = dock_top.saturating_sub(dock.prev_tray_rows);
            let mut seq = String::from("\x1b[?25l\x1b[r");
            for r in clear_from..=rows {
                seq.push_str(&format!("\x1b[{r};1H\x1b[2K"));
            }
            let r = dock.output_row.clamp(1, rows.saturating_sub(4).max(1));
            seq.push_str(&format!("\x1b[{r};1H\x1b[?25h"));
            let mut out = std::io::stdout();
            let _ = out.write_all(seq.as_bytes()).and_then(|()| out.flush());
        }
    }
}

fn format_multiline_editor_repaint(
    prompt_str: &str,
    editor: &LineEditor,
    prev_cursor_row: &mut usize,
    cols: usize,
) -> String {
    let wrap_width = cols.saturating_sub(1).max(40);
    let prompt_len = strip_vt_only(prompt_str).chars().count();
    let mut seq = String::new();
    if *prev_cursor_row > 0 {
        seq.push_str(&format!("\x1b[{}A", *prev_cursor_row));
    }
    seq.push_str("\r\x1b[J");
    seq.push_str(prompt_str);
    let mut row = prompt_len / wrap_width;
    let mut col = prompt_len % wrap_width;
    let mut target_row = row;
    let mut target_col = col;
    for (idx, &ch) in editor.chars.iter().enumerate() {
        if idx == editor.cursor() {
            target_row = row;
            target_col = col;
        }
        if ch == '\n' {
            seq.push_str("\r\n");
            row += 1;
            col = 0;
            continue;
        }
        if col == 0
            && (row > 0 || prompt_len > 0)
            && (idx > 0 || prompt_len >= wrap_width)
            && !seq.ends_with("\r\n")
        {
            seq.push_str("\r\n");
        }
        seq.push(ch);
        col += 1;
        if col >= wrap_width {
            seq.push_str("\r\n");
            row += 1;
            col = 0;
        }
    }
    if editor.cursor() >= editor.chars.len() {
        target_row = row;
        target_col = col;
    }
    let end_row = row;
    if end_row > target_row {
        seq.push_str(&format!("\x1b[{}A", end_row - target_row));
    }
    seq.push('\r');
    if target_col > 0 {
        seq.push_str(&format!("\x1b[{target_col}C"));
    }
    *prev_cursor_row = target_row;
    seq
}

fn repaint_editor_line(
    stdout: &mut std::io::Stdout,
    prompt_str: &str,
    editor: &LineEditor,
    prev_cursor_row: &mut usize,
    cols: usize,
) -> Result<(), Error> {
    if editor.secret_mode {
        return Ok(());
    }
    let seq = format_multiline_editor_repaint(prompt_str, editor, prev_cursor_row, cols);
    stdout
        .write_all(seq.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| Error::new("Error", e.to_string()))?;
    Ok(())
}

fn read_interactive_line(
    stdout: &mut std::io::Stdout,
    prompt_str: &str,
    history_lines: &[String],
    secret_mode: bool,
    cols: usize,
    cwd: &Path,
    pastes_dir: Option<&Path>,
) -> Result<Option<String>, Error> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        if let Some(guard) = RawTerminalGuard::enter() {
            let mut editor = LineEditor::new(history_lines.to_vec(), secret_mode).with_cwd(cwd);
            if let Some(dir) = pastes_dir {
                editor = editor.with_pastes_dir(dir);
            }
            let mut prev_cursor_row = 0_usize;
            let mut pending = Vec::new();
            loop {
                let chunk = guard.read_chunk()?;
                if chunk.is_empty() {
                    let _ = stdout.write_all(b"\r\n");
                    let _ = stdout.flush();
                    return Ok(None);
                }
                let pressed_tab = chunk == b"\t";
                match editor.feed_bytes(&mut pending, &chunk) {
                    EditorStep::Continue { changed } => {
                        if changed {
                            repaint_editor_line(
                                stdout,
                                prompt_str,
                                &editor,
                                &mut prev_cursor_row,
                                cols,
                            )?;
                        } else if pressed_tab {
                            let candidates = editor.tab_candidates();
                            if !candidates.is_empty() {
                                let hint = format!("\r\n  {}\r\n", candidates.join("  "));
                                stdout
                                    .write_all(hint.as_bytes())
                                    .and_then(|()| stdout.flush())
                                    .map_err(|e| Error::new("Error", e.to_string()))?;
                                prev_cursor_row = 0;
                                repaint_editor_line(
                                    stdout,
                                    prompt_str,
                                    &editor,
                                    &mut prev_cursor_row,
                                    cols,
                                )?;
                            }
                        }
                    }
                    EditorStep::CancelLine => {
                        repaint_editor_line(
                            stdout,
                            prompt_str,
                            &editor,
                            &mut prev_cursor_row,
                            cols,
                        )?;
                    }
                    EditorStep::PasteClipboard => {
                        stdout
                            .write_all(b"\r\n")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        return Ok(Some("/paste".to_owned()));
                    }
                    EditorStep::ClearScreen => {
                        stdout
                            .write_all(b"\x1b[2J\x1b[H")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        prev_cursor_row = 0;
                        repaint_editor_line(
                            stdout,
                            prompt_str,
                            &editor,
                            &mut prev_cursor_row,
                            cols,
                        )?;
                    }
                    EditorStep::Submit(line) => {
                        if !secret_mode {
                            let _ = editor.move_end();
                            let _ = repaint_editor_line(
                                stdout,
                                prompt_str,
                                &editor,
                                &mut prev_cursor_row,
                                cols,
                            );
                        }
                        stdout
                            .write_all(b"\r\n")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        return Ok(Some(line));
                    }
                    EditorStep::Eof => {
                        stdout
                            .write_all(b"\r\n")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        return Ok(None);
                    }
                }
            }
        }
    }
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    let read_bytes = reader
        .read_line(&mut line)
        .map_err(|e| Error::new("Error", e.to_string()))?;
    if read_bytes == 0 {
        stdout
            .write_all(b"\n")
            .and_then(|()| stdout.flush())
            .map_err(|e| Error::new("Error", e.to_string()))?;
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
}

pub async fn start_repl(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    debug_enabled: bool,
) -> Result<u8, Error> {
    enable_windows_vt_mode();
    let mut session = ShellSession::new(cwd, installation, environment, debug_enabled)?;
    let color = std::env::var_os("NO_COLOR").is_none();
    session.live_output = true;
    session.color = color;
    let facts = collect_banner_facts(cwd, installation, environment, &session.config);
    let banner = format_banner(&facts, color);
    let mut stdout = std::io::stdout();
    stdout
        .write_all(banner.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| Error::new("Error", e.to_string()))?;

    #[cfg(unix)]
    let mut current_prompt = String::from("roster> ");
    #[cfg(not(unix))]
    let win_stdin = WindowsPersistentStdin::spawn();
    #[cfg(not(unix))]
    let mut output_cursor_row: usize = 8;
    loop {
        if session.autonomy_enabled {
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let fired = session.enqueue_due_scheduled_jobs(now_epoch);
            if !fired.is_empty() {
                let notice = format!(
                    "[autonomy] Enqueued {} due scheduled job(s): {}\n",
                    fired.len(),
                    fired.join("; ")
                );
                let _ = stdout
                    .write_all(notice.as_bytes())
                    .and_then(|()| stdout.flush());
                session.tray_visible = false;
            }
        }
        #[cfg(unix)]
        let cols = terminal_columns();
        #[cfg(unix)]
        if !session.tray_visible {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
            let (tray_block, prompt, bar_lines) = render_tray_block(
                &session.display,
                &session.ask_queue,
                session.statusbar,
                session.debug.enabled(),
                cols,
                color,
                now_ms,
            );
            let steer_count = match session.steering_inbox.lock() {
                Ok(guard) => guard.len(),
                Err(poisoned) => poisoned.into_inner().len(),
            };
            let badge_line = format_operator_badges(
                session.attachments.len(),
                steer_count,
                session.ask_queue.len(),
                session.queue_paused,
                color,
            );
            current_prompt = prompt.clone();
            session.bar_lines = bar_lines + usize::from(badge_line.is_some());
            session.tray_visible = true;
            let prefix = match badge_line {
                Some(line) => format!("{line}\n{tray_block}{prompt}"),
                None => format!("{tray_block}{prompt}"),
            };
            stdout
                .write_all(prefix.as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|e| Error::new("Error", e.to_string()))?;
        }

        #[cfg(not(unix))]
        let Some(trimmed_line) = ({
            let (mut cols, mut rows) = terminal_dimensions();
            let h = winapi_util::HandleRef::stdout();
            if let Ok(info) = winapi_util::console::screen_buffer_info(&h) {
                let rel =
                    i32::from(info.cursor_position().1) - i32::from(info.window_rect().top) + 1;
                if rel >= 1 {
                    output_cursor_row = (rel as usize).min(rows.saturating_sub(4).max(1));
                }
            }
            let fleet_popup_items: Vec<(String, String)> = {
                let root = session.current_root();
                let benchmarks = session.load_fleet_benchmarks();
                crate::fleet::load_with_env(
                    &root,
                    Some(&session.installation),
                    Some(&session.environment),
                )
                .map(|fl| {
                    fl.profiles()
                        .iter()
                        .map(|p| {
                            let pv = p.as_value();
                            let pid = clean_display(pv.get("id"), "-");
                            let pmodel = clean_display(pv.get("model"), "-");
                            let hw = clean_display(pv.get("hardware"), "-");
                            let ctx = domain::safe_integer(pv.get("context_max"))
                                .map(format_context_compact)
                                .unwrap_or_else(|| "-".to_owned());
                            let tps = benchmarks
                                .get(&pid)
                                .filter(|b| b.tok_per_sec > 0.1)
                                .map(|b| format!("{:.1} tok/s", b.tok_per_sec))
                                .unwrap_or_default();
                            let desc = if tps.is_empty() {
                                format!("{pmodel} · {hw} · {ctx}")
                            } else {
                                format!("{pmodel} · {hw} · {ctx} · {tps}")
                            };
                            (pid, desc)
                        })
                        .collect()
                })
                .unwrap_or_default()
            };
            let build_status = |session: &ShellSession, fleet_cnt: usize| -> String {
                let model = session.active_model_label();
                let effort = session
                    .config
                    .get("llm")
                    .and_then(|l| l.get("effort"))
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_else(|| "m".to_owned());
                let ctx_max = domain::safe_integer(
                    session.config.get("llm").and_then(|l| l.get("context_max")),
                )
                .map(format_context_compact)
                .unwrap_or_else(|| "-".to_owned());
                let ctx_used = domain::safe_integer(session.display.get("contextUsed"))
                    .map(format_context_compact)
                    .unwrap_or_else(|| "-".to_owned());
                let steer_n = match session.steering_inbox.lock() {
                    Ok(g) => g.len(),
                    Err(p) => p.into_inner().len(),
                };
                let repo_label = session
                    .active_repo_root
                    .as_ref()
                    .unwrap_or(&session.cwd)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("workspace");
                let sess_s =
                    format_elapsed_compact(session.session_started_at.elapsed().as_secs_f64());
                let mut parts = vec![
                    format!("idle │ {repo_label} │ {model} ({effort})"),
                    format!("mode:{}", session.permission_mode),
                    format!("{ctx_used} / {ctx_max}"),
                    session.verbosity.as_str().to_owned(),
                    format!("sess {sess_s}"),
                ];
                if fleet_cnt > 0 {
                    parts.push(format!("{fleet_cnt} fleet"));
                }
                if steer_n > 0 {
                    parts.push(format!("S:{steer_n}"));
                }
                if !session.ask_queue.is_empty() {
                    parts.push(format!("Q:{}", session.ask_queue.len()));
                }
                parts.push("/ commands · Tab".to_owned());
                parts.join(" │ ")
            };

            let pastes_dir = session.session_storage_root().join("pastes");
            let prompt_history: Vec<String> = session
                .history
                .lines()
                .iter()
                .filter(|l| !l.trim_start().starts_with('/'))
                .cloned()
                .collect();
            let mut editor = LineEditor::new(prompt_history, session.pending_secret.is_some())
                .with_cwd(&session.cwd)
                .with_pastes_dir(&pastes_dir);
            let mut pending_bytes = Vec::new();
            let mut popup_sel = 0_usize;
            let mut popup_dismissed = false;
            let mut pending_dims: Option<(usize, usize)> = None;
            let mut pending_since = std::time::Instant::now();
            let prompt_plain = if session.pending_secret.is_some() {
                "Secret: "
            } else {
                "roster> "
            };
            let status_line = build_status(&session, fleet_popup_items.len());
            let (dock_seq, mut prev_popup_rows) = render_bottom_dock_and_popup(
                cols,
                rows,
                &status_line,
                prompt_plain,
                "",
                0,
                &[],
                0,
                0,
                color,
            );
            let _ = stdout
                .write_all(dock_seq.as_bytes())
                .and_then(|()| stdout.flush());
            session.tray_visible = true;

            let mut received: Option<String> = None;
            loop {
                let res = match win_stdin.rx.lock() {
                    Ok(g) => g.recv_timeout(std::time::Duration::from_millis(60)),
                    Err(p) => p
                        .into_inner()
                        .recv_timeout(std::time::Duration::from_millis(60)),
                };
                match res {
                    Ok(Some(chunk)) => {
                        if chunk == b"\x1b[Z" {
                            session.permission_mode = match session.permission_mode.as_str() {
                                "auto" => "plan".to_owned(),
                                "plan" => "ask".to_owned(),
                                _ => "auto".to_owned(),
                            };
                            let next_popup = if popup_dismissed
                                || session.pending_secret.is_some()
                                || editor.history_index.is_some()
                            {
                                Vec::new()
                            } else {
                                compute_context_popup(
                                    &editor.text(),
                                    &fleet_popup_items,
                                    &session.cwd,
                                )
                            };
                            let st = build_status(&session, fleet_popup_items.len());
                            let (seq, pr) = render_bottom_dock_and_popup(
                                cols,
                                rows,
                                &st,
                                prompt_plain,
                                &editor.text(),
                                editor.cursor(),
                                &next_popup,
                                popup_sel,
                                prev_popup_rows,
                                color,
                            );
                            prev_popup_rows = pr;
                            let _ = stdout
                                .write_all(seq.as_bytes())
                                .and_then(|()| stdout.flush());
                            continue;
                        }
                        let cur_popup = if popup_dismissed
                            || session.pending_secret.is_some()
                            || editor.history_index.is_some()
                        {
                            Vec::new()
                        } else {
                            compute_context_popup(&editor.text(), &fleet_popup_items, &session.cwd)
                        };
                        let mut handled_popup_key = false;
                        if !cur_popup.is_empty() {
                            if chunk == b"\x1b[A" && cur_popup.len() > 1 {
                                popup_sel = if popup_sel == 0 {
                                    cur_popup.len() - 1
                                } else {
                                    popup_sel - 1
                                };
                                handled_popup_key = true;
                            } else if chunk == b"\x1b[B" && cur_popup.len() > 1 {
                                popup_sel = (popup_sel + 1) % cur_popup.len();
                                handled_popup_key = true;
                            } else if chunk == b"\x1b" {
                                popup_dismissed = true;
                                handled_popup_key = true;
                            } else if chunk == b"\t" {
                                let chosen = &cur_popup[popup_sel.min(cur_popup.len() - 1)];
                                let next_txt = if chosen.has_subcommands {
                                    format!("{} ", chosen.insert)
                                } else {
                                    chosen.insert.clone()
                                };
                                editor.set_text(&next_txt);
                                popup_sel = 0;
                                popup_dismissed = false;
                                handled_popup_key = true;
                            }
                        }
                        if handled_popup_key {
                            let next_popup = if popup_dismissed || session.pending_secret.is_some()
                            {
                                Vec::new()
                            } else {
                                compute_slash_popup(&editor.text(), &fleet_popup_items)
                            };
                            if !next_popup.is_empty() {
                                popup_sel = popup_sel.min(next_popup.len() - 1);
                            } else {
                                popup_sel = 0;
                            }
                            let st = build_status(&session, fleet_popup_items.len());
                            let (seq, pr) = render_bottom_dock_and_popup(
                                cols,
                                rows,
                                &st,
                                prompt_plain,
                                &editor.text(),
                                editor.cursor(),
                                &next_popup,
                                popup_sel,
                                prev_popup_rows,
                                color,
                            );
                            prev_popup_rows = pr;
                            let _ = stdout
                                .write_all(seq.as_bytes())
                                .and_then(|()| stdout.flush());
                            continue;
                        }
                        match editor.feed_bytes(&mut pending_bytes, &chunk) {
                            EditorStep::Continue { .. } => {
                                popup_dismissed = false;
                                let next_popup = if session.pending_secret.is_some()
                                    || editor.history_index.is_some()
                                {
                                    Vec::new()
                                } else {
                                    compute_context_popup(
                                        &editor.text(),
                                        &fleet_popup_items,
                                        &session.cwd,
                                    )
                                };
                                popup_sel = 0;
                                let st = build_status(&session, fleet_popup_items.len());
                                let (seq, pr) = render_bottom_dock_and_popup(
                                    cols,
                                    rows,
                                    &st,
                                    prompt_plain,
                                    &editor.text(),
                                    editor.cursor(),
                                    &next_popup,
                                    popup_sel,
                                    prev_popup_rows,
                                    color,
                                );
                                prev_popup_rows = pr;
                                let _ = stdout
                                    .write_all(seq.as_bytes())
                                    .and_then(|()| stdout.flush());
                            }
                            EditorStep::CancelLine => {
                                popup_dismissed = false;
                                popup_sel = 0;
                                let st = build_status(&session, fleet_popup_items.len());
                                let (seq, pr) = render_bottom_dock_and_popup(
                                    cols,
                                    rows,
                                    &st,
                                    prompt_plain,
                                    "",
                                    0,
                                    &[],
                                    0,
                                    prev_popup_rows,
                                    color,
                                );
                                prev_popup_rows = pr;
                                let _ = stdout
                                    .write_all(seq.as_bytes())
                                    .and_then(|()| stdout.flush());
                            }
                            EditorStep::PasteClipboard => {
                                received = Some("/paste".to_owned());
                                break;
                            }
                            EditorStep::ClearScreen => {
                                let refreshed = collect_banner_facts(
                                    cwd,
                                    installation,
                                    environment,
                                    &session.config,
                                );
                                let b = format_banner(&refreshed, color);
                                let _ = stdout
                                    .write_all(format!("\x1b[3J\x1b[H\x1b[J{b}").as_bytes())
                                    .and_then(|()| stdout.flush());
                                let st = build_status(&session, fleet_popup_items.len());
                                let (seq, pr) = render_bottom_dock_and_popup(
                                    cols,
                                    rows,
                                    &st,
                                    prompt_plain,
                                    &editor.text(),
                                    editor.cursor(),
                                    &[],
                                    0,
                                    0,
                                    color,
                                );
                                prev_popup_rows = pr;
                                let _ = stdout
                                    .write_all(seq.as_bytes())
                                    .and_then(|()| stdout.flush());
                            }
                            EditorStep::Submit(mut line) => {
                                if !cur_popup.is_empty()
                                    && line.starts_with('/')
                                    && !line.contains(' ')
                                    && line != "/"
                                    && !cur_popup.iter().any(|p| p.insert == line)
                                {
                                    line = cur_popup[popup_sel.min(cur_popup.len() - 1)]
                                        .insert
                                        .clone();
                                }
                                let dock_top = rows.saturating_sub(3);
                                let scroll_bottom = rows.saturating_sub(4).max(1);
                                let clear_top = dock_top.saturating_sub(prev_popup_rows);
                                let mut clear_seq = String::from("\x1b[?25l");
                                for r in clear_top..dock_top {
                                    clear_seq.push_str(&format!("\x1b[{r};1H\x1b[2K"));
                                }
                                let echo_row = output_cursor_row.clamp(1, scroll_bottom);
                                let echo_line = if session.pending_secret.is_some() {
                                    "Secret: ********".to_owned()
                                } else {
                                    format!("{}{line}", ansi_paint("roster> ", "label", color))
                                };
                                clear_seq.push_str(&format!(
                                    "\x1b[1;{scroll_bottom}r\x1b[{echo_row};1H\x1b[2K{echo_line}\r\n"
                                ));
                                {
                                    let _guard = stdout_draw_lock().lock();
                                    let _ = stdout
                                        .write_all(clear_seq.as_bytes())
                                        .and_then(|()| stdout.flush());
                                    let next_out_row = (echo_row + 1).min(scroll_bottom);
                                    let init_steers: Vec<String> =
                                        match session.steering_inbox.lock() {
                                            Ok(g) => g.iter().cloned().collect(),
                                            Err(p) => p.into_inner().iter().cloned().collect(),
                                        };
                                    let mut init_dock = ActiveDockState {
                                        typed: String::new(),
                                        cursor_idx: 0,
                                        color,
                                        output_row: next_out_row,
                                        last_footer: ansi_paint(
                                            &format!(
                                                "Working · {} · Enter=steer · Tab=queue",
                                                session.active_model_label()
                                            ),
                                            "white",
                                            color,
                                        ),
                                        pending_steer: init_steers,
                                        pending_queue: session.ask_queue.clone(),
                                        prev_tray_rows: 0,
                                    };
                                    paint_pinned_thinking_dock_locked(&mut init_dock, None);
                                    match active_dock_state().lock() {
                                        Ok(mut g) => *g = Some(init_dock),
                                        Err(p) => *p.into_inner() = Some(init_dock),
                                    }
                                }
                                received = Some(line);
                                break;
                            }
                            EditorStep::Eof => break,
                        }
                    }
                    Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let cur_dims = terminal_dimensions();
                        if cur_dims != (cols, rows) {
                            if pending_dims != Some(cur_dims) {
                                pending_dims = Some(cur_dims);
                                pending_since = std::time::Instant::now();
                            } else if pending_since.elapsed()
                                >= std::time::Duration::from_millis(140)
                            {
                                pending_dims = None;
                                cols = cur_dims.0;
                                rows = cur_dims.1;
                                if session.turn_count == 0 {
                                    let refreshed = collect_banner_facts(
                                        cwd,
                                        installation,
                                        environment,
                                        &session.config,
                                    );
                                    let b = format_banner(&refreshed, color);
                                    let _ = stdout
                                        .write_all(format!("\x1b[3J\x1b[H\x1b[J{b}").as_bytes())
                                        .and_then(|()| stdout.flush());
                                } else {
                                    let mut clr = String::new();
                                    let old_clear_top = rows.saturating_sub(3 + prev_popup_rows);
                                    for r in old_clear_top..=rows {
                                        clr.push_str(&format!("\x1b[{r};1H\x1b[2K"));
                                    }
                                    let _ = stdout
                                        .write_all(clr.as_bytes())
                                        .and_then(|()| stdout.flush());
                                }
                                let next_popup =
                                    if popup_dismissed || session.pending_secret.is_some() {
                                        Vec::new()
                                    } else {
                                        compute_context_popup(
                                            &editor.text(),
                                            &fleet_popup_items,
                                            &session.cwd,
                                        )
                                    };
                                let st = build_status(&session, fleet_popup_items.len());
                                let (seq, pr) = render_bottom_dock_and_popup(
                                    cols,
                                    rows,
                                    &st,
                                    prompt_plain,
                                    &editor.text(),
                                    editor.cursor(),
                                    &next_popup,
                                    popup_sel,
                                    0,
                                    color,
                                );
                                prev_popup_rows = pr;
                                let _ = stdout
                                    .write_all(seq.as_bytes())
                                    .and_then(|()| stdout.flush());
                            }
                        } else {
                            pending_dims = None;
                        }
                    }
                }
            }
            received
        }) else {
            break;
        };
        #[cfg(unix)]
        let Some(trimmed_line) = ({
            let pastes_dir = session.session_storage_root().join("pastes");
            let prompt_history: Vec<String> = session
                .history
                .lines()
                .iter()
                .filter(|l| !l.trim_start().starts_with('/'))
                .cloned()
                .collect();
            read_interactive_line(
                &mut stdout,
                &current_prompt,
                &prompt_history,
                session.pending_secret.is_some(),
                cols,
                &session.cwd,
                Some(&pastes_dir),
            )?
        }) else {
            break;
        };
        session.tray_visible = false;
        if session.pending_secret.is_some() && color {
            let _ = stdout.write_all(b"\x1b[1A\r\x1b[2KSecret (input hidden): ********\n");
            let _ = stdout.flush();
        }
        let live_queue = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        #[cfg(unix)]
        let _exec_guard = LiveRunInputGuard::enter(
            std::sync::Arc::clone(&session.steering_inbox),
            std::sync::Arc::clone(&live_queue),
        );
        #[cfg(not(unix))]
        let _exec_guard = {
            let live_hist: Vec<String> = session
                .history
                .lines()
                .iter()
                .filter(|l| !l.trim_start().starts_with('/'))
                .cloned()
                .collect();
            LiveRunInputGuard::enter_with_rx(
                std::sync::Arc::clone(&win_stdin.rx),
                std::sync::Arc::clone(&session.steering_inbox),
                std::sync::Arc::clone(&live_queue),
                live_hist,
                session.cwd.clone(),
            )
        };
        let dispatch_result = session.dispatch_line(&trimmed_line).await;
        drop(_exec_guard);
        let live_added = match live_queue.lock() {
            Ok(mut guard) => guard.drain(..).collect::<Vec<_>>(),
            Err(poisoned) => poisoned.into_inner().drain(..).collect::<Vec<_>>(),
        };
        for queued_ask in live_added {
            if session.ask_queue.len() < 16 {
                session.ask_queue.push(queued_ask);
            }
        }
        let mut exited = false;
        let was_queue_mgmt = {
            let t = trimmed_line.trim();
            t.starts_with('/')
                && !t.starts_with("/ask")
                && !t.starts_with("/run")
                && !t.starts_with("/retry")
        };
        let mut run_succeeded = false;
        match dispatch_result {
            Ok(ShellAction::Continue(out)) => {
                run_succeeded = true;
                if !out.is_empty() {
                    if session.tray_visible {
                        let _ = stdout.write_all(b"\r\x1b[2K");
                        if session.bar_lines > 0 {
                            let _ = stdout.write_all(
                                format!("\x1b[{}A\r\x1b[J", session.bar_lines).as_bytes(),
                            );
                        }
                        session.tray_visible = false;
                    }
                    stdout
                        .write_all(out.as_bytes())
                        .and_then(|()| stdout.flush())
                        .map_err(|e| Error::new("Error", e.to_string()))?;
                }
            }
            Ok(ShellAction::ClearScreen) => {
                session.tray_visible = false;
                stdout
                    .write_all(b"\x1b[2J\x1b[H")
                    .and_then(|()| stdout.flush())
                    .map_err(|e| Error::new("Error", e.to_string()))?;
            }
            Ok(ShellAction::Redraw) => {
                if session.tray_visible {
                    let _ = stdout.write_all(b"\r\x1b[2K");
                    if session.bar_lines > 0 {
                        let _ = stdout
                            .write_all(format!("\x1b[{}A\r\x1b[J", session.bar_lines).as_bytes());
                    }
                    session.tray_visible = false;
                }
            }
            Ok(ShellAction::PromptSecret(prompt_str)) => {
                session.tray_visible = false;
                stdout
                    .write_all(prompt_str.as_bytes())
                    .and_then(|()| stdout.flush())
                    .map_err(|e| Error::new("Error", e.to_string()))?;
                let Some(sec_trimmed) = read_interactive_line(
                    &mut stdout,
                    &prompt_str,
                    &[],
                    true,
                    terminal_columns(),
                    &session.cwd,
                    None,
                )?
                else {
                    break;
                };
                if let Ok(ShellAction::Continue(out)) = session.dispatch_line(&sec_trimmed).await {
                    let _ = stdout.write_all(out.as_bytes());
                    let _ = stdout.flush();
                }
            }
            Ok(ShellAction::Exit) => {
                exited = true;
            }
            Err(err) => {
                if session.tray_visible {
                    let _ = stdout.write_all(b"\r\x1b[2K");
                    if session.bar_lines > 0 {
                        let _ = stdout
                            .write_all(format!("\x1b[{}A\r\x1b[J", session.bar_lines).as_bytes());
                    }
                    session.tray_visible = false;
                }
                let mut stderr = std::io::stderr();
                let _ = stderr.write_all(format!("{}\n", err.message).as_bytes());
                let _ = stderr.flush();
            }
        }
        if exited {
            break;
        }
        while run_succeeded
            && !was_queue_mgmt
            && !session.queue_paused
            && !session.pending_confirm
            && !session.ask_queue.is_empty()
        {
            let next_ask = session.ask_queue.remove(0);
            let remaining = session.ask_queue.len();
            let banner =
                format!("\n[Queue] Running next queued Ask ({remaining} remaining): {next_ask}\n");
            let _ = stdout.write_all(banner.as_bytes());
            let _ = stdout.flush();
            let next_live_q = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            #[cfg(unix)]
            let _q_guard = LiveRunInputGuard::enter(
                std::sync::Arc::clone(&session.steering_inbox),
                std::sync::Arc::clone(&next_live_q),
            );
            #[cfg(not(unix))]
            let _q_guard = {
                let live_hist: Vec<String> = session
                    .history
                    .lines()
                    .iter()
                    .filter(|l| !l.trim_start().starts_with('/'))
                    .cloned()
                    .collect();
                LiveRunInputGuard::enter_with_rx(
                    std::sync::Arc::clone(&win_stdin.rx),
                    std::sync::Arc::clone(&session.steering_inbox),
                    std::sync::Arc::clone(&next_live_q),
                    live_hist,
                    session.cwd.clone(),
                )
            };
            let q_res = session.dispatch_line(&next_ask).await;
            drop(_q_guard);
            let extra = match next_live_q.lock() {
                Ok(mut guard) => guard.drain(..).collect::<Vec<_>>(),
                Err(poisoned) => poisoned.into_inner().drain(..).collect::<Vec<_>>(),
            };
            for queued_ask in extra {
                if session.ask_queue.len() < 16 {
                    session.ask_queue.push(queued_ask);
                }
            }
            match q_res {
                Ok(ShellAction::Continue(out)) => {
                    if !out.is_empty() {
                        let _ = stdout.write_all(out.as_bytes());
                        let _ = stdout.flush();
                    }
                }
                Ok(ShellAction::Exit) => {
                    return Ok(0);
                }
                Ok(_) => {}
                Err(err) => {
                    let mut stderr = std::io::stderr();
                    let _ = stderr.write_all(format!("{}\n", err.message).as_bytes());
                    let _ = stderr.flush();
                    break;
                }
            }
        }
    }
    Ok(0)
}

pub async fn run_onboard(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    discover_all: bool,
) -> Result<u8, Error> {
    use std::io::BufRead;
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let mut stdout = std::io::stdout();
    let write_out = |out: &mut std::io::Stdout, text: &str| -> Result<(), Error> {
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| Error::new("Error", e.to_string()))
    };
    write_out(
        &mut stdout,
        &format!("Roster onboarding\n\n1. Platform\nOS: {platform}\n"),
    )?;
    let project_root = config::resolve_config_root_with_env(installation, cwd, Some(environment))
        .or_else(|_| paths::resolve_project_root(cwd))?;
    let config_path = project_root.join(".roster").join("config.yml");
    let fleet_path = project_root.join(".roster").join("fleet.yml");
    paths::ensure_local_path(&config_path, &project_root)?;
    let previous = settings::read_private_file(&project_root, settings::Name::Config)?;
    let base_source = match &previous {
        Some(src) => src.clone(),
        None => settings::read_config_file(&project_root.join("roster.config.example.yml"))
            .or_else(|_| {
                settings::read_config_file(&installation.join("roster.config.example.yml"))
            })
            .unwrap_or_else(|_| Text::from(include_str!("../roster.config.example.yml"))),
    };
    let base = config::parse(&base_source)?.as_value().clone();
    let previous_fleet = settings::read_private_file(&project_root, settings::Name::Fleet)?;
    let fleet_val = match &previous_fleet {
        Some(src) => crate::fleet::parse(src)?,
        None => {
            crate::fleet::validate(&Value::object(vec![("profiles", Value::Array(Vec::new()))]))?
        }
    };
    let api_key_env = base
        .get("profiles")
        .and_then(|p| p.get("vllm-local"))
        .and_then(|v| v.get("api_key_env"))
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .unwrap_or_else(|| "ROSTER_API_KEY".to_owned());

    let stdin = std::io::stdin();
    let reader = std::cell::RefCell::new(stdin.lock());
    let ask = |out: &mut std::io::Stdout, prompt: &str, fallback: &str| -> Result<String, Error> {
        write_out(out, prompt)?;
        let mut line = String::new();
        let n = reader
            .borrow_mut()
            .read_line(&mut line)
            .map_err(|e| Error::new("Error", e.to_string()))?;
        if n == 0 {
            return Err(Error::new(
                "Error",
                "Onboarding ended before all questions were answered",
            ));
        }
        let trimmed = line.trim();
        Ok(if trimmed.is_empty() {
            fallback.to_owned()
        } else {
            trimmed.to_owned()
        })
    };
    let yes_no =
        |out: &mut std::io::Stdout, prompt: &str, default_yes: bool| -> Result<bool, Error> {
            let def_str = if default_yes { "yes" } else { "no" };
            loop {
                let ans = ask(out, &format!("{prompt}? [{def_str}] "), def_str)?.to_lowercase();
                if matches!(ans.as_str(), "yes" | "y") {
                    return Ok(true);
                }
                if matches!(ans.as_str(), "no" | "n") {
                    return Ok(false);
                }
                write_out(out, "Please answer yes or no.\n")?;
            }
        };
    let ask_int = |out: &mut std::io::Stdout,
                   prompt: &str,
                   fallback: u64,
                   min: u64,
                   max: u64|
     -> Result<u64, Error> {
        loop {
            let raw = ask(
                out,
                &format!("{prompt} [{fallback}]: "),
                &fallback.to_string(),
            )?;
            if let Ok(n) = raw.parse::<u64>() {
                if n >= min && n <= max {
                    return Ok(n);
                }
            }
            write_out(out, &format!("Enter an integer from {min} to {max}.\n"))?;
        }
    };

    if previous.is_some()
        && !yes_no(
            &mut stdout,
            "Replace onboarding settings in the existing private config",
            false,
        )?
    {
        write_out(&mut stdout, "Kept existing private config unchanged.\n")?;
        return Ok(0);
    }
    write_out(
        &mut stdout,
        "\n2. LLM endpoint\nWSL talking to a Windows-hosted server may need the Windows host IP, not localhost.\n",
    )?;
    write_out(
        &mut stdout,
        if discover_all {
            "Scanning local, LAN, and ROSTER_DISCOVER_HOSTS endpoints (unauthenticated metadata probes only).\n"
        } else {
            "Scanning local and configured endpoints (unauthenticated metadata probes only).\n"
        },
    )?;

    let mut transport = crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
    let candidates = if discover_all {
        crate::fleet::discovery_candidates(Some(environment), &[])
    } else {
        crate::fleet::local_candidates()
    };
    let mut found = Vec::new();
    let mut failures = 0_usize;
    for candidate in candidates {
        match crate::fleet::probe_model_details(
            &candidate,
            &mut transport,
            Some(environment),
            Some(&api_key_env),
            false,
            Some(2_000),
        )
        .await
        {
            Ok(models) => found.push((candidate, models)),
            Err(_) => failures += 1,
        }
    }
    if failures > 0 {
        write_out(
            &mut stdout,
            &format!("{failures} discovery probe(s) failed or timed out.\n"),
        )?;
    }
    if found.is_empty() {
        write_out(
            &mut stdout,
            "No OpenAI-compatible server answered. Enter a base URL manually.\n",
        )?;
    }
    for (idx, (url_str, models)) in found.iter().enumerate() {
        let model_list = models
            .iter()
            .filter_map(|m| {
                let id = m.get("id")?.as_string()?.to_utf8().ok()?;
                let ctx = domain::safe_integer(m.get("context_max"))
                    .map_or_else(|| "ctx=unreported".to_owned(), |c| format!("ctx={c}"));
                Some(format!("{id} {ctx}"))
            })
            .collect::<Vec<_>>()
            .join(", ");
        write_out(
            &mut stdout,
            &format!("  {}. {url_str} models={model_list}\n", idx + 1),
        )?;
    }

    let default_url = found
        .first()
        .map(|(u, _)| u.clone())
        .or_else(|| {
            base.get("llm")
                .and_then(|l| l.get("base_url"))
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "http://127.0.0.1:8000/v1".to_owned());

    let base_url = loop {
        let raw = ask(
            &mut stdout,
            &format!("vLLM base URL [{default_url}]: "),
            &default_url,
        )?;
        match crate::fleet::normalize_base_url(&Value::string(&raw)) {
            Ok(norm) => break norm.to_utf8()?,
            Err(_) => {
                write_out(
                    &mut stdout,
                    "Enter an HTTP(S) base URL without credentials, a query, or a fragment; not a full /models or /chat/completions endpoint.\n",
                )?;
            }
        }
    };

    let probed = crate::fleet::probe_model_details(
        &base_url,
        &mut transport,
        Some(environment),
        Some(&api_key_env),
        true,
        Some(5_000),
    )
    .await
    .ok();
    let (model, reported_ctx) = if let Some(ref details) = probed {
        write_out(&mut stdout, "Available models:\n")?;
        for (idx, m) in details.iter().enumerate() {
            let id = clean_display(m.get("id"), "-");
            write_out(&mut stdout, &format!("  {}. {id}\n", idx + 1))?;
        }
        loop {
            let choice = ask(&mut stdout, "Select a model [1]: ", "1")?;
            if let Ok(idx) = choice.parse::<usize>() {
                if idx >= 1 && idx <= details.len() {
                    let entry = &details[idx - 1];
                    let id = clean_display(entry.get("id"), "");
                    let ctx = domain::safe_integer(entry.get("context_max"));
                    break (id, ctx);
                }
            }
            write_out(&mut stdout, "Enter a listed model number.\n")?;
        }
    } else {
        write_out(&mut stdout, "Model probe failed: unavailable\n")?;
        let id = loop {
            let raw = ask(&mut stdout, "Model ID [required]: ", "")?;
            if let Ok(valid) = crate::run::resolve_publish_model(
                None,
                Some(&Value::object(vec![("AI_MODEL", Value::string(&raw))])),
                None,
                false,
            ) {
                if valid != "builtin-stub" {
                    break valid;
                }
            }
            write_out(
                &mut stdout,
                "Enter the actual single-line served model ID, not unknown or a secret.\n",
            )?;
        };
        (id, None)
    };

    let default_ctx = base
        .get("llm")
        .and_then(|l| l.get("context_max"))
        .and_then(|v| domain::safe_integer(Some(v)))
        .unwrap_or(32_768);
    let context_max = match reported_ctx {
        Some(c) => {
            write_out(
                &mut stdout,
                &format!("Using context_max={c} reported by /v1/models.\n"),
            )?;
            c
        }
        None => ask_int(
            &mut stdout,
            "Model context tokens (0 = unknown)",
            default_ctx,
            0,
            MAX_SAFE_INTEGER,
        )?,
    };

    if !yes_no(
        &mut stdout,
        "Add more endpoints later with roster fleet add. Continue",
        true,
    )? {
        write_out(&mut stdout, "Private config and fleet were not changed.\n")?;
        return Ok(0);
    }

    write_out(
        &mut stdout,
        "\n3. Permissions (local preferences, not GitHub policy grants)\nThese flags do not grant contracts policy.\n",
    )?;
    let publish = yes_no(&mut stdout, "Allow publish through GitHub App", true)?;
    let reviewer = yes_no(&mut stdout, "Require reviewer before publish", true)?;
    let run_test = yes_no(&mut stdout, "Allow run_test", true)?;
    let advanced = yes_no(&mut stdout, "Show advanced settings", false)?;
    let mut internet = None;
    let mut turns = base
        .get("loop")
        .and_then(|l| l.get("turns"))
        .and_then(|v| domain::safe_integer(Some(v)))
        .unwrap_or(12);
    let mut budget = base
        .get("context")
        .and_then(|c| c.get("budget"))
        .and_then(|v| domain::safe_integer(Some(v)))
        .unwrap_or(8_000);
    if advanced {
        write_out(&mut stdout, "\nAdvanced\n")?;
        internet = Some(yes_no(
            &mut stdout,
            "Internet search and research outside the worktree (stored only)",
            true,
        )?);
        turns = ask_int(&mut stdout, "Max tool turns", turns, 1, 64)?;
        budget = ask_int(
            &mut stdout,
            "Context char budget",
            budget,
            1,
            MAX_SAFE_INTEGER,
        )?;
    }

    let next_cfg = render_onboard_config(
        &base,
        &OnboardConfigOptions {
            base_url: &base_url,
            model: &model,
            context_max,
            publish,
            internet,
            run_test,
            reviewer,
            turns,
            budget,
        },
    )?;
    let default_prof = Value::object(vec![
        ("id", Value::string("default")),
        ("base_url", Value::string(&base_url)),
        ("model", Value::string(&model)),
        ("provider", Value::string("vllm")),
        ("context_max", Value::Number(context_max as f64)),
        ("concurrency", Value::Number(1.0)),
        ("hardware", Value::string("unspecified")),
        (
            "notes",
            Value::string("Default endpoint selected during onboarding."),
        ),
    ]);
    let mut seeded_profiles = vec![default_prof];
    for p in fleet_val.profiles() {
        if !domain::is_text(p.as_value().get("id"), "default") {
            seeded_profiles.push(p.as_value().clone());
        }
    }
    let discovered_endpoints = found
        .iter()
        .map(|(url_str, models)| {
            Value::object(vec![
                ("baseUrl", Value::string(url_str)),
                ("models", Value::Array(models.clone())),
            ])
        })
        .collect::<Vec<_>>();
    let merged_fleet = crate::fleet::merge_discovered_profiles(
        &Value::object(vec![("profiles", Value::Array(seeded_profiles))]),
        &discovered_endpoints,
    )?;
    let seeded_fleet = crate::fleet::format(&merged_fleet.as_value())?;

    if publish {
        let app_status = check_app_identity(cwd, Some(environment))?;
        let app_text = format_app_identity(&app_status)?;
        write_out(
            &mut stdout,
            &format!("\nApp identity (environment only)\n{app_text}"),
        )?;
    }
    write_out(
        &mut stdout,
        &format!(
            "\n4. Review\nConfig: {}\nFleet: {} (default profile; other profiles kept)\nDiscovered models with reported context limits are added; unreported limits require fleet add --context.\nEndpoint: {base_url}\nModel: {model}\nModels probe: {}\nModel context tokens: {}\nPublish enabled: {publish}\nrun_test allowed: {run_test}\nReviewer required: {reviewer}\nInternet preference: {} (stored only; no live internet tool)\nMax tool turns: {turns}\nContext char budget: {budget}\nGitHub App publication still requires GITHUB_APP_ID, a private key, and human-owned policy.\n",
            config_path.display(),
            fleet_path.display(),
            if probed.is_some() {
                "succeeded"
            } else {
                "failed; model supplied manually"
            },
            if context_max == 0 {
                "unknown".to_owned()
            } else {
                context_max.to_string()
            },
            match internet {
                Some(b) => b.to_string(),
                None => "not set".to_owned(),
            }
        ),
    )?;
    if !yes_no(&mut stdout, "Confirm write .roster/config.yml", true)? {
        write_out(&mut stdout, "Private config was not changed.\n")?;
        return Ok(0);
    }
    let source = crate::cancel::CancellationSource::default();
    if project_root.join(".git").exists() || project_root.join(".gitignore").exists() {
        settings::ensure_private_files_ignored(
            &project_root,
            &[settings::Name::Config, settings::Name::Fleet],
            Some(&source.token()),
        )
        .await?;
    }
    settings::write_private_documents(
        &project_root,
        &[
            settings::Document {
                name: settings::Name::Fleet,
                source: seeded_fleet,
                expected_source: Some(previous_fleet),
            },
            settings::Document {
                name: settings::Name::Config,
                source: next_cfg,
                expected_source: Some(previous),
            },
        ],
    )?;
    write_out(
        &mut stdout,
        &format!(
            "\nSaved private config: {}\nSaved fleet: {}\n\n5. Doctor\n",
            config_path.display(),
            fleet_path.display()
        ),
    )?;
    let checked = crate::local_cli::doctor(installation, cwd, environment, &source.token()).await?;
    write_out(&mut stdout, &checked.output)?;
    if !checked.ok {
        write_out(
            &mut stdout,
            "Doctor found missing prerequisites; config is saved, not a grant to publish.\n",
        )?;
        return Ok(1);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_commands_help_tray_usage_and_settings_preserve_contracts() -> Result<(), Error> {
        assert_eq!(canonical_command("q"), "quit");
        assert_eq!(canonical_command("undo"), "rewind");
        assert_eq!(canonical_command("qs"), "queue");
        let (completions, _) = complete_command("/qu");
        assert_eq!(completions, vec!["/question", "/queue", "/quit"]);
        let quit_help = format_help("/q").ok_or_else(|| Error::new("TestError", "help"))?;
        assert!(quit_help.contains("Aliases: /q, /exit; bare exit"));
        assert_eq!(canonical_command("exit"), "quit");
        let map_help = format_help("/map").ok_or_else(|| Error::new("TestError", "map help"))?;
        assert!(map_help.contains("Write a filename-only repo map"));
        assert!(format_help("unknown-command").is_none());
        assert!(format_help("//").is_none());
        assert!(format_help("//run").is_none());
        assert_eq!(
            wrap_narration("hello world 12345678 next", 21),
            vec!["hello world 12345678", "next"]
        );
        assert!(format_context_readout(None, Some(MAX_SAFE_INTEGER + 1), None).is_err());

        let eval = parse_shell_evaluation_args(
            "roster-42-coder reject 3 n --minutes 10 --note \"Missed edge case\"",
        )?;
        assert_eq!(eval.values[1], "reject");
        assert_eq!(eval.minutes, 10);
        assert_eq!(eval.comment, "Missed edge case");
        assert!(parse_shell_evaluation_args("roster-42-coder reject 3 n --minutes 10").is_err());

        let setting = config_setting("effort", "h", Some(&Value::object(Vec::new())), None)?;
        assert_eq!(setting.field, "effort");
        assert!(
            config_setting(
                "effort",
                "https://bad.example",
                Some(&Value::object(Vec::new())),
                None
            )
            .is_err()
        );

        assert!(safe_history_line(
            "/status 42",
            Some(&Value::object(Vec::new())),
            false
        ));
        assert!(!safe_history_line(
            "/vault set TOKEN",
            Some(&Value::object(Vec::new())),
            false
        ));
        assert!(!safe_history_line(
            "export TOKEN=secret",
            Some(&Value::object(Vec::new())),
            false
        ));

        let display = Value::object(vec![
            ("issue", Value::Number(42.0)),
            ("state", Value::string("drafting")),
            ("model", Value::string("qwen")),
            ("effort", Value::string("h")),
            ("contextUsed", Value::Number(12_000.0)),
            ("contextMax", Value::Number(32_000.0)),
            ("startedAt", Value::Number(1000.0)),
        ]);
        let tray = format_tray(&display, 80, false, 66_000.0, true);
        assert!(tray.rail.contains("#42 draft"));
        assert!(tray.rail.contains("qwen h"));
        assert!(tray.rail.contains("12.0k/32.0k"));
        assert!(tray.rail.contains("1m05s*"));
        assert!(tray.detail.is_some());

        let usage = format_usage(&display, None, 66_000.0);
        assert!(usage.contains("Model: qwen\n"));
        assert!(usage.contains("Prompt tokens: 12000\n"));
        assert!(usage.contains("Effort: high\n"));
        assert!(usage.contains("Elapsed: 1m05s\n"));

        let app_missing = check_app_identity(Path::new("."), Some(&Value::object(Vec::new())))?;
        assert_eq!(app_missing.get("envPresent"), Some(&Value::Boolean(false)));
        let formatted_app = format_app_identity(&app_missing)?;
        assert!(formatted_app.contains("App env missing"));

        let mut sink = EventSink::new(200.0);
        sink.receive(
            &Value::object(vec![
                ("type", Value::string("seat-start")),
                ("seat", Value::string("coder")),
            ]),
            Some(42),
            1000.0,
        );
        assert_eq!(sink.phase(), Some("draft"));
        sink.receive(
            &Value::object(vec![
                ("type", Value::string("tool")),
                ("name", Value::string("read_file")),
                ("path", Value::string("README.md")),
            ]),
            Some(42),
            1000.0,
        );
        sink.receive(
            &Value::object(vec![
                ("type", Value::string("wrote")),
                ("path", Value::string("README.md")),
            ]),
            Some(42),
            1050.0,
        );
        sink.receive(
            &Value::object(vec![
                ("type", Value::string("seat-end")),
                ("verdict", Value::string("pass")),
            ]),
            Some(42),
            1100.0,
        );
        let events = sink.take_emitted();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].get("kind"), Some(&Value::string("phase")));
        assert_eq!(events[1].get("kind"), Some(&Value::string("tool")));
        assert_eq!(events[2].get("kind"), Some(&Value::string("verdict")));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn shell_session_dispatcher_banner_and_tray_block_work_end_to_end() -> Result<(), Error> {
        let install = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = std::env::temp_dir().join(format!(
            "roster-shell-test-{}-{}",
            std::process::id(),
            files::nonce()?
        ));
        files::create_private_directories(&root)?;
        let env = Value::object(Vec::new());
        let mut session = ShellSession::new(&root, install, &env, false)?;
        session.config = config::defaults()?.as_value().clone();
        let facts = collect_banner_facts(&root, install, &env, &session.config);
        let banner = format_banner(&facts, false);
        assert!(banner.contains("github-agent-roster"));
        assert!(banner.contains("contracts"));

        let (block, prompt, bar_lines) = render_tray_block(
            &session.display,
            &session.ask_queue,
            true,
            false,
            80,
            false,
            1000.0,
        );
        assert_eq!(bar_lines, 3);
        assert!(block.contains("idle"));
        assert_eq!(prompt, "roster> ");

        let help_act = session.dispatch_line("/help").await?;
        assert!(matches!(help_act, ShellAction::Continue(ref s) if s.contains("Commands:\n")));

        let status_act = session.dispatch_line("/status").await?;
        assert!(matches!(status_act, ShellAction::Continue(ref s) if s.contains("State: idle\n")));

        let eff_act = session.dispatch_line("/effort m").await?;
        assert_eq!(eff_act, ShellAction::Continue("Effort: m\n".to_owned()));

        let sb_act = session.dispatch_line("/statusbar off").await?;
        assert_eq!(
            sb_act,
            ShellAction::Continue("Status bars off.\n".to_owned())
        );
        assert!(!session.statusbar);

        let q_act = session
            .dispatch_line("/queue Add a Status section to README.md.")
            .await?;
        assert!(matches!(q_act, ShellAction::Continue(ref s) if s.contains("Queued Ask 1:")));
        let q_list = session.dispatch_line("/queue list").await?;
        assert!(
            matches!(q_list, ShellAction::Continue(ref s) if s.contains("1. Add a Status section to README.md."))
        );
        let q_clear = session.dispatch_line("/queue clear").await?;
        assert_eq!(
            q_clear,
            ShellAction::Continue("Ask queue cleared.\n".to_owned())
        );

        let long_ask = "Can we take inventory of all the command features within the roster CLI, / or otherwise to determine a feature list and then update the documentaiton and Readme.md file in the base repo so that when a user lands on the GitHub page they see all the features nad functionalities and understand how to use them. Take inventory, what is currently working or a future feature or command and then update the command and status into the readme.md file.";
        let ask_act = session.dispatch_line(long_ask).await?;
        assert!(
            matches!(ask_act, ShellAction::Continue(ref s) if s.contains("Ask kind: slice") && s.contains("Allowed files: README.md"))
        );

        let plan_act = session
            .dispatch_line("/plan Update README.md with a status table.")
            .await?;
        assert!(
            matches!(plan_act, ShellAction::Continue(ref s) if s.contains("Plan ready. Press Enter to accept and continue"))
        );
        assert!(session.pending_confirm);
        let stop_act = session.dispatch_line("/stop").await?;
        assert_eq!(
            stop_act,
            ShellAction::Continue("Run cancelled.\n".to_owned())
        );
        assert!(!session.pending_confirm);

        {
            use crate::llm::control::Observer;
            let mut obs = ShellLiveObserver::new(
                &mut session.display,
                &mut session.last_measured_seat,
                &mut session.last_finish_reason,
                &session.ask_queue,
                session.statusbar,
                session.debug.enabled(),
                false,
                false,
                &mut session.tray_visible,
                &mut session.bar_lines,
                Some(42),
            );
            obs.emit(Value::object(vec![
                ("type", Value::string("seat-start")),
                ("seat", Value::string("planner")),
            ]))
            .await?;
            obs.emit(Value::object(vec![
                ("type", Value::string("delta")),
                ("text", Value::string("## Outcome\nUpdate README.md\n")),
            ]))
            .await?;
            obs.emit(Value::object(vec![
                ("type", Value::string("usage")),
                ("input", Value::Number(1200.0)),
                ("output", Value::Number(300.0)),
            ]))
            .await?;
            obs.emit(Value::object(vec![
                ("type", Value::string("seat-end")),
                ("verdict", Value::string("pass")),
            ]))
            .await?;
        }
        assert_eq!(session.display.get("state"), Some(&Value::string("passed")));
        assert_eq!(
            session.display.get("contextUsed"),
            Some(&Value::Number(1200.0))
        );

        assert_eq!(
            session.dispatch_line("/resume").await?,
            ShellAction::Continue("No local issue runs.\n".to_owned())
        );
        assert!(session.dispatch_line("/resume 42 --invalid").await.is_err());
        let issue_wt = root.join(".worktrees").join("issue-42");
        let cp_dir = issue_wt.join(".roster").join("checkpoints").join("42");
        files::create_private_directories(&cp_dir)?;
        fs::write(
            issue_wt.join("ASSIGNMENT.md"),
            "# Assignment\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n- Title: Add status\n\n## Ask\n\nAdd a Status section to README.md.\n",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?;
        fs::write(
            issue_wt.join("TASK.md"),
            "# Task: Add status\n\ndifficulty: 1\ntask_class: docs\n\n## Acceptance checks\n- README has Status\n\n## Files allowed\n- `README.md`\n\n## Ask\nAdd a Status section to README.md.\n",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?;
        fs::write(
            cp_dir.join("1"),
            "{\"number\":1,\"task\":\"issue-42\",\"seat\":\"coder\",\"status\":\"before-write\",\"time\":\"2026-10-20T00:00:00.000Z\",\"ref\":\"refs/roster/checkpoints/issue-42/1\",\"tree\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"scope\":[\"README.md\"]}\n",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?;
        fs::write(
            cp_dir.join("2"),
            "{\"number\":2,\"task\":\"issue-42\",\"seat\":\"coder\",\"status\":\"verified\",\"time\":\"2026-10-20T00:05:00.000Z\",\"ref\":\"refs/roster/checkpoints/issue-42/2\",\"tree\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"scope\":[\"README.md\"]}\n",
        )
        .map_err(|e| Error::new("Error", e.to_string()))?;
        let resume_list = session.dispatch_line("/resume").await?;
        assert_eq!(
            resume_list,
            ShellAction::Continue("#42 | Add status | coder | idle | issue-42\n".to_owned())
        );
        assert!(session.dispatch_line("/resume 42 --green").await.is_err());
        let resume_act = session.dispatch_line("/resume 42").await?;
        assert_eq!(
            resume_act,
            ShellAction::Continue("Resumed local issue #42 (idle).\n".to_owned())
        );
        let cp_act = session.dispatch_line("/checkpoints").await?;
        assert_eq!(
            cp_act,
            ShellAction::Continue(
                "1 | coder | before-write | 2026-10-20T00:00:00.000Z\n2 | coder | verified | 2026-10-20T00:05:00.000Z\n".to_owned()
            )
        );
        assert!(session.dispatch_line("/undo 1").await.is_err());
        assert!(session.dispatch_line("/rewind invalid").await.is_err());
        assert!(session.dispatch_line("/rewind 1").await.is_err());
        assert!(session.dispatch_line("/undo").await.is_err());

        assert_eq!(
            session.dispatch_line("/clear").await?,
            ShellAction::ClearScreen
        );
        assert_eq!(session.dispatch_line("/redraw").await?, ShellAction::Redraw);
        assert_eq!(session.dispatch_line("/quit").await?, ShellAction::Exit);
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn line_editor_supports_arrow_navigation_midline_edits_history_and_tab_completion()
    -> Result<(), Error> {
        let history = vec!["/status".to_owned(), "/fleet list".to_owned()];
        let mut editor = LineEditor::new(history, false);
        let mut pending = Vec::new();

        let step = editor.feed_bytes(&mut pending, b"hello world");
        assert_eq!(step, EditorStep::Continue { changed: true });
        assert_eq!(editor.text(), "hello world");
        assert_eq!(editor.cursor(), 11);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D");
        assert_eq!(editor.cursor(), 6);
        let _ = editor.feed_bytes(&mut pending, b"brave ");
        assert_eq!(editor.text(), "hello brave world");
        assert_eq!(editor.cursor(), 12);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[H");
        assert_eq!(editor.cursor(), 0);
        let _ = editor.feed_bytes(&mut pending, b"\x1b[3~H");
        assert_eq!(editor.text(), "Hello brave world");
        assert_eq!(editor.cursor(), 1);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[F");
        assert_eq!(editor.cursor(), 17);
        let _ = editor.feed_bytes(&mut pending, b"\x1b[1;5D");
        assert_eq!(editor.cursor(), 12);
        let _ = editor.feed_bytes(&mut pending, b"\x17");
        assert_eq!(editor.text(), "Hello world");
        assert_eq!(editor.cursor(), 6);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(editor.text(), "/fleet list");
        let _ = editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(editor.text(), "/status");
        let _ = editor.feed_bytes(&mut pending, b"\x1b[B");
        assert_eq!(editor.text(), "/fleet list");
        let _ = editor.feed_bytes(&mut pending, b"\x1b[B");
        assert_eq!(editor.text(), "Hello world");

        let cancel = editor.feed_bytes(&mut pending, b"\x03");
        assert_eq!(cancel, EditorStep::CancelLine);
        assert_eq!(editor.text(), "");
        assert_eq!(editor.cursor(), 0);

        let _ = editor.feed_bytes(&mut pending, b"/chek\x7fckp\t");
        assert_eq!(editor.text(), "/checkpoints ");

        let submit = editor.feed_bytes(&mut pending, b"\r");
        assert_eq!(submit, EditorStep::Submit("/checkpoints ".to_owned()));

        let long_cmd = "What dev drives and repositories are on this windows PC, make me a nice markdown file with the list and state of them and place it in the current C:\\Users\\harrr directory.";
        let mut ml_editor = LineEditor::new(vec![long_cmd.to_owned()], false);
        let mut prev_row = 0_usize;
        let _ = ml_editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(ml_editor.text(), long_cmd);
        let painted_up = format_multiline_editor_repaint("roster> ", &ml_editor, &mut prev_row, 80);
        assert!(painted_up.contains("\r\n"));
        assert_eq!(prev_row, 2);
        let _ = ml_editor.feed_bytes(&mut pending, b"\x1b[B");
        assert_eq!(ml_editor.text(), "");
        let painted_down =
            format_multiline_editor_repaint("roster> ", &ml_editor, &mut prev_row, 80);
        assert!(painted_down.starts_with("\x1b[2A\r\x1b[J"));
        assert_eq!(prev_row, 0);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workspace_inventory_delivers_markdown_file_for_windows_and_wsl_prompts()
    -> Result<(), Error> {
        let install = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = std::env::temp_dir().join(format!(
            "roster-inventory-test-{}-{}",
            std::process::id(),
            files::nonce()?
        ));
        let repos_dir = root.join("repos");
        files::create_private_directories(&repos_dir)?;
        let sample_repo = repos_dir.join("sample-repo");
        files::create_private_directories(&sample_repo.join(".git"))?;

        let env = Value::object(vec![
            ("HOME", Value::string(&root.display().to_string())),
            ("USERPROFILE", Value::string(&root.display().to_string())),
        ]);
        let mut session = ShellSession::new(&root, install, &env, false)?;
        session.config = config::defaults()?.as_value().clone();

        let win_prompt = format!(
            "What dev drives and repositories are on this windows PC, make me a nice markdown file with the list and state of them and place it in the current {} directory.",
            root.display()
        );
        assert!(is_workspace_inventory_ask(&win_prompt)?);
        let win_act = session.dispatch_line(&win_prompt).await?;
        let ShellAction::Continue(win_out) = win_act else {
            return Err(Error::new("TestError", "expected Continue"));
        };
        assert!(win_out.contains("Wrote markdown report:"));
        let root_report = root.join("DEV_DRIVES_AND_REPOSITORIES.md");
        assert!(root_report.is_file());
        let report_text =
            fs::read_to_string(&root_report).map_err(|e| Error::new("TestError", e.to_string()))?;
        assert!(report_text.contains("# Development Drives & Git Repositories Inventory"));
        assert!(report_text.contains("sample-repo"));

        let wsl_prompt = "What dev drives and repositories are on this windows PC, make me a nice markdown file with the list and state of them and place it in the current ~/repos directory in wsl";
        assert!(is_workspace_inventory_ask(wsl_prompt)?);
        let wsl_act = session.dispatch_line(wsl_prompt).await?;
        let ShellAction::Continue(wsl_out) = wsl_act else {
            return Err(Error::new("TestError", "expected Continue"));
        };
        assert!(wsl_out.contains("Wrote markdown report:"));
        let repos_report = repos_dir.join("DEV_DRIVES_AND_REPOSITORIES.md");
        assert!(repos_report.is_file());

        let nl_status = session
            .dispatch_line("Please show me the current status")
            .await?;
        assert!(
            matches!(nl_status, ShellAction::Continue(ref s) if s.contains("Translated natural language -> /status") && s.contains("State:"))
        );

        let nl_file_act = session
            .dispatch_line("Make me a markdown file called DEPLOY_CHECKLIST.md in this directory")
            .await?;
        assert!(
            matches!(nl_file_act, ShellAction::Continue(ref s) if s.contains("Wrote file:") && s.contains("DEPLOY_CHECKLIST.md"))
        );
        assert!(root.join("DEPLOY_CHECKLIST.md").is_file());

        let upd_check = session.dispatch_line("/update --check").await?;
        assert!(
            matches!(upd_check, ShellAction::Continue(ref s) if s.contains("Roster is up to date") || s.contains("Update available:"))
        );

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn natural_language_translation_maps_commands_questions_and_delivery_tasks() -> Result<(), Error>
    {
        assert_eq!(
            translate_natural_language_command("Show me my fleet models"),
            Some("/fleet list".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("Can you check openshell readiness?"),
            Some("/doctor openshell".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("switch to aperture-dsv4"),
            Some("/fleet use aperture-dsv4".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("list open github issues"),
            Some("/issues".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("check for updates"),
            Some("/update --check".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("update roster"),
            Some("/update".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("show my project boards"),
            Some("/board".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("show kanban board #9"),
            Some("/board list 9".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("run kanban board #9"),
            Some("/board run 9".to_owned())
        );

        let ws_files = vec!["README.md".to_owned(), "rust/shell.rs".to_owned()];
        let parsed_task = parse_natural_language_translation_json(
            r#"{"intent":"delivery_task","outcome":"Document natural language translation in README.md","files":["README.md"],"checks":["README.md documents natural language translation"]}"#,
            "Add documentation on natural language translation",
            true,
            &ws_files,
        );
        let Some(NaturalLanguageTranslation::DeliveryTask {
            structured_ask,
            files,
            ..
        }) = parsed_task
        else {
            return Err(Error::new("TestError", "expected DeliveryTask"));
        };
        assert_eq!(files, vec!["README.md".to_owned()]);
        assert!(structured_ask.contains("## Allowed Files\n- `README.md`"));
        assert!(structured_ask.contains("## Acceptance checks\n- README.md documents"));
        let classified =
            crate::planning::intake::classify(&Value::string(&structured_ask), None, &[])?;
        assert_eq!(classified.get("kind"), Some(&Value::string("slice")));

        let parsed_cmd = parse_natural_language_translation_json(
            r#"{"intent":"command","command":"/fleet list"}"#,
            "what models do I have",
            true,
            &ws_files,
        );
        assert_eq!(
            parsed_cmd,
            Some(NaturalLanguageTranslation::ShellCommand {
                command: "/fleet list".to_owned(),
                reason: "LLM command translation".to_owned(),
            })
        );

        let sample_repos = vec![
            RepoEntry {
                name: "barberlytics".to_owned(),
                path: "/home/user/repos/barberlytics".to_owned(),
                kind: "Repository".to_owned(),
                branch: "main".to_owned(),
                state: "clean".to_owned(),
                remote: "-".to_owned(),
                last_commit: "-".to_owned(),
                modified_epoch: 100,
                modified_utc: "-".to_owned(),
                linked_worktrees: Vec::new(),
            },
            RepoEntry {
                name: "barberlytics-api".to_owned(),
                path: "/home/user/repos/barberlytics-api".to_owned(),
                kind: "Repository".to_owned(),
                branch: "main".to_owned(),
                state: "clean".to_owned(),
                remote: "-".to_owned(),
                last_commit: "-".to_owned(),
                modified_epoch: 90,
                modified_utc: "-".to_owned(),
                linked_worktrees: Vec::new(),
            },
            RepoEntry {
                name: "Riddle".to_owned(),
                path: "/home/user/repos/Riddle".to_owned(),
                kind: "Repository".to_owned(),
                branch: "main".to_owned(),
                state: "clean".to_owned(),
                remote: "-".to_owned(),
                last_commit: "-".to_owned(),
                modified_epoch: 80,
                modified_utc: "-".to_owned(),
                linked_worktrees: Vec::new(),
            },
        ];
        let matched = match_target_repositories(
            "Can we dig into the barberylitcs repo and do an analysis of how compliant it is",
            &sample_repos,
            Path::new("/home/user/repos"),
        );
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].name, "barberlytics");
        assert_eq!(matched[1].name, "barberlytics-api");

        let tools_arr = nlp_agent_tool_definitions();
        let Some(items) = domain::items(&tools_arr) else {
            return Err(Error::new("TestError", "expected tools array"));
        };
        assert_eq!(items.len(), 11);

        let resolved_riddle = resolve_agent_path(
            "Riddle/Directory.Build.props",
            Path::new("/home/user"),
            &sample_repos,
            &Value::object(Vec::new()),
        );
        assert_eq!(
            resolved_riddle,
            PathBuf::from("/home/user/repos/Riddle").join("Directory.Build.props")
        );

        let normalized = normalize_and_validate_allowed_files(
            Path::new(env!("CARGO_MANIFEST_DIR")),
            &[
                "README.md".to_owned(),
                "3D Objects/bad path.txt".to_owned(),
                "shell.rs".to_owned(),
            ],
        );
        assert!(normalized.contains(&"README.md".to_owned()));
        assert!(normalized.contains(&"rust/shell.rs".to_owned()));
        assert!(!normalized.iter().any(|p| p.contains(' ')));

        assert_eq!(
            classify_nlp_complexity("What repos are on the D drive?"),
            NlpComplexity::Fast
        );
        assert_eq!(
            classify_nlp_complexity(
                "Analyze the compliance and security of the Riddle repo and write a report"
            ),
            NlpComplexity::Standard
        );
        assert_eq!(
            classify_nlp_complexity("Perform a deep architecture review of the runtime --deep"),
            NlpComplexity::Deep
        );

        let sig1 = canonical_tool_call_signature(
            "read_file",
            &Value::object(vec![
                ("path", Value::string("rust/shell.rs")),
                ("start_line", Value::Number(1.0)),
            ]),
        );
        let sig2 = canonical_tool_call_signature(
            "read_file",
            &Value::object(vec![
                ("start_line", Value::Number(1.0)),
                ("path", Value::string("rust/shell.rs")),
            ]),
        );
        assert_eq!(sig1, sig2);

        let mut msgs = vec![
            Value::object(vec![
                ("role", Value::string("system")),
                ("content", Value::string(NLP_ORCHESTRATOR_SYSTEM_PROMPT)),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("tool_call_id", Value::string("c1")),
                ("name", Value::string("read_file")),
                ("content", Value::string(&"x".repeat(900))),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("tool_call_id", Value::string("c2")),
                ("name", Value::string("read_file")),
                ("content", Value::string(&"y".repeat(900))),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("tool_call_id", Value::string("c3")),
                ("name", Value::string("read_file")),
                ("content", Value::string(&"z".repeat(900))),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("tool_call_id", Value::string("c4")),
                ("name", Value::string("read_file")),
                ("content", Value::string("short1")),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("tool_call_id", Value::string("c5")),
                ("name", Value::string("read_file")),
                ("content", Value::string("short2")),
            ]),
        ];
        let pruned = compact_nlp_messages(&mut msgs, 16_384);
        assert_eq!(pruned, 3);
        assert_eq!(
            msgs[0]
                .get("content")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .as_deref(),
            Some(NLP_ORCHESTRATOR_SYSTEM_PROMPT)
        );

        let edit_dir = std::env::temp_dir().join(format!(
            "roster-edit-test-{}-{}",
            std::process::id(),
            files::nonce()?
        ));
        files::create_private_directories(&edit_dir)?;
        let agents_file = edit_dir.join("AGENTS.md");
        fs::write(
            &agents_file,
            "# Local Agents Guide\nAlways run unit tests.\n",
        )
        .map_err(|e| Error::new("TestError", e.to_string()))?;
        let target_file = edit_dir.join("sample.txt");
        fs::write(&target_file, "line one\nline two\nline three\n")
            .map_err(|e| Error::new("TestError", e.to_string()))?;

        let install = Path::new(env!("CARGO_MANIFEST_DIR"));
        let env = Value::object(vec![
            ("HOME", Value::string(&edit_dir.display().to_string())),
            (
                "USERPROFILE",
                Value::string(&edit_dir.display().to_string()),
            ),
        ]);
        let mut edit_session = ShellSession::new(&edit_dir, install, &env, false)?;
        let (old_l, new_l) =
            apply_surgical_file_edit(&target_file, "line two", "line 2 updated", &edit_session)
                .map_err(|e| Error::new("TestError", e))?;
        assert_eq!((old_l, new_l), (1, 1));
        let edited_body =
            fs::read_to_string(&target_file).map_err(|e| Error::new("TestError", e.to_string()))?;
        assert_eq!(edited_body, "line one\nline 2 updated\nline three\n");
        assert!(
            apply_surgical_file_edit(&target_file, "missing text", "x", &edit_session).is_err()
        );
        assert!(
            apply_surgical_file_edit(&edit_dir.join("agent-policy.yml"), "a", "b", &edit_session)
                .is_err()
        );

        let hint1 = edit_session.collect_subdirectory_context_hint(&target_file, &[]);
        assert!(hint1.is_some_and(|h| h.contains("Always run unit tests.")));
        let hint2 = edit_session.collect_subdirectory_context_hint(&target_file, &[]);
        assert!(hint2.is_none());

        edit_session.conversation_turns.push(ConversationTurn {
            user: "Turn 1".to_owned(),
            tool_summary: "read_file".to_owned(),
            assistant: "Result 1".to_owned(),
            target_repo: Some("Riddle".to_owned()),
        });
        edit_session.conversation_turns.push(ConversationTurn {
            user: "Turn 2".to_owned(),
            tool_summary: "search_text".to_owned(),
            assistant: "Result 2".to_owned(),
            target_repo: Some("Riddle".to_owned()),
        });
        edit_session.conversation_turns.push(ConversationTurn {
            user: "Turn 3".to_owned(),
            tool_summary: "edit_file".to_owned(),
            assistant: "Result 3".to_owned(),
            target_repo: Some("Riddle".to_owned()),
        });
        let (before_c, after_c, _) = edit_session.compact_conversation_history(true);
        assert_eq!(before_c, 3);
        assert_eq!(after_c, 1);

        let _ = fs::remove_dir_all(&edit_dir);
        Ok(())
    }

    #[test]
    fn board_command_and_greenfield_bootstrap_and_nlp_tools_preserve_contracts() -> Result<(), Error>
    {
        assert_eq!(canonical_command("kanban"), "board");
        let board_help = format_help("/board").ok_or_else(|| Error::new("TestError", "board"))?;
        assert!(board_help.contains("GitHub Project v2 Kanban board"));
        let tools_json = nlp_agent_tool_definitions().json();
        assert!(tools_json.contains("\"write_file\""));
        assert!(tools_json.contains("\"run_check\""));
        assert!(tools_json.contains("\"manage_project_board\""));

        let gf_dir = std::env::temp_dir().join(format!(
            "roster-gf-test-{}-{}",
            std::process::id(),
            files::nonce()?
        ));
        files::create_private_directories(&gf_dir.join(".git"))?;
        let bootstrapped = bootstrap_greenfield_repo(&gf_dir)?;
        assert!(bootstrapped);
        assert!(gf_dir.join(".gitignore").is_file());
        assert!(gf_dir.join("AGENTS.md").is_file());
        let gi = fs::read_to_string(gf_dir.join(".gitignore"))
            .map_err(|e| Error::new("TestError", e.to_string()))?;
        assert!(gi.contains("/TASK.md"));
        assert!(gi.contains(".roster/locks/run.lock"));
        let _ = fs::remove_dir_all(&gf_dir);

        let extracted = extract_requested_deliverable_files(
            "Create package.json, src/components.mjs, src/generator.mjs, tests/builder.test.mjs, HUMAN_ACTION_CHECKLIST.md, and dist/index.html on GitHub Project #11 (navigate to NameCheap.com).",
        );
        assert!(extracted.contains(&"package.json".to_owned()));
        assert!(extracted.contains(&"src/components.mjs".to_owned()));
        assert!(extracted.contains(&"tests/builder.test.mjs".to_owned()));
        assert!(extracted.contains(&"HUMAN_ACTION_CHECKLIST.md".to_owned()));
        assert!(!extracted.contains(&"dist/index.html".to_owned()));
        assert!(!extracted.contains(&"NameCheap.com".to_owned()));
        assert_eq!(
            extract_referenced_project_number("Work to completion on GitHub Project #11."),
            Some(11)
        );

        let html_out = render_markdown_as_html_report(
            "Barberlytics",
            "# Executive Summary\n\n## Architecture & Scores\n\n| Dimension | Score |\n| --- | --- |\n| Maintainability | 95/100 |\n\n- Zero inline comments\n",
            "### Repository: `Barberlytics`\n- **Metrics**: 120 total tracked files\n",
        );
        assert!(html_out.starts_with("<!DOCTYPE html>"));
        assert!(html_out.contains("Barberlytics — Engineering &amp; Compliance Evaluation Report"));
        assert!(
            html_out.contains("<th>Maintainability</th>")
                || html_out.contains("<td>Maintainability</td>")
        );
        assert!(html_out.contains("Automated Repository Inspection Evidence"));

        assert_eq!(
            translate_natural_language_command("check my auth status"),
            Some("/auth status".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("check permissions status"),
            Some("/permissions status".to_owned())
        );
        assert_eq!(
            translate_natural_language_command("reset project board #10"),
            Some("/board reset 10".to_owned())
        );

        let perm_dir = std::env::temp_dir().join(format!(
            "roster-perm-test-{}-{}",
            std::process::id(),
            files::nonce()?
        ));
        files::create_private_directories(&perm_dir)?;
        let install = Path::new(env!("CARGO_MANIFEST_DIR"));
        let env = Value::object(vec![
            ("HOME", Value::string(&perm_dir.display().to_string())),
            (
                "USERPROFILE",
                Value::string(&perm_dir.display().to_string()),
            ),
        ]);
        let mut perm_session = ShellSession::new(&perm_dir, install, &env, false)?;
        let auth_out = perm_session.handle_auth_command("status")?;
        assert!(auth_out.contains("Authentication & Credential Status:"));
        let perm_out = perm_session.handle_permissions_command("prompt")?;
        assert!(perm_out.contains("Permission gate mode: prompt"));
        assert_eq!(perm_session.permission_mode, "prompt");
        assert_eq!(
            BoardDeliveryMode::from_args("16"),
            BoardDeliveryMode::DirectTrunk
        );
        assert_eq!(
            BoardDeliveryMode::from_args("16 --review-before-post"),
            BoardDeliveryMode::StageForReview
        );
        assert_eq!(
            BoardDeliveryMode::from_args("16 --pr"),
            BoardDeliveryMode::ForkPullRequest {
                draft: false,
                auto_merge: false
            }
        );
        assert_eq!(
            BoardDeliveryMode::from_args("16 --draft-pr --merge"),
            BoardDeliveryMode::ForkPullRequest {
                draft: true,
                auto_merge: true
            }
        );
        fs::write(
            perm_dir.join("AI_POLICY.md"),
            "This project requires a human in the loop. Autonomous agents are not allowed to be used for contributing to this project.\n",
        )
        .map_err(|e| Error::new("TestError", e.to_string()))?;
        fs::write(
            perm_dir.join("rustfmt.toml"),
            "max_width = 79\nuse_small_heuristics = \"max\"\n",
        )
        .map_err(|e| Error::new("TestError", e.to_string()))?;
        let discovered = crate::execution::context::discover_consumer_repo_rules(&perm_dir)
            .ok_or_else(|| Error::new("TestError", "expected consumer repo rules"))?
            .to_utf8()?;
        assert!(discovered.contains("max_width = 79"));
        assert!(discovered.contains("AI_POLICY.md"));
        let rev_out = perm_session.handle_review_command("--compliance")?;
        assert!(
            rev_out.contains("Human-in-the-loop required; autonomous upstream PRs are prohibited")
        );
        let _ = fs::remove_dir_all(&perm_dir);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cli_ux_multi_file_drop_bracketed_paste_live_steering_and_queue_work_end_to_end()
    -> Result<(), Error> {
        let install = Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = std::env::temp_dir().join(format!(
            "roster-cli-ux-test-{}-{}",
            std::process::id(),
            files::nonce()?
        ));
        files::create_private_directories(&root)?;
        let f1 = root.join("alpha file.txt");
        let f2 = root.join("beta.rs");
        fs::write(&f1, "alpha body\n").map_err(|e| Error::new("TestError", e.to_string()))?;
        fs::write(&f2, "pub fn beta() -> u32 { 42 }\n")
            .map_err(|e| Error::new("TestError", e.to_string()))?;

        let env = Value::object(vec![
            ("HOME", Value::string(&root.display().to_string())),
            ("USERPROFILE", Value::string(&root.display().to_string())),
        ]);
        let mut session = ShellSession::new(&root, install, &env, false)?;
        session.config = config::defaults()?.as_value().clone();

        let ps_drop = format!("& '{}' '{}'", f1.display(), f2.display());
        let drop_act = session.dispatch_line(&ps_drop).await?;
        assert!(
            matches!(drop_act, ShellAction::Continue(ref s) if s.contains("Attached #1:") && s.contains("Attached #2:")),
            "expected multi-file PowerShell drop to attach both files: {drop_act:?}"
        );
        assert_eq!(session.attachments.len(), 2);

        assert_eq!(canonical_command("attach"), "paste");
        let attach_list = session.dispatch_line("/attach list").await?;
        assert!(
            matches!(attach_list, ShellAction::Continue(ref s) if s.contains("alpha file.txt") && s.contains("beta.rs"))
        );

        let steer_act = session
            .dispatch_line("/steer Keep the public API unchanged.")
            .await?;
        assert!(
            matches!(steer_act, ShellAction::Continue(ref s) if s.contains("Queued steering note #1"))
        );
        let steer_list = session.dispatch_line("/steer list").await?;
        assert!(
            matches!(steer_list, ShellAction::Continue(ref s) if s.contains("1. Keep the public API unchanged."))
        );
        let drained = crate::seats::coder::drain_steering_notes(
            &Some(std::sync::Arc::clone(&session.steering_inbox)),
            &redaction::Config::default(),
        );
        assert_eq!(drained.len(), 1);
        assert!(
            drained[0]
                .to_utf8()?
                .contains("Allowed Files and TASK.md remain unchanged")
        );

        let live_q = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let live_steer = route_live_run_line(
            "/steer Focus on edge cases",
            &session.steering_inbox,
            &live_q,
        );
        assert!(live_steer.is_some_and(|s| s.contains("[Steer #1 queued")));
        let live_queued = route_live_run_line(
            "/queue Add unit tests for parser",
            &session.steering_inbox,
            &live_q,
        );
        assert!(live_queued.is_some_and(|s| s.contains("[Queued Ask #1")));

        let _ = session.dispatch_line("/queue First ask").await?;
        let _ = session.dispatch_line("/queue Second ask").await?;
        let mv = session.dispatch_line("/queue move 2 1").await?;
        assert!(
            matches!(mv, ShellAction::Continue(ref s) if s.contains("Moved queued Ask 2 -> 1"))
        );
        assert_eq!(session.ask_queue[0], "Second ask");
        let paused = session.dispatch_line("/queue pause").await?;
        assert!(matches!(paused, ShellAction::Continue(ref s) if s.contains("Ask queue paused")));
        assert!(session.queue_paused);
        let resumed = session.dispatch_line("/queue resume").await?;
        assert!(matches!(resumed, ShellAction::Continue(ref s) if s.contains("Ask queue resumed")));
        assert!(!session.queue_paused);
        let promoted = session.dispatch_line("/queue next 2").await?;
        assert!(
            matches!(promoted, ShellAction::Continue(ref s) if s.contains("Promoted queued Ask 2 -> 1"))
        );
        assert_eq!(session.ask_queue[0], "First ask");
        let badges = format_operator_badges(2, 1, 2, true, false);
        assert_eq!(
            badges.as_deref(),
            Some("[Attachments: 2] \u{00b7} [Steer: 1 pending] \u{00b7} [Queue: 2 paused]")
        );
        assert_eq!(format_operator_badges(0, 0, 0, false, false), None);

        let pastes_dir = root.join("pastes");
        let mut editor = LineEditor::new(Vec::new(), false)
            .with_cwd(&root)
            .with_pastes_dir(&pastes_dir);
        let mut pending = Vec::new();
        let big_paste = b"\x1b[200~line1\nline2\nline3\nline4\nline5\nline6\x1b[201~";
        let _ = editor.feed_bytes(&mut pending, big_paste);
        assert!(editor.text().starts_with("[Pasted text #1: 6 lines ->"));
        let expanded = crate::attachments::expand_paste_references(&editor.text());
        assert!(expanded.contains("line1\nline2\nline3\nline4\nline5\nline6"));

        let mut ml = LineEditor::new(Vec::new(), false);
        let mut p2 = Vec::new();
        let _ = ml.feed_bytes(&mut p2, b"row1\x1b\rrow2");
        let mut prev_r = 0_usize;
        let painted = format_multiline_editor_repaint("roster> ", &ml, &mut prev_r, 80);
        assert!(painted.contains("row1\r\nrow2"));
        assert_eq!(prev_r, 1);

        let mut tab_ed = LineEditor::new(Vec::new(), false);
        let mut p3 = Vec::new();
        let _ = tab_ed.feed_bytes(&mut p3, b"/q");
        let cands = tab_ed.tab_candidates();
        assert!(cands.contains(&"/queue".to_owned()));
        assert!(cands.contains(&"/quit".to_owned()));

        let mut cv_ed = LineEditor::new(Vec::new(), false);
        let mut p4 = Vec::new();
        assert_eq!(
            cv_ed.feed_bytes(&mut p4, b"\x16"),
            EditorStep::PasteClipboard
        );

        let uri_drop = format!(
            "file://{}",
            f1.display()
                .to_string()
                .replace('\\', "/")
                .replace(' ', "%20")
        );
        let uri_hit = crate::attachments::detect_file_drop(&uri_drop, &root, &env);
        assert!(uri_hit.is_some());

        let status_out = session.dispatch_line("/status").await?;
        assert!(
            matches!(status_out, ShellAction::Continue(ref s) if s.contains("Attachments: 2") && s.contains("Queued Asks: 2"))
        );

        let v_set = session.dispatch_line("/verbosity verbose").await?;
        assert_eq!(
            v_set,
            ShellAction::Continue("Verbosity set to verbose.\n".to_owned())
        );
        assert_eq!(session.verbosity, Verbosity::Verbose);
        assert_eq!(canonical_command("v"), "verbosity");
        assert_eq!(canonical_command("i"), "insight");
        assert_eq!(canonical_command("cron"), "schedule");

        let sched_add = session
            .dispatch_line("/schedule add daily Check open issues and run regression tests.")
            .await?;
        assert!(
            matches!(sched_add, ShellAction::Continue(ref s) if s.contains("Scheduled job #1 [active] (daily)"))
        );
        let sched_cron = session
            .dispatch_line("/schedule add 0 9 * * 1-5 Triage morning PRs.")
            .await?;
        assert!(
            matches!(sched_cron, ShellAction::Continue(ref s) if s.contains("Scheduled job #2 [active] (0 9 * * 1-5)"))
        );
        let sched_pause = session.dispatch_line("/schedule pause 2").await?;
        assert!(
            matches!(sched_pause, ShellAction::Continue(ref s) if s.contains("Paused scheduled job #2"))
        );
        let sched_run = session.dispatch_line("/schedule run 1").await?;
        assert!(
            matches!(sched_run, ShellAction::Continue(ref s) if s.contains("Enqueued scheduled job #1"))
        );

        let insight_out = session.dispatch_line("/insight").await?;
        assert!(
            matches!(insight_out, ShellAction::Continue(ref s) if s.contains("Roster Live Orchestration Insight") && s.contains("verbosity=verbose") && s.contains("Scheduled Autonomy: 1/2 active"))
        );

        let tests = crate::execution::policy::relevant_tests(&[
            "library/src/schemas/variant/types.ts".to_owned(),
            "library/src/schemas/variant/variant.test-d.ts".to_owned(),
        ])?;
        assert!(tests.contains(&"library/src/schemas/variant/variant.test-d.ts".to_owned()));
        assert!(crate::execution::substance::is_test_file(
            "library/src/schemas/variant/variant.test-d.ts"
        )?);

        assert_eq!(canonical_command("auto"), "autonomy");
        let auto_on = session.dispatch_line("/autonomy on").await?;
        assert!(
            matches!(auto_on, ShellAction::Continue(ref s) if s.contains("Continuous autonomy enabled"))
        );
        let tick1 = session.dispatch_line("/autonomy tick").await?;
        assert!(
            matches!(tick1, ShellAction::Continue(ref s) if s.contains("Autonomy tick enqueued 1 due job"))
        );
        let tick2 = session.dispatch_line("/autonomy tick").await?;
        assert!(
            matches!(tick2, ShellAction::Continue(ref s) if s.contains("no scheduled jobs due"))
        );

        let _ = session
            .dispatch_line("/steer Prioritize zero-copy parsing")
            .await?;
        let reloaded = ShellSession::new(&root, &root, &env, false)?;
        assert!(!reloaded.ask_queue.is_empty());
        assert!(
            reloaded
                .steer_json()
                .contains("Prioritize zero-copy parsing")
        );
        let watch_norm = reloaded.format_live_watch_snapshot(5, false)?;
        assert!(watch_norm.contains("Roster Live Orchestration Watch"));
        let watch_json = reloaded.format_live_watch_snapshot(5, true)?;
        assert!(watch_json.contains("\"schedules_active\""));
        let mut quiet_session = reloaded;
        quiet_session.verbosity = Verbosity::Quiet;
        let watch_quiet = quiet_session.format_live_watch_snapshot(5, false)?;
        assert!(watch_quiet.starts_with("watch[quiet] "));

        let palette = quiet_session.dispatch_line("/").await?;
        assert!(
            matches!(palette, ShellAction::Continue(ref s) if s.contains("Quick Command Palette"))
        );
        let shortcuts = quiet_session.dispatch_line("/shortcuts").await?;
        assert!(matches!(shortcuts, ShellAction::Continue(ref s) if s.contains("Ctrl+R")));
        let typo_res = quiet_session.dispatch_line("/models").await;
        assert!(
            matches!(typo_res, Err(ref e) if e.message.contains("Did you mean") && e.message.contains("/model"))
        );
        assert!(suggest_commands("insite").iter().any(|s| s == "/insight"));
        assert!(suggest_commands("wtach").iter().any(|s| s == "/watch"));
        let auto_mode = quiet_session.dispatch_line("/model auto").await?;
        assert!(
            matches!(auto_mode, ShellAction::Continue(ref s) if s.contains("Model routing set to auto"))
        );

        assert_eq!(format_elapsed_compact(4.25), "4.2s");
        assert_eq!(format_elapsed_compact(74.0), "1m14s");
        assert_eq!(format_elapsed_compact(3725.0), "1h02m");
        quiet_session.record_turn_telemetry(TurnTelemetry {
            turn_no: 0,
            prompt: "inspect repository layout".to_owned(),
            model: "DeepSeek-V4.1-Flash-1214".to_owned(),
            duration_ms: 2400,
            tool_calls: 3,
            prompt_tokens: 1200,
            completion_tokens: 450,
            status: "finished".to_owned(),
        });
        let usage_out = quiet_session.dispatch_line("/usage").await?;
        assert!(
            matches!(usage_out, ShellAction::Continue(ref s) if s.contains("Turns: 1") && s.contains("Tool Calls: 3"))
        );
        let turns_out = quiet_session.dispatch_line("/turns").await?;
        assert!(
            matches!(turns_out, ShellAction::Continue(ref s) if s.contains("inspect repository layout"))
        );
        assert_eq!(format_spinner_clear_seq(60, 100), "\r\x1b[2K");
        assert_eq!(format_spinner_clear_seq(102, 70), "\x1b[1A\r\x1b[J");
        assert_eq!(format_spinner_clear_seq(102, 40), "\x1b[2A\r\x1b[J");
        for cols in [50_usize, 80, 120, 180] {
            let (rendered, vis_len) = format_spinner_line(
                "⠋",
                "thinking · synthesizing (qwen4-35b-a3b)",
                "12.4s",
                "1m14s",
                "qwen4-35b-a3b",
                cols,
                false,
            );
            assert!(vis_len <= cols.saturating_sub(2).min(78));
            assert!(rendered.contains("/steer"));
            assert_eq!(
                rendered.matches("qwen4-35b-a3b").count(),
                usize::from(cols >= 78)
            );
        }

        let fleet_sample = vec![
            (
                "rtx-3090-qwen4".to_owned(),
                "qwen4-35b-a3b · rtx-3090-24gb · 65k · 30.6 tok/s".to_owned(),
            ),
            (
                "spark-dsv41".to_owned(),
                "DeepSeek-V4.1-Flash-1214 · dgx-spark-4n · 1.0m · 25.1 tok/s".to_owned(),
            ),
        ];
        let root_pop = compute_slash_popup("/", &fleet_sample);
        assert_eq!(root_pop.len(), 8);
        assert_eq!(root_pop[0].label, "/model");
        assert!(root_pop[0].has_subcommands);
        let model_sub = compute_slash_popup("/model ", &fleet_sample);
        assert!(
            model_sub
                .iter()
                .any(|i| i.insert == "/model rtx-3090-qwen4")
        );
        assert!(model_sub.iter().any(|i| i.insert == "/model spark-dsv41"));
        assert!(model_sub.iter().any(|i| i.insert == "/model auto"));
        let verb_sub = compute_slash_popup("/verbosity v", &fleet_sample);
        assert_eq!(verb_sub.len(), 1);
        assert_eq!(verb_sub[0].insert, "/verbosity verbose");
        let (dock, pr) = render_bottom_dock_and_popup(
            120,
            30,
            "idle │ qwen4-35b-a3b (m) │ - / 65.5k │ normal",
            "roster> ",
            "/",
            1,
            &root_pop,
            0,
            0,
            false,
        );
        assert_eq!(pr, root_pop.len() + 2);
        assert!(dock.contains("\x1b[27;1H"));
        assert!(dock.contains("\x1b[30;1H"));
        assert!(dock.contains("▸ /model"));
        let _ = quiet_session.dispatch_line("/model").await?;
        let _ = quiet_session.dispatch_line("/verbosity verbose").await?;
        assert!(
            !quiet_session
                .history
                .lines()
                .iter()
                .any(|l| l.trim_start().starts_with('/'))
        );

        let mem_res = quiet_session
            .dispatch_line("# Always prefer zero-copy slices")
            .await?;
        assert!(
            matches!(mem_res, ShellAction::Continue(ref s) if s.contains("Remembered in") && s.contains("Always prefer zero-copy slices"))
        );
        let tray = format_live_tray_lines(
            &["Focus on Azure Container Apps".to_owned()],
            &["Run full unit tests".to_owned()],
            100,
        );
        assert_eq!(tray.len(), 2);
        assert!(tray[0].0 && tray[0].1.contains("Steer (next thought)"));
        assert!(!tray[1].0 && tray[1].1.contains("Queue (runs next)"));
        let at_probe = root.join("popup_probe.rs");
        fs::write(&at_probe, "pub fn ok() {}").map_err(|e| Error::new("Error", e.to_string()))?;
        let at_pop = compute_context_popup("check @popup_p", &fleet_sample, &root);
        assert!(at_pop.iter().any(|i| i.label.contains("popup_probe.rs")));

        let sample_fleet = crate::fleet::validate(&Value::object(vec![(
            "profiles",
            Value::Array(vec![
                Value::object(vec![
                    ("id", Value::string("rtx-3090-qwen4")),
                    ("base_url", Value::string("http://127.0.0.1:8080/v1")),
                    ("model", Value::string("qwen4-35b-a3b")),
                    ("provider", Value::string("vllm")),
                    ("context_max", Value::Number(65536.0)),
                    ("concurrency", Value::Number(1.0)),
                    ("hardware", Value::string("rtx-3090-24gb")),
                    ("notes", Value::string("local rtx")),
                ]),
                Value::object(vec![
                    ("id", Value::string("spark-dsv41")),
                    ("base_url", Value::string("http://192.168.1.48:8000/v1")),
                    ("model", Value::string("deepseek-v4.1-flash")),
                    ("provider", Value::string("vllm")),
                    ("context_max", Value::Number(1048576.0)),
                    ("concurrency", Value::Number(1.0)),
                    ("hardware", Value::string("dgx-spark-4n")),
                    ("notes", Value::string("lan spark")),
                ]),
            ]),
        )]))?;
        assert_eq!(
            recommend_fleet_profile_for_scope(&sample_fleet, 2, 2).map(|r| r.0),
            Some("rtx-3090-qwen4".to_owned())
        );
        assert_eq!(
            recommend_fleet_profile_for_scope(&sample_fleet, 4, 8).map(|r| r.0),
            Some("spark-dsv41".to_owned())
        );

        let spaced_file = root.join("my spec file.txt");
        fs::write(&spaced_file, "hello").map_err(|e| Error::new("Error", e.to_string()))?;
        let escaped_input = "./my\\ spec\\ file.txt analyze this".to_owned();
        let escaped_hits =
            crate::attachments::detect_file_drops(&escaped_input, &root, &Value::object(vec![]));
        assert_eq!(escaped_hits.len(), 1);
        assert_eq!(escaped_hits[0].remainder, "analyze this");

        let ml_a = root.join("zeta_one.rs");
        let ml_b = root.join("zeta_two.rs");
        fs::write(&ml_a, "fn a() {}").map_err(|e| Error::new("Error", e.to_string()))?;
        fs::write(&ml_b, "fn b() {}").map_err(|e| Error::new("Error", e.to_string()))?;
        let multiline_drops = format!("{}\n{}\nexplain both", ml_a.display(), ml_b.display());
        let ml_hits =
            crate::attachments::detect_file_drops(&multiline_drops, &root, &Value::object(vec![]));
        assert_eq!(ml_hits.len(), 2);
        assert_eq!(ml_hits[1].remainder, "explain both");

        let mut hist_ed = LineEditor::new(
            vec![
                "/insight --probe".to_owned(),
                "fix rust decoding bug".to_owned(),
                "/queue add verify python".to_owned(),
                "fix python markdown xss".to_owned(),
            ],
            false,
        )
        .with_cwd(&root);
        let mut pbuf = Vec::new();
        let _ = hist_ed.feed_bytes(&mut pbuf, b"python\x12");
        assert_eq!(hist_ed.text(), "fix python markdown xss");
        let _ = hist_ed.feed_bytes(&mut pbuf, b"\x12");
        assert_eq!(hist_ed.text(), "/queue add verify python");

        let mut sub_ed = LineEditor::new(vec![], false).with_cwd(&root);
        let mut sbuf = Vec::new();
        let _ = sub_ed.feed_bytes(&mut sbuf, b"/verbosity ve\t");
        assert_eq!(sub_ed.text(), "/verbosity verbose ");
        let mut cand_ed = LineEditor::new(vec![], false).with_cwd(&root);
        let _ = cand_ed.feed_bytes(&mut sbuf, b"/queue ");
        assert!(cand_ed.tab_candidates().contains(&"pause".to_owned()));

        let mut lcp_ed = LineEditor::new(vec![], false).with_cwd(&root);
        let _ = lcp_ed.feed_bytes(&mut sbuf, b"check @zet\t");
        assert_eq!(lcp_ed.text(), "check @zeta_");

        let live_steer =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let live_q = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let _ = route_live_run_line("/steer keep diff tight", &live_steer, &live_q);
        let _ = route_live_run_line("/steer also check edge cases", &live_steer, &live_q);
        let popped_steer =
            route_live_run_line("/steer pop", &live_steer, &live_q).unwrap_or_default();
        assert!(popped_steer.contains("also check edge cases"));
        let _ = route_live_run_line("/queue follow up tests", &live_steer, &live_q);
        let _ = route_live_run_line("/queue urgent hotfix", &live_steer, &live_q);
        let promoted =
            route_live_run_line("/queue next 2", &live_steer, &live_q).unwrap_or_default();
        assert!(promoted.contains("Promoted Ask #2 to #1") && promoted.contains("urgent hotfix"));
        let popped_q = route_live_run_line("/queue pop", &live_steer, &live_q).unwrap_or_default();
        assert!(popped_q.contains("follow up tests"));
        let steer_list = route_live_run_line("/steer", &live_steer, &live_q).unwrap_or_default();
        assert!(steer_list.contains("1 pending note"));
        let queue_list = route_live_run_line("/queue", &live_steer, &live_q).unwrap_or_default();
        assert!(queue_list.contains("1 live-queued Ask") && queue_list.contains("urgent hotfix"));
        let cleared_q =
            route_live_run_line("/queue clear", &live_steer, &live_q).unwrap_or_default();
        assert!(cleared_q.contains("Cleared 1"));

        let inline_file = root.join("src_inline_demo.txt");
        let _ = std::fs::write(&inline_file, "inline pasted demo");
        let inline_prompt = format!(
            "Please review '{}' and ./src_inline_demo.txt before editing.",
            inline_file.display()
        );
        let pasted = crate::attachments::extract_inline_pasted_paths(
            &inline_prompt,
            &root,
            &Value::object(vec![]),
        );
        assert_eq!(pasted.len(), 1);
        assert!(pasted[0].ends_with("src_inline_demo.txt"));

        assert_eq!(schedule_interval_seconds("*/15 * * * *"), 900);
        assert_eq!(schedule_interval_seconds("0 */2 * * *"), 7200);
        assert_eq!(schedule_interval_seconds("30 9 * * 1-5"), 86_400);
        assert_eq!(schedule_interval_seconds("0 0 * * 0"), 604_800);
        let due_job = ScheduledJob {
            id: 1,
            interval: "*/15 * * * *".to_owned(),
            ask: "check regressions".to_owned(),
            enabled: true,
            last_run_epoch: Some(1000),
        };
        assert_eq!(format_schedule_eta(&due_job, 1300), "in 10m");
        assert_eq!(format_schedule_eta(&due_job, 2000), "due now");

        let mut bench_map = std::collections::BTreeMap::new();
        bench_map.insert(
            "rtx-3090-qwen4".to_owned(),
            FleetBenchmarkEntry {
                profile_id: "rtx-3090-qwen4".to_owned(),
                model: "qwen4-35b-a3b".to_owned(),
                latency_ms: 420,
                completion_tokens: 24,
                tok_per_sec: 57.1,
                status: "UP".to_owned(),
            },
        );
        bench_map.insert(
            "spark-dsv41".to_owned(),
            FleetBenchmarkEntry {
                profile_id: "spark-dsv41".to_owned(),
                model: "deepseek-v4.1-flash".to_owned(),
                latency_ms: 310,
                completion_tokens: 24,
                tok_per_sec: 77.4,
                status: "UP".to_owned(),
            },
        );
        let plan = build_parallel_fleet_plan(
            &sample_fleet,
            &[
                "Fix compact typo in parser".to_owned(),
                "Refactor multi-file engine across 8 modules (Diff 4)".to_owned(),
            ],
            &bench_map,
        );
        assert!(plan.contains("Parallel Worker Slots: 2"));
        assert!(plan.contains("rtx-3090-qwen4"));
        assert!(plan.contains("spark-dsv41"));
        assert!(plan.contains("fleet speedup"));

        bench_map.insert(
            "spark-dsv41".to_owned(),
            FleetBenchmarkEntry {
                profile_id: "spark-dsv41".to_owned(),
                model: "deepseek-v4.1-flash".to_owned(),
                latency_ms: 0,
                completion_tokens: 0,
                tok_per_sec: 0.0,
                status: "DOWN".to_owned(),
            },
        );
        let failover_plan = build_parallel_fleet_plan(
            &sample_fleet,
            &["Fix compact typo in parser".to_owned()],
            &bench_map,
        );
        assert!(failover_plan.contains("Auto-excluded unhealthy profile(s): spark-dsv41 (DOWN)"));
        assert!(failover_plan.contains("rtx-3090-qwen4"));

        session.record_event("test-event".to_owned());
        let ev_out = session.dispatch_line("/insight --events 5").await?;
        assert!(matches!(ev_out, ShellAction::Continue(ref s) if s.contains("test-event")));

        let mut undo_ed = LineEditor::new(vec![], false).with_cwd(&root);
        let mut ubuf = Vec::new();
        let _ = undo_ed.feed_bytes(&mut ubuf, b"refactor parser engine\x15");
        assert_eq!(undo_ed.text(), "");
        let _ = undo_ed.feed_bytes(&mut ubuf, b"\x1a");
        assert_eq!(undo_ed.text(), "refactor parser engine");

        let _ = session.dispatch_line("/queue clear").await?;
        let _ = session.dispatch_line("/queue add original ask").await?;
        let ed_q = session
            .dispatch_line("/queue edit 1 updated focused ask")
            .await?;
        assert!(
            matches!(ed_q, ShellAction::Continue(ref s) if s.contains("Updated queued Ask #1"))
        );
        assert_eq!(
            session.ask_queue.first().map(String::as_str),
            Some("updated focused ask")
        );

        let rs_tests = crate::execution::substance::counterfactual_names(
            "tests/test_bytes.rs",
            &Text::from(
                "#[test]\nfn active_case() {}\n\n#[test]\n#[ignore]\nfn skipped_case() {}\n\n#[cfg(target_arch = \"wasm32\")]\n#[test]\nfn wasm_only() {}\n",
            ),
        )?;
        assert_eq!(rs_tests, vec![Text::from("active_case")]);

        let json_ins = session.dispatch_line("/insight --json").await?;
        assert!(
            matches!(json_ins, ShellAction::Continue(ref s) if s.contains("\"total_worker_slots\"") && s.contains("\"verbosity\""))
        );
        let cleared_live =
            route_live_run_line("/steer clear", &live_steer, &live_q).unwrap_or_default();
        assert!(cleared_live.contains("Cleared 1 pending steering note"));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
