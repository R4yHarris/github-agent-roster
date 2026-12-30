pub const COMMAND_GROUPS: &[&str] = &["Session", "Ask", "Model", "Board", "Human", "Settings"];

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
            description: "Show cached session fields, queue readiness and the last queue attempt without a model or GitHub request.",
            example: "/status",
            flags: &["--offline: use local cached evidence only"],
            aliases: &[],
        },
        CommandPage {
            name: "todos",
            group: "Session",
            usage: "/todos [--json]",
            description: "Show the latest observed coder acceptance checklist, even while running. Read-only progress, not a review verdict or a queue.",
            example: "/todos",
            flags: &["--json: return a checklist or null when no checks are tracked"],
            aliases: &[],
        },
        CommandPage {
            name: "why",
            group: "Session",
            usage: "/why [--json]",
            description: "Explain the last failure in this session: category, plain-language cause, redacted evidence and next steps. Read-only: no model call, network request or file write.",
            example: "/why --json",
            flags: &["--json: machine-readable failure report"],
            aliases: &[],
        },
        CommandPage {
            name: "agents",
            group: "Session",
            usage: "/agents [status|tree|list|show N] [--json]",
            description: "Inspect active phase, elapsed time, queue, steering and observed child waves, even while running. show N inspects a registered issue worktree when idle. /processes is an alias; /stop cancels only the current run.",
            example: "/agents tree",
            flags: &[
                "--json: machine-readable read-only snapshot",
                "list: up to 32 registered issue worktrees by issue number when idle; Git registration does not mean running",
                "show N: registered ordinary issue worktree only; no mutation or resume",
            ],
            aliases: &["processes"],
        },
        CommandPage {
            name: "history",
            group: "Session",
            usage: "/history [search QUERY]",
            description: "Show the last 20 stored safe commands or search the newest 20 safe matches.",
            example: "/history search /queue",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "notify",
            group: "Session",
            usage: "/notify [status|attention|all|off|test] [--json]",
            description: "Show or set this process's attention alert: one terminal bell after a work line fails, blocks or waits for your decision. all adds runs of 15 seconds or more that succeed. Silent while healthy, in piped runs and for read-only commands; the status rail text stays primary.",
            example: "/notify all",
            flags: &[
                "--json: machine-readable status only",
                "test: ring once now; needs stdin and stdout terminals",
                "ROSTER_NOTIFY=off|attention|all sets the starting mode",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "session",
            group: "Session",
            usage: "/session [status|list|show ID|resume ID] [--json]",
            description: "Inspect this session, list saved sessions, show one, or restore its conversation/workspace context. Resume never restarts a seat or process; /history remains separate persisted command history.",
            example: "/session resume 1",
            flags: &[
                "--json: machine-readable current or saved session snapshot",
                "show/resume ID: number from the last displayed list, 8+ hexadecimal characters or latest; no process restart",
            ],
            aliases: &["sessions"],
        },
        CommandPage {
            name: "resume",
            group: "Session",
            usage: "/resume [N|session ID] [--green]",
            description: "List local issue runs, attach to one for inspection, or restore a saved shell session with /resume session ID. --green is blocked until native restore approval is available.",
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
            name: "copyrepo",
            group: "Session",
            usage: "/copyrepo SOURCE DESTINATION",
            description: "Copy a standalone local Git repository into a new directory after explicit approval. Quote paths with spaces. No models, network clone, or overwrite.",
            example: r#"/copyrepo "\\wsl.localhost\Ubuntu\home\me\project" "D:\dev\project""#,
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "git",
            group: "Session",
            usage: "/git init [PATH] | status [PATH] | worktree add NAME [--branch BRANCH] [--path PATH]",
            description: "Local-only Git setup and inspection. Mutations ask once; an empty baseline is created only when a worktree needs HEAD. No remote or push.",
            example: "/git worktree add rust-migration",
            flags: &["--elevated: request OS elevation explicitly"],
            aliases: &[],
        },
        CommandPage {
            name: "fs",
            group: "Session",
            usage: "/fs read|create|write|edit|delete|mkdir|copy|move PATH [ARGS]",
            description: "Native file CRUD and directory management. Mutations ask once; delete directories requires --recursive and refuses repository roots and protected paths.",
            example: "/fs edit README.md \"old\" \"new\"",
            flags: &[
                "--recursive: delete a bounded non-repository directory",
                "--elevated: request native UAC or sudo",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "sudo",
            group: "Session",
            usage: "/sudo COMMAND [ARGS]",
            description: "Request one-time OS elevation: Windows UAC or Linux/macOS sudo. Never bypasses Roster protected paths or Git publication policy.",
            example: "/sudo whoami",
            flags: &[],
            aliases: &["elevate"],
        },
        CommandPage {
            name: "auth",
            group: "Settings",
            usage: "/auth [status|scopes|token NAME]",
            description: "Check GitHub and model credential availability. Use token NAME to enter a value at the hidden prompt; inline secret values are refused.",
            example: "/auth status",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "identity",
            group: "Settings",
            usage: "/identity [status|setup --id ID --key PATH [--replace]|clear]",
            description: "Configure the machine GitHub App identity from an external key path. Status is offline; key contents and tokens are never stored.",
            example: "/identity status",
            flags: &["--replace: explicitly replace an existing identity"],
            aliases: &[],
        },
        CommandPage {
            name: "passkey",
            group: "Settings",
            usage: "/passkey [status|verify|forget]",
            description: "Inspect verification policy and provider availability, request OS verification, or forget this session's verification without removing credentials or grants.",
            example: "/passkey status",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "permissions",
            group: "Settings",
            usage: "/permissions [status|mode|list|rules|dirs|sandbox|allow|ask|deny|test|remove|revoke|clear|reset]",
            description: "Inspect and manage explicit permission rules and grants. Precedence is managed deny > operator deny > ask > allow; no blanket auto/YOLO. Rules can be session, project or machine scoped.",
            example: "/permissions test fs:write src/lib.rs",
            flags: &[
                "allow|ask|deny Kind(pattern) [--scope session|project|machine]",
                "mode prompt|read-only|accept-edits (process only)",
                "test|explain|why ACTION TARGET (no execution)",
                "sandbox: show actual OpenShell readiness, never claim containment",
            ],
            aliases: &["permission"],
        },
        CommandPage {
            name: "directory",
            group: "Settings",
            usage: "/directory [list|add PATH [--read-only|--write] [--scope session|project|machine]|remove PATH|ID]",
            description: "Grant bounded external directory access. Discovery never grants permission. Default is read-only for this session; write grants are explicit and never grant shell or publication authority.",
            example: "/directory add D:\\oss --read-only --scope session",
            flags: &[
                "--write: explicit read/write access; broad roots are refused",
                "--persistent or --always: machine scope",
            ],
            aliases: &["add-dir"],
        },
        CommandPage {
            name: "exec",
            group: "Session",
            usage: "/exec COMMAND [ARGS]",
            description: "Request a host shell command through the same permission gate as !command. No implicit approval; WSL and OS commands remain bounded by policy.",
            example: "/exec git status",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "verbosity",
            group: "Settings",
            usage: "/verbosity [quiet|normal|verbose]",
            description: "Choose results only, phases and waits, or detailed tool and streaming output for this session.",
            example: "/verbosity verbose",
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
            name: "tools",
            group: "Session",
            usage: "/tools [--json]",
            description: "List the native tools a model can call, their access class and permission gate. Read-only; it grants nothing and calls no model.",
            example: "/tools",
            flags: &["--json: machine-readable tool and boundary list"],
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
            description: "Request a checkpoint restore (/undo means latest). Native restore is not yet available; use /checkpoints to inspect.",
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
            usage: "/ask [TEXT|--last [--json]|--turns [--json]|--turn N [--json]|--reuse [N] [--steer]]",
            description: "Run a local Ask, inspect retained turns, or reuse one as a queued Ask or steering note without starting work.",
            example: "/ask Add a Status section to README.md.",
            flags: &[
                "--last [--json]: read-only, redacted; while running shows only an Ask recorded for this run (up to 16384 bytes)",
                "--turns: list retained Ask positions, including resumed turns; --turn N shows one",
                "--reuse [N]: append the last or selected Ask to the queue without executing it; --steer adds a steering note instead",
            ],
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
            usage: "/plan TEXT | /plan --edit",
            description: "Preview a private draft. Enter accepts a bounded slice; /stop keeps the draft without executing it.",
            example: "/plan Add a Status section to README.md.",
            flags: &[
                "--edit: revise the pending Ask at plan>. Enter previews again; clear and press Enter to cancel.",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "run",
            group: "Ask",
            usage: "/run [N [--review-before-post|--pr|--draft-pr]]",
            description: "Run the saved local Ask or an existing issue. For a preview instead, use /plan TEXT.",
            example: "/run 108 --review-before-post",
            flags: &[
                "--review-before-post: retain the verified issue worktree for review",
                "--pr or --draft-pr: request a fork pull request after verification",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "retry",
            group: "Ask",
            usage: "/retry",
            description: "Run the saved Ask again, or resubmit the last Ask text if there is no saved draft.",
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
            usage: "/steer [TEXT|list [--json]|show N|edit N TEXT|queue N|drop N|clear]",
            description: "Add or inspect live steering without widening Allowed Files or editing TASK.md. Edit, drop or move to the queue when idle; list, show and clear remain available while running.",
            example: "/steer Keep the public API unchanged.",
            flags: &[
                "--json: machine-readable pending notes while idle or running; inspection never consumes them",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "queue",
            group: "Ask",
            usage: "/queue [TEXT|list [--brief|--json]|show N|edit N TEXT|duplicate N|recall N|steer N|next N|move FROM TO|drop N|pause|resume|run|clear]",
            description: "Queue up to 16 Asks FIFO. Inspect, pause or resume during work. Edit, recall or move to steering when idle. /queue run starts only the head and preserves it on blockers; failures are not requeued. /q remains quit.",
            example: "/queue Add a Status section to README.md.",
            flags: &[
                "--brief: readiness, next Ask preview and last outcome",
                "--json: machine-readable queue, readiness and last outcome",
            ],
            aliases: &["qs"],
        },
        CommandPage {
            name: "remediate",
            group: "Ask",
            usage: "/remediate [TEST ...]",
            description: "Prepare a test-only remediation task and request approval for the largest-context profile. Does not start a separate agent or edit files.",
            example: "/remediate tests/repl.test.mjs",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "publish",
            group: "Ask",
            usage: "/publish [SUBJECT] [--model MODEL]",
            description: "Print the GitHub App SDK command and metadata for a separate, reviewed publication. Does not publish.",
            example: "/publish feat: add status --model GPT-6.1-Sol",
            flags: &["--model MODEL: declare the actual model for the printed command"],
            aliases: &[],
        },
        CommandPage {
            name: "review",
            group: "Ask",
            usage: "/review [--again|--compliance|--pr|--draft-pr]",
            description: "Inspect the saved reviewer verdict and consumer-repo compliance, or request a reviewed fork PR.",
            example: "/review --compliance",
            flags: &[
                "--again: require a saved TASK.md and show the existing report; does not run a reviewer",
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
            usage: "/fleet [list|use ID|hardware ID SKU|default ID|remove ID|probe ID [--set-model MODEL]|add FLAGS|discover [--save]]",
            description: "List profiles offline. Switching sources, contacting endpoints and writing private fleet settings require fresh approval.",
            example: "/fleet use spark-4",
            flags: &[
                "--set-model MODEL: explicitly save a listed model to private config",
                "--id, --base-url, --model, --context, --concurrency, --hardware, --task-class: existing fleet add flags",
                "hardware ID SKU: save a declared hardware label; use /settings propose hardware ID:SKU for review",
                "discover: probe loopback and ROSTER_DISCOVER_HOSTS; --save adds discovered profiles without changing the default",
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
            usage: "/waves",
            description: "List wave-labelled drafts from the active PLAN.md. This command does not open issues.",
            example: "/waves",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "board",
            group: "Board",
            usage: "/board [N|list N|add N TITLE --body BODY|move N ISSUE STATUS|run N [--pr|--draft-pr|--review-before-post|--merge]]",
            description: "Inspect a GitHub Project v2 Kanban board, manage cards, or run pending issues. Local verification leaves cards In Progress without publication.",
            example: "/board list 6",
            flags: &[
                "list N: list Project v2 Kanban board #N columns and cards",
                "add N TITLE --body BODY: create a GitHub issue and add it to Project #N",
                "move N ISSUE STATUS: move issue #ISSUE on Project #N to Todo, In Progress, or Done",
                "run N: run pending cards; --review-before-post retains worktrees, --pr or --draft-pr requests a fork PR, --merge requires a PR",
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
            description: "Show redacted private config or its path. Set effort/context budget or explicit OpenShell fields; sensitive OpenShell changes ask for approval. Endpoints, PEM paths and policy are refused.",
            example: "/config set context.budget 12000",
            flags: &[],
            aliases: &[],
        },
        CommandPage {
            name: "settings",
            group: "Settings",
            usage: "/settings [status|list [GROUP|KEY]|path|explain KEY|set KEY VALUE|propose KEY VALUE|assist REQUEST] [--json]",
            description: "Show effective settings or ask the current model for one reviewed change. Use assist without a request for offline setup guidance. Proposals need a fresh approval, even with saved rules.",
            example: "/settings status",
            flags: &[
                "list [GROUP|KEY]: offline setup routes without values, e.g. /settings list fleet",
                "explain KEY: safe grouped keys and aliases such as llm.model, seat.context_chars and openshell.enabled",
                "propose KEY VALUE: profile, hardware ID:SKU, fleet limits ID:N, model, effort, context.budget, execution limits, start, display or openshell.enabled",
                "assist REQUEST: send a nonsecret settings request, not the project or conversation; never paste credentials",
                "--json: machine-readable status, list or explain output; protected keys are refused by explain",
            ],
            aliases: &[],
        },
        CommandPage {
            name: "vault",
            group: "Settings",
            usage: "/vault [list]|status|get NAME|set NAME|secure",
            description: "Inspect storage and passkey state without reading secret values. Set uses hidden input; secure moves the master key to the native OS credential store.",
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
        .filter(|name| name.starts_with(&line[1..]))
        .map(|name| format!("/{name}"))
        .collect::<Vec<_>>();
    matches.sort();
    (matches, line.to_owned())
}

pub fn format_help(target: &str) -> Option<String> {
    let trimmed = target.trim();
    let selected = trimmed.strip_prefix('/').unwrap_or(trimmed).to_lowercase();
    let command = commands()
        .iter()
        .find(|entry| entry.name == selected || entry.aliases.contains(&selected.as_str()));
    let group = (!trimmed.starts_with('/')
        && (command.is_none() || trimmed.chars().any(char::is_uppercase)))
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
