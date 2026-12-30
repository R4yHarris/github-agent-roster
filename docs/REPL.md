# Interactive Roster shell

Run `roster` with no arguments in an interactive terminal
after [installing it](INSTALL.md). Use `roster -i "TEXT"` to start with an
Ask, `roster -p "TEXT"` for one local result, or `roster -p -` to read up to
4 MiB of UTF-8 from a pipe. The [operator guide](CLI_UX.md) covers local
copies, approval and recovery. The interactive screen has three regions.

The **banner** prints once at startup: the product and its version, then
`native OS-ARCH · SHELL · WORKTREE · BRANCH`, then `endpoint STATE · MODEL · HOST`,
then `contracts VERSION · update STATE · warnings COUNT`. The version comes from
Git describe, falling back to the Cargo package version. A configured `base_url` prints
`endpoint configured`; it does not prove reachability. The banner reuses
the active session's branch, shows `-` for missing facts and reports
contracts warnings. Startup compares the installed revision to cached
`origin/main` without network probes. `/update --check` refreshes the cache.
Use `/doctor warm` or `/update --check` for an explicit check. Startup reads
the cached `origin/main` ref without fetching and warns when it is ahead of
the installed revision.
On a TTY, startup clears only the visible primary screen and places Roster at
row 1; it never erases terminal scrollback. Exit clears the Roster viewport
and restores the shell. `ROSTER_ALT_SCREEN=1` explicitly opts into the alternate
screen and disables terminal-generated arrow scrolling.

The **transcript** scrolls above the rail. `/verbosity normal` shows phases,
waits and verdicts; `quiet` suppresses narration and `verbose` adds tool
and streaming details. Decisions and errors remain visible. Repeated
identical tool calls collapse into one counted line such as `read README.md · 2`,
and the seat waiting line is rewritten in place rather than repeated. While a seat
streams, its model text grows on a single line that is rewritten in place, never
one line per token. Repeated full-buffer paints are idempotent, so a producer
cannot duplicate the beginning of a sentence in the middle of the line; any
other printed line ends it, so the next delta starts a fresh line. Model
prompts and file bodies are never printed, and the streamed text never reaches
the run log, the debug log or a commit trailer.
During a shell Ask, `Step` describes the current model decision. `Action`
identifies a tool operation under that step, not a new decision or proof
of success. `Result` reports a project check's exit status or inability to
finish. For example:

```text
Step 2: Planning only: reviewing the directory listing to choose files to inspect
Action: Reading file D:\example\README.md
Step 3: Planning only: checking the file against the Ask to propose changes and tests
```

While waiting for the model, the shell repeats the phase at 10,
20 and 30 seconds, then every 30 seconds;
`/status`, `/steer` and `/stop` remain available. Planning-only Asks may read
repository evidence and propose a first bounded slice, but cannot start code
delivery or publication. A completed planning-only response is not a claim
that a plan file was written; an actual artifact is named only when written.

The **rail** is pinned between two bright-cyan rules directly above the
bright-cyan `roster> ` prompt, for example
`#108 draft │ deepseek-v4.1-flash l │ - / 1.0m │ 7m26s`. It carries the issue
and phase, the configured model id with its effort letter, the context counts
and elapsed time; an idle session shows `idle` and `-`. Unknown usage prints
`- / 1.0m` with no bar; a real count prints used, max, a ten-cell bar and the
percent, such as `12.4k/1.0m [----------] 1%`. The bar fills a cell only once
the percent rounds to ten or more, so a 1% prompt keeps an empty bar and the
percent carries the signal. The bar and percent are green under 50%, yellow to
80%, orange to 95% and red at or above 95%. The used figure is
`usage.prompt_tokens` from the server for the last call, so a later call
replaces it rather than adding to it, and the denominator is `max_model_len`
from `GET /v1/models` when the endpoint reports it and the configured
`llm.context_max` when it does not. Completion tokens, session input and output
totals and cached prompt tokens stay off the rail and appear in `/usage`.
Token counts are never estimated from character length, and a zero-price local
endpoint prints no cost rather than `$0.00`. A failed seat turns the
first field red and replaces elapsed with the finish reason, and `/debug on`
adds a trailing `*`. The endpoint, the branch and the word `debug` stay off the
rail. At 76 columns or more the rail carries the full context field; from 52 to
75 columns it keeps the percent without the bar; below 52 columns it drops the
context field, then the model, keeping the issue and elapsed fields. Values are
white, waiting and warnings are bright yellow, failures bright red and passes
bright green; no other colours, dim text or emoji are used. The rail repaints on
seat, tool and test events without a keypress, and redraws preserve Ctrl+C,
history keys and Tab. The native line editor reads idle commands. While a
model run is active, a separate input reader accepts live controls without
echoing partial lines. It stops before an approval menu takes over the
terminal. The next prompt uses the current terminal width.
`/statusbar off` removes both rules and the rail for this
process and leaves the plain prompt.

Seat events reach the screen through one synchronous sink shared by the runtime
loop, the tool runner and the shell. Only six kinds of event may touch the
screen: a phase (`plan`, `draft`, `test`, `review`) with the issue number, a
tool with its name and target, a content delta appended to the growing model
line, a wait rewritten in place with elapsed seconds, a verdict with pass or
fail, the finish reason and the files written or
`no write`, and usage. The plan, draft, test and review seats call the adapter
with `stream: true`, so deltas and the usage event arrive during the turn
instead of when the HTTP call returns; a seat never executes a tool from a
partial argument, and a stream that fails before the usage chunk fails the seat
with the stream error. The chat adapter emits one usage event when a call ends,
built from the server `usage` object: a streaming request sets
`stream_options.include_usage` so vLLM sends the final usage chunk, and a
non-streaming body carries the same object. Usage updates the rail bar and
`/usage` only; it never prints a transcript line and never reaches the durable
run log, the debug log rows or a commit trailer. Unknown usage leaves the bar
empty and shows `-` rather than an estimate from character length. Repeated
tool events coalesce
within 200 ms and the rail ticks at most once a second, so painting never waits
on the network. `/debug on` adds one `thinking … │ max_tokens …` line under the
rail, never inside the prompt body.
`--help` and empty arguments with non-TTY stdin print usage and exit 0.
Use `roster -p -` for a piped prompt. Empty input to `roster shell` without
an interactive terminal is an error.
The rail returns to `idle` when a completed operation leaves no pending
decision. A pending permission, secret or clarification shows `waiting`;
a ready plan awaiting confirmation shows `plan`. The prompt is still available
for a new Ask or steering when the prior operation has completed.

## Native shell structure

The [public shell module](../rust/shell.rs) keeps the library's import paths
stable. The [REPL](../rust/shell/repl.rs) owns one
[session](../rust/shell/session.rs) and the active run's input and cancellation.
[Dispatch](../rust/shell/dispatch.rs) prepares input once. The same parsed
intent decides whether a line starts work and which handler receives it, so
even a pasted or translated status query leaves the queue alone.

Add commands to the [catalog](../rust/shell/commands/catalog.rs) for help,
aliases and completion, then route the typed verb to its
[command family](../rust/shell/commands/mod.rs). Keep terminal input,
[permissions](../rust/shell/permissions.rs), [workspace operations](../rust/shell/workspace),
[model turns](../rust/shell/agent) and [local delivery](../rust/shell/delivery.rs)
in their respective modules. [Onboarding](../rust/onboard.rs) and
[updates](../rust/update.rs) also run independently of the shell.

The complete permission UX and command grammar are in
[PERMISSIONS.md](PERMISSIONS.md); its research and feature matrix are in
[HARNESS_COMPARISON.md](HARNESS_COMPARISON.md).
GitHub App identity, passkey verification and OS-backed vault migration are
documented in [IDENTITY.md](IDENTITY.md).

## Local workspace and OS permissions

Roster can perform local filesystem and Git setup without a coding seat:

```text
/fs read notes.txt
/fs create notes.txt "initial text"
/fs write notes.txt "replacement"
/fs edit notes.txt "old" "new"
/fs delete notes.txt
/fs mkdir work
/fs copy source-directory destination
/fs move source destination
/git init [PATH]
/git status [PATH]
/git worktree add rust-migration [--branch feat/rust-migration]
/sudo whoami
```

Natural asks such as `copy the repos/Barberlytics repository to D:\ and then
git init it and facilitate a worktree and branch for the next ask` are
recognized locally, including WSL UNC paths and exact repository casing. A
copy may start from a directory without `.git`; a linked worktree cannot be
copied as a standalone repository. Local Git setup never pushes or publishes.
If a worktree needs a first commit, Roster creates an empty baseline commit
using a command-scoped `Roster Local` identity; it never stages existing files.
The phrase `for the next ask` does not execute that future implementation.
If a default worktree destination already exists but is unregistered, Roster
preserves it and chooses the next numbered path, reporting both paths. A
retry of the same copy + Git setup verifies a matching destination before
resuming; a differing destination is never overwritten.
Fresh setup copies omit source `.git/worktrees` registrations. On retry, a
stale registration is quarantined only when it is byte-identical to the source
registration and unlocked; it moves under the destination's
`.git/roster-quarantine/worktrees/`. Changed, locked or unproven registrations
are refused. The source worktree and its Git metadata are never modified.

Mutations require a terminal approval. The menu defaults to **Deny**; use
Up/Down and Enter, or press `1` Deny, `2` Allow once, `3` Allow for this
session, or `4` Allow permanently when available. Once is not stored.
Session grants are recorded for this process; permanent grants are private,
machine-scoped and revocable. `/permissions list` shows IDs and scopes;
`/permissions revoke ID` and `/permissions clear session|permanent|all`
remove grants. Exact action identities include paths and, for shell commands,
the working directory; file mutations use the operation and path, not contents.
Unsafe shell commands and project deletion cannot be
permanently approved. `--elevated` on `/fs` or `/git`
requests native elevation in addition to Roster approval: Windows UAC or
Linux/macOS `sudo`. `/sudo COMMAND [ARGS]` requests the same for an explicit
command. Elevation never bypasses protected files, policy, workflows, vendor
contracts, Git publishing, or broad destructive roots. Windows may show a
separate elevated console; the parent reports the exit status. Roster does not
store passwords, approve itself, or retry with human credentials.
Generic `/sudo` accepts direct OS executables and arguments, not shell/script
interpreters or disk-destructive tools; use `/fs` for guarded file actions.

Use `/permissions allow|ask|deny Kind(pattern) [--scope session|project|machine]`
for typed rules and `/permissions test ACTION TARGET [--json]` to inspect
without executing. `/directory add PATH [--read-only|--write]` grants bounded
external access; write implies read, and neither grants shell/elevation.
`/permissions mode prompt|read-only|accept-edits` is process-only. `/exec`
shares the `!` approval gate. Managed hard denies stay immutable.

File copies preserve bytes and verify them; cross-device moves verify the copy
before removing the source. Deleting directories requires `--recursive` and
refuses repository roots and protected descendants. File edits are bounded,
require a unique old value, and refuse hard links and symlinks.

## Directory-scoped local asks

An explicit output destination can bound a slice without human-authored
filenames (FEATURE_SPEC §5.3, §5.4, §5.5, §5.7). With a configured model, paste
this exact ordinary prompt at `roster> `, or prefix it with `/ask `:

```text
Write me a one page design of a simple marketing web page for a Security and Risk Analaysis consulting business and setup instructions for obtaining a web page and serving the web page to market the business. Output it in a new "new-design" directory
```

The sequential planner chooses concrete paths, such as `new-design/DESIGN.md`
and `new-design/SETUP.md`, inside the granted directory. It preserves the human
Ask, including spelling, and declares new files. The shell trims whitespace
at command boundaries.
TASK, recipe, estimate, paths
and acceptance checks validate before coder; the read-only reviewer then checks
the written documents. The local output lives under
`<repository>/.worktrees/local-<id>/new-design/`, next to that run's `TASK.md`,
`RESULT.md` and `REVIEW.md`. After verification the shell can also copy
named outputs into a consumer checkout. Check `Worktree:` and `Wrote file:`
for the actual paths. Local Asks do not create issues or publish changes.

The directory must be relative and unprotected: no absolute paths, traversal,
dot directories, Git metadata, vendor, secrets, policy, workflows or symlinks.
The planner must name individual files; wildcards and outside paths fail before
coding, and coder cannot expand this authority. An explicit human file allowlist
takes precedence and keeps its existing semantics. Merely mentioning a
directory is not permission; unbounded asks
still clarify, and features/initiatives remain planning-only. Design/setup
instructions authorize Markdown documents, not executable artifacts, purchases, account creation, live
network access, deployment or production action. Markdown-only output is
checked by reading it. Planner checks must describe document contents, not
successful installation, deployment, publication, network, purchase or account
actions; executable/non-Markdown output and action-success checks are rejected
before coder. Other directory implementation asks can still plan concrete code
files and their usual tests. Document/design/setup intent is detected from the
requested artifacts, not a short list of opening verbs; it fails closed unless
the human explicitly requests an implementation artifact.
Without a configured endpoint the stub does not implement or claim delivery.

| Command | Behavior |
| --- | --- |
| `TEXT` (no slash) | Classify a direct local ask without `gh` or issue creation. In a local Git worktree, slices print the task summary and run planner/coder/reviewer to RESULT.md and REVIEW.md; features and initiatives write PLAN.md and stop. |
| `/ask [TEXT\|--last\|--turns\|--turn N\|--reuse [N] [--steer]]` | Submit a local Ask rather than issue intake. Inspect the last or retained Asks with optional `--json`; reuse copies one to the queue or steering without execution. Idle controls preserve pending plans and clarification. CLI `roster ask` keeps its issue/draft behavior except for recognized local copies. |
| `/copyrepo SOURCE DESTINATION` | Show the local copy scope and the four-choice approval menu. Quote paths containing spaces. |
| `/permissions [status\|rules\|list\|dirs\|sandbox\|mode MODE\|allow RULE\|ask RULE\|deny RULE\|test ACTION TARGET [--json]\|remove ID\|revoke ID\|clear SCOPE\|reset]` | Inspect typed policy and exact grants, evaluate without execution, or revoke scopes. Operator approval is not OS or GitHub authorization. |
| `/directory [list\|add PATH [--read-only\|--write] [--scope session\|project\|machine]\|remove PATH\|ID]` | Grant bounded external read or read/write access. `/add-dir` is an alias. |
| `/exec COMMAND [ARGS]` | Discoverable alias for `!COMMAND`; it uses the same permission gate. |
| `/verbosity [quiet\|normal\|verbose]` | Inspect or change session narration. |
| `/queue [TEXT\|list [--brief\|--json]\|show N\|edit N TEXT\|duplicate N\|recall N\|steer N\|next N\|move FROM TO\|drop N\|clear\|pause\|resume\|run]` | Manage the 16-entry session queue. `/qs` is an alias. `next` promotes, `run` starts only the head even when paused, `recall` prefills without executing, and `steer` moves an entry to guidance. List, show, pause and resume work live. `list --brief` shows readiness, next Ask preview and last outcome. |
| `/plan TEXT` or `/plan --edit` | Preview a local Ask or revise a pending slice. Enter at `plan>` previews the revision; Enter at `roster>` accepts a ready slice. `/stop` keeps the private draft without running it. Features and initiatives remain plans. |
| `/model [ID\|clear] [--save]` | Show the session model and host, or change only this process. `--save` explicitly writes the private model setting; `clear` lets the next run route. |
| `/effort [l\|m\|h\|x\|none\|status]` | Show or select session effort without writing config; docs still cap at high and their truncation retry drops reasoning. |
| `/provider` | Show the selected profile name and host, never a key. |
| `/fleet` or `/fleet list` | List profile IDs, hosts, models, context capacities, declared hardware and concurrency offline. No endpoint paths or catalog notes. |
| `/fleet use ID` | Review and pin an endpoint/model/context for this session only. This disables automatic routing and does not write the saved default. |
| `/fleet hardware ID SKU` | Review a private hardware declaration without changing the endpoint. Reselect the profile to refresh the active session. |
| `/fleet probe ID [--set-model MODEL]` | Approve a GET of `/v1/models` to list IDs and reported context. Explicit `--set-model MODEL` updates the profile and any matching default. |
| `/fleet add FLAGS` | Supply `--id NAME --base-url URL --model ID` and, if the endpoint does not report capacity, `--context N`. An unbound new endpoint is probed without credentials. |
| `/fleet default ID` or `/fleet remove ID` | Review a change to the saved default or remove a nondefault profile. Each fleet change or probe requires a fresh decision. |
| `/run` or `/run N` | Run a saved local Ask or read open issue `N` with `gh` and run it locally. Use `/run N --review-before-post` to keep results in the worktree for inspection. |
| `/retry` | Rerun the saved Ask, or resubmit the most recent Ask text when no draft exists. This is not a resume operation. |
| `/stop` | Request cancellation of the active seat and wait for cleanup, or cancel a pending plan handoff. |
| `/steer [TEXT\|list [--json]\|show N\|edit N TEXT\|queue N\|drop N\|clear]` | Queue scoped guidance for the next shell model decision or coder turn. Does not interrupt an in-flight model response or change TASK or Allowed Files. `list`, `show` and `clear` work live; edit/drop and moving a note to the queue require idle input. |
| `/status [N] [--offline]` | With no number, show cached issue, branch, seat, state, model, host, effort, last finish reason, last test name, review, queue readiness and last attempt. Current and previously run issue snapshots use no model/GitHub request. An uncached explicit issue uses the existing status reader; `--offline` prohibits GitHub. |
| `/todos [--json]` | Inspect the last observed coder acceptance checks during or after work. Shows done/total and numbered, redacted checks, not the Ask queue or a review verdict. Returns `{"checklist":null}` when no checklist is tracked. |
| `/session [status\|list\|show ID\|resume ID] [--json]` | Inspect the current session, list or show saved sessions, or restore conversation/workspace context without restarting a process or seat. Use a displayed number, unique 8+ hexadecimal ID prefix or `latest`. `/history` remains separate persisted command history. |
| `/sessions [--json]` | List up to 20 saved shell sessions, newest first. Interactive startup shows up to eight and treats an empty list as valid. |
| `/agents [status\|tree\|list\|show N] [--json]` | Read the native sequential topology, active seat, queue/steering counts, queue readiness/outcome and observed child issue waves. `list` discovers registered child worktrees; `show N` inspects one. `/processes` is an alias. No OS PID list, spawn or resume is started. |
| `/tools [--json]` | List the native tools a model may call, each with its access class, whether a planning-only Ask may use it and its permission gate, then the fixed boundaries (deny rules win; no settings, permission, identity, vault, policy, workflow or publication changes). Calls no model and grants nothing. |
| `/history [search QUERY]` | Show the last 20 stored safe commands, or the newest 20 safe matches for a bounded query. |
| `/resume` or `/resume N` or `/resume session ID` | List local issue runs, attach to an existing `.worktrees/issue-N` for inspection, or restore a saved shell session. Does not start a seat or restore files. |
| `/worktrees` | List registered issue worktree path, branch, last known seat and Git dirty/clean state. Duplicate issue branch registration is refused; missing seat evidence stays `-`. Creation initializes contracts recursively before tests. |
| `/batch` | Refuse with `One seat at a time. Worktrees are isolated.`; no parallel seat or second board is started. |
| `/recap` | Print one human metadata line with TASK outcome/files, last test exit, review and finish reason. Never print RESULT completion text. |
| `/btw QUESTION` | Ask the configured model one read-only question about current task metadata. It offers no tools, refuses tool requests, and prints only the answer; no task, memory, measured-seat state or publication body is changed. It can answer alongside a running seat without steering it. Truncation fails rather than making a second request. |
| `/context` | Show this process's last response-backed seat: provider, actual model, actual request effort, input/output counts, declared context capacity, finish reason, character pack budget and whether prior feedback was included. Missing counts are `-`; no body or environment usage is substituted. Side questions do not replace the measured seat. |
| `/usage` | Print one read-only panel for the current session: full model, endpoint, prompt tokens, the cached share of those prompt tokens, completion tokens, context max, effort, finish reason, tool calls, elapsed time, whether thinking was disabled and the outbound completion cap. Unknown values are `-`, and a zero-price endpoint prints no cost rather than `$0.00`. |
| `/map` | Write ignored `.roster/map.md` with TASK-named paths and the top two directory levels, capped at 80 filename-only lines (no file bodies). Protected/private paths and symlinks are omitted. Non-docs difficulty4+ coders may load/read it; low difficulty and all docs tasks cannot. It grants no extra product path permissions and coder writes are always refused. |
| `/checkpoints` | List the current task's pre-write checkpoint number, coder seat, short status and time. |
| `/rewind N` or `/undo` | Restore requests are blocked until native prepare/confirm approval is available. Use `/checkpoints` to inspect records. |
| `/statusbar on\|off` | Toggle the pinned rail and its two rules; the default is on and the setting is process-local. The plain-text prompt remains available while the rail is off. |
| `/notify [status\|attention\|all\|off\|test] [--json]` | Set the process-only attention alert. After a work line that fails, blocks or waits for a permission, secret or clarification, write one BEL to an interactive terminal; `all` also rings after a successful run of 15 s or more. Silent for quick successes, read-only commands, cancellations, pipes and `roster -p`. `ROSTER_NOTIFY=off\|attention\|all` sets the start value; `test` rings once on demand. |
| `/why [--json]` | When idle, explain the last non-successful outcome of this session with a category, redacted cause and evidence, and numbered next steps that name real commands. The record is process-only, bounded and never saved; no model, network or file write is involved. After a failed interactive line the shell prints one dim `Run /why for the cause and next steps.` hint. |
| `/log N` | Tail up to 50 safe metadata lines from each local `.roster/runs/roster-N-*.log`, without network or seat execution. |
| `/debug on` or `/debug off` or `/debug status` | Enable, stop or show testing metadata logging for this process only; never write config or change environment variables. |
| `/log debug` | Tail up to 50 validated JSONL events from this process's most recent debug file. Fail closed while debug is off; reenable explicitly before reading. |
| `/issues` | Print up to 100 current-repository open issue numbers and titles only, with a notice at the retrieval limit. Never print bodies. |
| `/waves` | Show the child drafts in the active worktree's `PLAN.md`. The native handler does not create issues. |
| `/board [N]` or `/board run N` | Inspect GitHub Projects or run pending cards sequentially. A local result leaves the issue open and the verified card In Progress. |
| `/issue N` | Print cached title, state, branch and PR URL. Reuse cached metadata from runs/listings/status; use GitHub only when that issue is missing from cache. Unknown cached PR state stays unknown. |
| `/diff` | Run filename-only Git diff in the current issue worktree; print tracked changed names, never file bodies. |
| `/eval TARGET accept\|reject\|rework --minutes N --difficulty 1-5 "TEXT"` | Invoke the existing human-only evaluation writer with actual minutes, difficulty and feedback. The compact spelling records `again: n`; legacy positional difficulty/again and `--comment` remain supported. Agent seats cannot invoke the writer. |
| `/publish [SUBJECT] [--model MODEL]` | Print a GitHub App publication command and metadata. No publication takes place. |
| `/review [--compliance]` | Inspect repository contribution requirements and the saved `REVIEW.md`, if present. `--again` requires `TASK.md` but does not run another reviewer. |
| `/stats [REF]` | Summarize contracts and local AI-Run records, optionally at a Git ref. |
| `/recommend [feat\|fix\|docs\|test] [--difficulty 1-5]` | Read a route without changing any model/default. With no args use the last task class/difficulty, otherwise default to feat/difficulty2. Print its evals/prior reason or insufficient data. |
| `/doctor` | Check private settings, selected tools and the contracts dependency offline. |
| `/doctor warm` | Run the existing read-only models warm probe using the session endpoint; print only host and status. Ctrl+C cancels it. |
| `/doctor copilot [FLAGS]` | Run offline Copilot worker readiness diagnostics (`--opt-in`, `--runtime PATH`, `--model ID`). |
| `/doctor openshell [FLAGS]` | Run offline NVIDIA OpenShell sandbox, policy, and inference provider readiness diagnostics (`--opt-in`, `--runtime PATH`, `--gateway URL`, `--policy PATH`, `--provider ID`). |
| `/config` or `/config path` | Show validated private config with secret material and PEM paths redacted, or only its resolved path. An absent private file is explicitly identified before showing installed defaults. |
| `/config set KEY VALUE` | Save effort, positive context budget (character budget, not model token capacity), or explicit OpenShell fields. Sensitive OpenShell changes ask for approval. Debug/statusbar changes are process-only. Endpoint keys, model selection, PEM paths, secrets and policy are refused; use dedicated model/fleet commands for their deliberate actions. |
| `/settings [status\|path\|explain KEY\|set KEY VALUE] [--json]` | Show effective session settings. `explain` reports value, type, scope, setter and permission without mutation. Sensitive OpenShell changes ask for approval. |
| `/settings list [GROUP\|KEY] [--json]` | Find every native config and fleet field's setup route without loading or revealing its value. Try `/settings list seat` or `/settings list fleet.concurrency`. |
| `/settings assist [REQUEST]` | Show offline guidance, or ask the current model for a single change or help topic. No projects, prior turns or tools are supplied. |
| `/settings propose KEY VALUE` | Preview one typed change, including model, fleet profile, hardware declaration or runtime limits. Requires a fresh terminal decision. [Supported settings and scopes](NEXT_GENERATION_CLI.md#settings-and-modelhardware-sources). |
| `/passkey status\|verify\|forget` | Inspect policy, verify for this session or clear verification without deleting grants. |
| `/vault status` | Inspect key storage, entry count and verification policy without displaying secret values. |
| `/vault` or `/vault list` | List vault entry names, never values. |
| `/vault get NAME` | Check whether an entry exists without revealing its value; use piped `roster vault get NAME` to retrieve it. |
| `/vault set NAME` | Read the next line without terminal echo or history, then store it in the file vault. `/cancel` abandons the hidden entry. |
| `/auth status` | Inspect App readiness, the active credential source, passkey and vault storage, not policy grants. Never paste a token on the command line. |
| `/update [--check]` | Compare the installation checkout with `origin/main` or rebuild and replace the installed executable. See [update recovery](INSTALL.md#update-and-recovery). |
| `/help` or `/` | Show the six command groups: Session, Ask, Model, Board, Human, Settings. |
| `/help GROUP` | List one group's commands, for example `/help Session` or `/help Board`. |
| `/help COMMAND` | Show usage, aliases, flags and one example, for example `/help run`. Lowercase command names win; `/help Model` selects the Model group. |
| `/quit` or `/q` or `exit` | Exit with status 0. Ctrl+C cancels an active run; a second interrupt or idle Ctrl+C exits with status 130. |

Interactive startup lists up to eight saved shell sessions. An empty list is
valid and prints `No saved sessions. Start with an Ask or /help.` Otherwise
use `/session show 1` to inspect the first Ask and its full workspace path,
then `/session resume 1` (or `/resume session 1`) to restore context.
The numbers refer to the last printed list, even if another terminal saves
work. `/sessions` or `/session list` refreshes up to 20 rows. JSON inspection
does not renumber them. Use `latest` for the most recently saved record.
`--json` is supported for status, list and show, not resume. Saved sessions
do not restore permissions, queued Asks or running seats. `/agents tree`
shows saved child observations, not proof that those processes are running.

## Keys and history

While a seat or shell model is active, plain text and `/steer TEXT` are **guidance**
(16 pending notes, 2048 bytes each). `/queue TEXT`, `/qs TEXT` or `q: TEXT`
are **separate Asks** (16 pending, 4096 bytes each). The live input prompt is
`steer>`; after `/stop`, wait for cleanup and `roster>` before entering a new Ask.
Inspect counts with
`/status` and measurements with `/usage`. Live `/agents tree` and
`/processes --json` include phase, step, elapsed time, worktree source and
observed child waves. While no native seat is active, live `/status` and
`/agents tree` label the work `shell orchestrator`. `/steer list [--json]`
shows pending notes without consuming them. `/agents list` and `/agents show N`
require idle input. Manage queue order while idle.

Use `/todos` at either prompt to see what the coder still needs to do.
`pending` means open, `in progress` means active, `done` counts toward the
rail total, and `blocked` still needs resolution. With evidence tracking, an
edit can invalidate a previous result and lower the count. Check `/status`
for the independent review outcome. The snapshot clears on new work and
when selecting another issue or saved session. Planning, a stub, or a
single-file run without `seat.evidence_workspace` may have no checklist.

After successful work, ready Asks run in order. Pauses, errors, pending
decisions, clarification and secret input stop automatic draining. Inspecting
status does not start a queued task. Use Enter to start a ready Ask or
`/queue run` to deliberately start one. These are session controls, not
a durable task board. Aborted requests never supply estimated token counts.

`/queue run` starts only FIFO head, even when paused, without unpausing.
Pending plan, clarification, permission or secret and failed, blocked or
cancelled prior work preserve the head. `/queue resume` only unpauses; it
does not clear a failure. `/status`, `/queue list [--json]` and `/agents`
report readiness and the last attempt without consuming a decision. The
terminal permission or secret prompt still owns input until resolved. The
selected entry is removed when execution starts; failure or denial stops
draining and does not requeue it. Resolve or use `/retry` deliberately;
uncertain mutations are not automatically repeated.

`/settings explain KEY [--json]` is a bounded read-only schema for safe keys
and aliases such as `llm.model`, `seat.context_chars`, `openshell.enabled`,
`queue.count` and `queue.paused`. It reports the effective value, type, scope,
dedicated setter and permission requirement. Missing optional OpenShell values
are `-` in text and `null` in JSON; PEM paths and credential-bearing URLs are
masked. Unknown or protected keys are refused without echoing the input.
Ordinary model tools can inspect known safe keys but cannot request changes.
Use `/settings assist REQUEST` to enable one proposal. Policy, workflows,
vendor sources, secrets and publication are outside proposal authority.

`!command`, `/copyrepo` and external output writes require an explicit decision.
Exact safe shell commands and local workspace actions can be recorded for a
session or permanently when offered; external model actions are session-only.
Project deletion, board changes and most checks may be recorded for the
session only. `cargo_test` can be approved permanently for the exact project.
The menu defaults to denial and waits without timing out. Queued input,
bracketed paste and redirected stdin cannot grant approval. An approval
does not grant OS privileges or override repository policy.

`/ask --last` prints the last submitted Ask in this shell session, including
bare Asks, `/ask`, plans and clarification resumes that ended early. Separate
`/question`, `/btw`, queue additions and explicit workspace commands do not
replace it. `--json` emits `{"text":"..."}` or `{"text":null}`; known secrets
are redacted without changing the stored Ask. `/ask --reuse` appends an exact
copy to the 16-entry queue without running it, changing pause state or
answering clarification. The queue's 4096-byte and secret checks apply.
`/ask --turns` lists retained positions from this or a resumed session;
`/ask --turn N` shows the selected Ask. Use `/ask --reuse N --steer` for a
steering note instead. Redacted or truncated Asks cannot be replayed.
During work only `/ask --last [--json]` is available, and only after this run
records an Ask of at most 16,384 bytes. Otherwise wait for idle inspection;
the live reader never substitutes a previous run's Ask.

`/agents list [--json]` (also `/processes list`) shows up to 32 linked issue
worktrees by issue number, excluding attempts and the primary checkout.
It reports Git locks and prunable registrations, not running processes.
`/agents show N [--json]` (also `/processes show N`) inspects an existing
registered `agents/N` or `issue-N` linked worktree without resuming it. It
reports Git registration/lock/dirty state, known artifact names, bounded log
metadata and matching session observations; raw log details stay hidden.
Missing, prunable, foreign or mismatched worktrees fail explicitly. This is
idle-only local observation, not worker liveness, verification or publication.

Before each configured coder write in a Git worktree, the harness snapshots
task-allowed products (including explicitly granted failing-test repair scope)
into a Git tree and a `refs/roster/checkpoints/<task>/<n>` ref. It uses neither
stash nor human-authored commits and does not change the main index or HEAD.
Ignored, protected metadata lives under `.roster/checkpoints/<issue>/<n>`.
Secrets, managed artifacts, symlinks and hard links are not captured as products.
An actual non-skipped passing test run plus a passing coder excellence gate
also records a `verified` product checkpoint. This is not reviewer or human
acceptance. Product bytes must match the checked snapshot. Docs-only/skipped
checks do not fabricate green evidence.

`/resume N --green`, `/rewind N` and `/undo` cannot yet restore snapshots.
The native shell refuses the operation rather than guessing that a branch
is unpublished. Listing a checkpoint is not authority to apply it.

Standalone filesystem-only seat fixtures have no Git checkpoint capability;
that unavailable capability is reported without a user-facing Git-failure line.

`/plan TEXT` may save the Ask and private `TASK.md` and `RECIPE.yml` drafts,
or a `PLAN.md` for larger work. Application writes, including direct report
and inventory output, wait for acceptance of a bounded slice. Press Enter
to continue or `/stop` to abandon execution. `/run`, `/retry` and
`/queue run` cannot accept the pending plan. `/run N --plan` and
`/run N --confirm` are rejected **before** issue lookup or execution.

When a slice says `Plan ready`, use `/plan --edit` to bring its Ask back
into the multiline editor. The `plan>` prompt accepts text, not commands.
Use Ctrl+J for a new line. Enter requests a **new preview**, not execution.
Review the outcome, files and checks before pressing Enter at `roster>`.
To cancel, clear the text with Ctrl+C and press Enter, or replace it with
`/stop`. Neither choice executes the original plan or consumes a queued Ask.
Editing requires an attached terminal and a complete, nonsecret Ask of at
most 4096 UTF-8 bytes. It does not directly modify planner artifacts.

Up/Down recall entered commands without executing them until Enter. History
keeps the last 200 safe lines in ignored `.roster/history`, written atomically
with owner-only permissions. Vault commands and their hidden input, PEM paths,
credential-like values, passwords, and known secret environment values are
excluded from both saved and editor history. Consumer repositories must
ignore `.roster/history` (and its atomic temporary files) before saving history.
History is a protected harness artifact, not a coder-readable source file.
`/history search QUERY` is case-insensitive, bounded to 120 bytes and returns
the newest 20 safe matches without repeating the current search command.

Ctrl+J inserts a newline; Shift/Alt/Ctrl+Enter are accepted when the terminal
emits modifier sequences, and Esc then Enter is another newline fallback.
Shift+Left recalls queued Ask #1 only when the editor is empty. It prefills
the editor, removes the matching queue entry only in an attached terminal, and
does not execute until Enter. Non-TTY recall leaves the queue unchanged.

Tab completes slash commands from the shared registry; a second Tab lists
matches. Ctrl+C aborts the active seat/model request/test process and returns
to the prompt. A second Ctrl+C or Ctrl+C while idle exits with status 130.
Ctrl+D on an empty input, `/quit`, `/q`, and `exit` exit with status 0. A
cancelled task cannot be published as completed work. `/redraw` repaints the
rail without clearing scrollback; `/clear` clears the screen and repaints it.
No extra terminal dependency is used.

Unknown commands print `Unknown command. /help lists commands.` and leave the
prompt open without running a seat. Every registered command has a help page;
the same registry drives Tab completion. Secrets are never
accepted as part of `/vault set NAME` itself. The shell dispatches to existing
library functions in the same Rust process; those libraries may still invoke
Git, GitHub CLI, tests, or the metrics exporter.

## Local delivery and issue input

`/run N` reads an open GitHub issue, saves a private Ask, then runs local
delivery from the current base without fetching a different branch. This
is distinct from `roster run --issue N --runtime builtin`, which uses the
App-authenticated fresh issue workflow. Neither `/run` nor `/retry` promises
to reuse a previous worktree. Inspect preserved edits before retrying.

After a verified default run, the shell copies eligible, explicitly named
files from the worktree into the consumer repository without reformatting
them. Reports can also be copied to the launch directory. Roster's own
application changes stay in the worktree. Inspect the reported paths.
Local verification does not stage, commit, push or close an issue.
`/run N --review-before-post` retains the verified worktree for review
instead of copying results. Explicit fork PR modes are separate operations,
not the default. `/board run N` checks the local origin against each card's
repository before moving it to In Progress.

`Ask kind: clarify | slice | feature | initiative` is determined before seats,
separately from task class and model/difficulty. A README one-liner is a slice;
"build an orchestrator" is an initiative, not a README edit. Features write
2-5 child issue drafts in PLAN.md; initiatives write outcomes, waves, and
issues in PLAN.md only. Waves are issue labels (`wave:N`), not another queue.
The shell does not open child issues or start them just because a plan exists.

An ambiguous local Ask can save a private checkpoint in the project's
`.roster/asks/clarification.json`. After restarting, `/clarify` shows the original
redacted Ask and questions. `/clarify Write a Status note. Output it in a new "notes" directory`
explicitly bounds a follow-up. Replies to a `/plan` in the same session
keep its confirmation step. Successful intake clears the corresponding
checkpoint; `/stop` keeps the draft, not a pending clarification.
`/clarify continue` retries a saved validated reply after a restart; `/clarify cancel`
discards it without running seats or publication. The checkpoint does not
store a plan-only mode. After restarting, submit `/plan TEXT` again if you
need a preview before execution.
The reply supplements rather than overwrites original constraints. CLI equivalents
are `roster ask --pending`, `roster ask --resume "TEXT"`, `roster ask --resume`,
and `roster ask --cancel`; CLI resume submits an issue/offline draft, not a coder run.
This is intake continuity (spec 5.7, 5.8), not another task queue.

For direct model work, automatic project checks and the model's `run_check`
tool use the same [check runner](../rust/shell/agent/checks.rs). Git status
is read-only. Executing consumer code (`node_build`, `node_test`, `pytest`,
`cargo_test`) requires explicit approval and respects `tools.run_test`;
an exact session grant may be recorded.
The runner bounds captured output, redacts it before returning an excerpt
and preserves nonzero exits. A missing tool or a denied check is not a pass.
This feedback is not the independent reviewer verdict.

`/run N` produces one shell line per action event, independently of its final
summary. The tray is the only writer: the run log keeps every technical record
in `.roster/runs/`, and the shell transcript prints the phase, the tool, the
waiting tick and the verdict exactly once each. A phase line is `#108 draft`, a
tool line is `write_file README.md` and collapses on repeat into
`write_file README.md · 2`, a waiting tick rewrites its own row, and a verdict
is one line such as `108 draft · fail · length · no write`. The run log no
longer narrates the same events in sentences, so nothing is printed twice.
These are status projections only: they do not add tools, checks, edits, or work.

Unsupported LLM finish reasons are named in the shell and run log without
printing response bodies. `stop` and `tool_calls` are accepted. A
`tool_calls` response executes its complete tool calls before the coder asks
the model for the next turn; a successful named-file write can close the draft
gate and start checks, while a tool-call failure never opens review. The first
`length` uses one extra model turn. A docs slice logs
`Response truncated. Continuing the same message.`, keeps reasoning disabled
and keeps the same completion cap of at least 8192. Other tasks retain
`Response truncated. Retrying.` at the same cap and ask for split writes. A second
truncation of the same request, or a fourth in one chat, or another unsupported reason fails review with that reason,
preserving any completed README write. This does not consume a test repair.

For any bounded one-file slice, draft offers only `read_file`, `write_file`,
and `run_test`; the named product file must be written before draft can finish.
Its checks run immediately after that write. One failed check returns once to
draft with a bounded, redacted failure summary; a second failure stops with the
check output and never starts review. Multi-file tasks retain up to four test
repair attempts and may include specifically identified failing test files.
An explicit `tests: none` waiver skips checks, not the required product write.
Each repair streams its actual attempt and budget. Excellence and reviewer wait
for green tests; a failed or productless draft never opens review. The first
model-backed review failure of a bounded one-file slice returns once to draft,
then a second review verdict ends the loop. Timeouts and denied paths remain
failures, and initiative plans still stop after PLAN.md.

The existing timestamped technical metadata is appended **only** to the issue repository's
`.roster/runs/roster-N-coder.log`: seat starts, model/endpoint host, HTTP
phase/status/error class, tool names/paths, managed file writes, mode, and elapsed
milliseconds. No prompts, completions, file bodies, keys, or upstream error
messages are logged. `/status N --offline` reads a bounded local tail and shows
the last seat and last complete line; it does not contact GitHub.
Offline status also shows the expected issue branch, last error class, whether
TASK/RECIPE/PLAN/RESULT/REVIEW exist, and the latest matching JSONL model and prompt/
completion counts. Unknown counts stay `-`, never invented zero. `/log N`
reads every matching seat log with a bounded tail. Model/mode/status/elapsed and
managed-write metadata stays log-only; stderr is not a technical transcript.
Explicit `/log` and `/status` diagnostics retain the original technical evidence.

### Opt-in testing log

Debug logging is **off by default**. Start the shell with `roster --debug`, use
the leading flag for a command (`roster --debug run --issue N`), set
`ROSTER_DEBUG=1`, or enter `/debug on`. `/debug off` stops new events even when
the environment originally enabled logging. These choices are process-local,
not a saved config preference.

The first enabled seat event creates
`.roster/logs/debug-<opaque-process-session>.jsonl` in the issue repository.
Disabled logging creates no debug file or logs directory. That directory is
gitignored; consumer repositories must ignore `.roster/logs/` too, otherwise
logging fails explicitly rather than creating a publishable debug file.
It is excluded from task snapshots and publication, and denied to coder tools.

Each line has `time`, `issue` (or null for local asks), `seat`, `phase`,
`tool_name`, `path_class`, `finish_reason`, `test_name`, `exit_code`, `repair`
(`{"n":1,"of":4}` for test repairs), and `elapsed_ms`. Inapplicable fields are
null; elapsed time starts when the process logger is created.
A refused vendor list is `tool-denied` with `path_class: "vendor"`,
not a stored path or error body. `test_name` is the controlled runner label
`node --test`, not copied test-output titles. Finish metadata uses known
reason labels, `redacted`, or `unsupported`; arbitrary provider text is not
copied. Human/technical finish diagnostics retain their existing named reasons.

The file never receives prompts, completions, file or test-output bodies,
token counts, credentials, PEM paths, environment values, model IDs, or
endpoint addresses. Enabling debug adds **no JSON lines to shell output**:
the existing one-line human status remains unchanged. Only an explicit
`/log debug` request with debug enabled displays a validated tail. Tail reading refuses malformed
or extra fields rather than printing untrusted content.

### Local LLM cold starts

DGX Spark / SGLang may need 10-15 minutes for the first `chat.completions`
after more than two hours idle. Local loopback/private-IP endpoints default
to a **20-minute** total HTTP deadline; cloud/public endpoints use **120s**.
Both include response JSON parsing and the bounded 429 retry. The optional
`llm.request_timeout_ms` positive integer overrides either default:

```yaml
llm:
  # Keep the other existing llm fields.
  request_timeout_ms: 1200000
```

The native HTTP transport honors the configured deadline. Injected transports
must honor the provided cancellation signal and deadline themselves. Model
deadlines are separate from the terminal permission menu, which has no timeout.

While an HTTP request is in flight, the technical log still records waiting
every 30s, for example:

```text
2026-10-01T12:00:00.000Z seat planner waiting host=192.168.1.48:8888 elapsed=90s cold-start up to 15m
```

After more than 30s, each waiting event rewrites the transcript waiting row in
place instead of appending a sentence. Timeout prints
`The model did not answer in time. It may still be waking.`
The detailed host/elapsed/retry metadata remains in the technical log and
the actionable error report.

Only seat, host/port, and elapsed time are included in waiting log records: no URL paths, credentials,
prompts, completions, or file bodies. The waiting timer stops on completion,
failure, or timeout. A local timeout says the host may still be warming and
prints the retry command, for example `roster run --issue 92` (shell `/run 92`).
Check the endpoint and preserved worktree before retrying. A timeout is not
evidence that the task passed or that a new run can skip planning.

`roster doctor` remains offline. For an opt-in readiness/warming probe, use
`/doctor warm` in the shell; it GETs the configured `/models` (normally
`/v1/models`) with the same timeout policy and logs `warming` host/status
metadata. It does not write config, Task artifacts, or code. A successful
models probe does not prove model weights are warm; the first chat may still
need the full cold-start wait.

`/model MODEL` and `/effort h` change the in-memory session, not files.
`/model MODEL --save` atomically changes only the private model field, preserving
saved endpoint settings and comments. Session fleet endpoints are not persisted
as a side effect. `/effort` sets an in-memory `llm.effort_override` so a human
choice is not lost to automatic selection. `/effort x` sends max to local DeepSeek-V4.1 and xhigh to cloud
except for docs slices, which cap all choices at high;
`/effort none` disables thinking. Remove the override field in private config
to return to difficulty/model-prior defaults in a later process. The
updated values apply to the next `/run` in this shell. With no selected
endpoint or profile, setting a model alone still leaves the stub active.

Every ask uses difficulty versus the [model capability prior](CAPABILITIES.md):
strong models use low at difficulty1-2, while difficulty4-5 uses high.
This is independent of task class or filenames. Low-difficulty docs slices
retain a `max_tokens` floor of 8192; feature/initiative plans retain 4096.
Every slice denies reads outside TASK.md and its allowed files, including
tests/fixtures and harness sources unless allowed explicitly.
A new `/run` after a failing REVIEW
uses the preceding journaled coder effort raised one supported tier (never
past max/xhigh, or high for docs slices), unless an explicit override exists. The task and minimum
context are unchanged. No retry/model call is scheduled just by selecting
effort, and no `reasoning_content` is persisted in seat memory.
`/model clear` clears the session model. Use `/fleet use ID` for an explicit
profile or `/route status` to inspect natural-language routing. The native
issue command rejects `--auto-model` instead of silently ignoring it.
Running `/model` or `/effort` without a value shows the current setting.
Do not put API key values in the config; it remains ignored by Git.
When [onboarding](ONBOARDING.md) saved a project private config, the shell
loads it. `/model ID --save`, `/fleet default ID` and an explicit probe
`--set-model MODEL` for the default can change the saved model. Plain
model/effort selection and `/fleet use ID` never write that file.
With routing off, local delivery keeps the selected model and refuses a
different endpoint or credential binding. Selecting a profile through
`/remediate` requires the same approval as `/fleet use ID`.

Use `/status` for the current shell. The separate CLI command
`roster status --issue N [--offline] [--json]` requires an explicit number.
Offline mode reads bounded schema-one logs only; online mode additionally
requires complete App credentials and the reviewed SDK identity adapter.
Unknown PR state is not evidence of no PR. See
[native status](RUST.md#native-app-scoped-issue-observations).

## Publish

The native [publish handler](../rust/shell/commands/board.rs) **prints**
metadata and an App SDK command for the last worktree or current root.
It does not stage files, run the SDK, validate a review, merge, or comment
on an issue, even with App credentials. `publish.enabled: false` blocks
the preview. The separate CLI `roster run --publish` is unavailable.

For a reviewed GHCP change without a completed Roster seat, declare the
actual model with `--model MODEL` or `AI_MODEL`. Check the printed location,
subject, test instructions and metadata against the reviewed work. The
preview is not measured seat evidence. Never substitute GHCP declarations
for a completed seat's actual model and usage.

Actual publication requires the reviewed feature worktree, both App
credentials, and human-owned policy. Follow the [SDK handoff](GHCP.md)
and [review gate](REVIEW.md). Stop on HTTP 422 from `--merge-when-green`;
do not fall back to human credentials. Human evaluation and issue closure
remain separate steps.

See [same-session seats](MULTIAGENT.md), [the contracts dependency](DEPENDENCY.md),
and [the SDLC](SDLC.md).

### Bounded primary repository questions

Use `/question TEXT` (CLI `roster question TEXT`) for an explicitly read-only
question, even if it contains words such as “change” or “fix”. Natural Asks whose
existing classifier identifies a question use this same path; an explicit command
is preferable when wording might otherwise describe implementation. A human
Ask with an outcome, declared scope and acceptance checks remains a slice
whatever its title; only the explicit question command overrides to read-only. No planner,
coder, tests, issue creation, worktree, memory write or publisher is started.
This is a repository explanation, not a general chatbot crew (spec §§5.3/5.7/7).

For a single-line shell command, use
`/question --files src/api.mjs -- How does this work?` (same CLI arguments).
Comma-separated paths are accepted, and `src/api/**` bounds a directory.
Alternatively grant source-read scope using the existing multiline Ask heading:

```text
/question How does the API select its result?

## Files allowed
- src/api.mjs
```

A named file, link/URL or model assertion alone grants no source permission.
A bounded directory uses `- src/api/**`; scope never widens into direct imports.
Only public regular single-link files are read, at most eight files, 64 KiB each,
48 lines per excerpt, 128 visited directory entries and 24,000 evidence characters
within the configured context budget. Private/managed paths, traversal, unsupported
wildcards, symlinks/junctions/hardlinks and excessive budgets fail closed.

Without a model, the reply provides real line-numbered source excerpts and
explicitly unknown interpretation. Missing scope returns bounded questions;
missing files stay unavailable/unknown. With a configured model, one tool-free
request explains those excerpts, with the evidence displayed separately from
model interpretation. A response requesting tools is refused. No URL fetching,
execution or publication is allowed; endpoint keys and output controls are
redacted. `/stop` cancels a pending answer. Repeating the CLI/shell command after
restart reads the declared scope afresh; no second conversation queue is stored.
`/btw` remains a distinct question about current task metadata without source reads.
