# Next-generation CLI feature matrix and exact UX

Reviewed 2026-12-27 and refreshed 2026-12-29. This document uses the tracked harness list in
[HARNESS_COMPARISON.md](HARNESS_COMPARISON.md) and [FEATURE_SPEC.md](FEATURE_SPEC.md)
section 2, then selects terminal patterns that fit Roster's GitHub board and
sequential-seat boundaries. It is a feature/UX comparison, not a benchmark,
vendor parity claim, or permission to add a second runtime or task database.
Product trace: FEATURE_SPEC sections 3, 5.1-5.8, 7 and 8. Parent issue #877
remains open while categories are delivered in reviewed increments.

## Tracked harness set

| Group | Tracked systems |
| --- | --- |
| Coding seats | Hermes Agent, Claude Code, OpenAI Codex, GitHub Copilot CLI, Gemini CLI, OpenCode, Cursor, Amp, Goose, OpenHands, Devin, Jules, Aider, Continue, Cline, Windsurf, Google Antigravity, SWE-agent |
| Orchestration frameworks | LangGraph, CrewAI, AutoGen / AG2, Microsoft Agent Framework, MetaGPT, OpenAI Agents SDK / Swarm |

Current next-generation public sources were refreshed for Hermes, Claude Code,
Codex, Copilot CLI, Gemini CLI, OpenCode, Cursor, OpenHands, Cline, LangGraph,
Microsoft Agent Framework and OpenAI Agents SDK. The remaining names stay in the
tracked baseline; this document does not claim that every vendor feature was
independently verified in this increment.

Status legend: **Working** exists on main; **Added** is implemented in this
increment; **Deferred** is a native boundary not claimed; **Rejected** conflicts
with Roster authority, safety or the one-runtime/one-board product.

## Selection matrix

| Area | Best external patterns | Roster decision and status |
| --- | --- | --- |
| Steering versus queue | Hermes separates interrupt/queue/steer; Codex uses Enter to steer and Tab to queue; OpenCode uses Ctrl+X, Enter; Gemini uses Tab; Copilot uses Ctrl+Q. [Hermes](https://hermesagent.com/docs/user-guide/cli), [Codex](https://learn.chatgpt.com/docs/developer-commands?surface=cli), [OpenCode](https://opencode.ai/docs/cli/tui/), [Gemini](https://geminicli.com/docs/reference/keyboard-shortcuts/), [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference) | **Adopted:** explicit `/steer` and `/queue` remain distinct. Plain text while busy steers; `/queue TEXT` is a separate Ask. Roster keeps Enter for submission and Tab for completion. **Added:** edit, show, drop and JSON inspection; queue recall is explicit and nonexecuting. |
| Ask and side questions | Claude AskUserQuestion offers choices plus Other and waits; Copilot `/ask`/`/btw` is separate from conversation history; OpenCode has `/btw`. [Claude](https://code.claude.com/docs/en/tools-reference#askuserquestion-tool-behavior), [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference), [OpenCode](https://opencode.ai/docs/cli/tui/) | **Working:** `/question`, `/plan`, `/clarify`, `/btw`; pending clarification is durable and explicit. **Added:** explicit last-Ask inspection and nonexecuting queue reuse. **Rejected:** timeout auto-advance or silently answering a pending question. |
| Queue editing and recall | Cursor exposes safe-boundary steering and explicit review; the tracked gallery also demonstrated recall and in-place queue edits. [Cursor](https://cursor.com/docs/cli/using) | **Added:** `/queue show/edit/duplicate/recall`; Shift+Left recalls #1 only when the editor is empty. **Rejected:** priority queues, parallel queue draining, a second scheduler or a durable task board. |
| Agents and child visibility | Hermes Ctrl+T/F6 opens a worker monitor; Copilot `/tasks` shows a nested tree; Codex `/subagents` switches threads and supports a concurrency cap. [Hermes](https://hermesagent.com/docs/user-guide/cli), [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference), [Codex](https://learn.chatgpt.com/docs/agent-configuration/subagents) | **Added:** `/agents [status|tree] [--json]` and `/processes` show observed sequential seats and child issue waves; `/agents show N [--json]` inspects an existing registered child worktree. **Rejected:** shell-driven spawn/broadcast/kill-all, independent board-owning chats, or claiming OS PIDs. |
| Process cancellation | Codex `/ps` shows commands and recent output; `/stop` stops session background terminals. Gemini `/shells` has a targeted kill shortcut. [Codex](https://learn.chatgpt.com/docs/developer-commands?surface=cli), [Gemini](https://geminicli.com/docs/reference/keyboard-shortcuts/) | **Working:** `/stop` cancels the active Roster run only; cleanup is awaited. **Rejected:** ambiguous global kill, detached work, or claiming descendant containment from a leader PID. |
| Settings, model and hardware | Copilot distinguishes session/repository/global model scope; Gemini `/model set --persist` persists selection; Hermes documents local endpoints and model capability limits. [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference), [Gemini](https://geminicli.com/docs/reference/commands/), [Hermes](https://hermesagent.com/docs/guides/local-ollama-setup) | **Added:** `/settings` grouped effective values and JSON; sensitive OpenShell changes ask for approval. **Working:** `/model --save`, `/fleet`, `/effort`, `/provider`, `/identity`, `/vault`. **Rejected:** model-authorized policy/workflow/vendor edits and silent model switches. |
| Context and compaction | Hermes `/context all` separates estimates; Gemini `/compress` summarizes; Copilot `/compact FOCUS` accepts guidance. [Hermes](https://hermesagent.com/docs/user-guide/cli), [Gemini](https://geminicli.com/docs/reference/commands/), [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference) | **Working:** `/context`, `/usage`, `/compact [--aggressive]`; missing endpoint counts stay `-`. **Added:** `/session` exposes saved Ask/result memory and the selected worktree; explicit other repositories still win. **Rejected:** estimated tokens presented as measured or summaries replacing durable task records. |
| Attachments and prompt context | Cursor supports `@` file/folder attachment and rules; OpenHands groups tool calls and workspace evidence. [Cursor](https://cursor.com/docs/cli/using), [OpenHands](https://enyst.github.io/openhands-features/index.html) | **Working:** `/paste`/`/attach`, drag-and-drop, `@path` completion, bounded paste collapse and safe history. **Rejected:** secret-bearing attachments or unbounded model-visible file bodies. |
| Tools, skills, hooks and MCP | Claude/Copilot/Cursor/OpenCode expose tool selection, rules, skills, hooks and MCP; Cline documents tool and team events. [Claude](https://code.claude.com/docs/en/interactive-mode), [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference), [Cursor](https://cursor.com/docs/cli/using), [Cline](https://docs.cline.bot/cli/cli-reference) | **Working:** native tool catalog, skills, principals and explicit permission rules. **Deferred:** native MCP/network execution; policy evaluation is not tool enablement. **Rejected:** model-authored policy/workflow/vendor changes or blanket tool approval. |
| Fleet routing and hardware | Hermes documents local endpoints and model capability limits; Cursor supports worktrees; Roster already has fleet profiles and routing. [Hermes](https://hermesagent.com/docs/guides/local-ollama-setup), [Cursor](https://cursor.com/docs/cli/using), [ROUTING.md](ROUTING.md) | **Working:** `/fleet`, `/route`, `/recommend`, explicit profile selection and measured model provenance. **Rejected:** silent model switching, fabricated GPU usage, or a second fleet scheduler. |
| Checkpoint and resume | Gemini distinguishes `/resume` chat browsing and `/restore` file restoration; Microsoft checkpoints retain executor state and pending messages. [Gemini](https://geminicli.com/docs/reference/commands/), [Microsoft](https://learn.microsoft.com/en-us/agent-framework/workflows/checkpoints) | **Working:** `/checkpoints` and issue `/resume` inspect native state. **Added:** `/session resume` restores saved shell conversation/workspace context without restarting a seat. **Deferred:** `/rewind`/`/undo` stay explicitly unavailable until native restore approval exists. **Rejected:** conflating chat resume, file rewind and GitHub board rollback. |
| Replay and recovery | LangGraph replays from the functional entrypoint and restores completed task results; unfinished tasks may run again. OpenAI warns against starting another run on a paused session. [LangGraph](https://docs.langchain.com/oss/python/langgraph/functional-api), [OpenAI SDK](https://openai.github.io/openai-agents-python/sessions/) | **Adopted boundary:** reconcile uncertain GitHub mutations before retry; retain owned state and explicit failure. **Rejected:** exactly-once claims from queue durability alone. |
| Terminal and automation | Codex offers scrollback/fullscreen choice; Claude can write fullscreen transcript to native scrollback; Cursor documents Ctrl+J/Option+Enter multiline fallback; Hermes supports `--query-file -`; Codex `exec --json` emits JSONL. [Codex](https://learn.chatgpt.com/docs/developer-commands?surface=cli), [Claude](https://code.claude.com/docs/en/interactive-mode), [Cursor](https://cursor.com/docs/cli/using), [Hermes](https://hermesagent.com/docs/user-guide/cli) | **Working/added:** primary screen and scrollback by default, multiline editor, Ctrl+J fallback, Shift+Left recall, and clean non-TTY output. **Rejected:** fullscreen-only UX or approval from pipes. |
| Status and notification | Copilot distinguishes running, unread completion and questions with shapes; Hermes shows model/context/elapsed/background work and optional completion bell. [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference), [Hermes](https://hermesagent.com/docs/user-guide/cli) | **Working:** rail, textual states, queue/steering badges, `/status`, `/usage`, `/agents`. **Added:** `/notify` rings one bell when a run fails, blocks or waits, and `/why` explains the last failure. **Rejected:** color-only state, noisy healthy-run bells, or fabricated usage. |
| Review and publication | Copilot exposes issue-to-PR and review surfaces; Roster requires independent reviewer and App publication. [Copilot](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-command-reference), [FEATURE_SPEC.md](FEATURE_SPEC.md) | **Working:** `/review`, `/publish` preview and GitHub board views. **Rejected:** human credential publication, automatic merge to production, or treating a transcript as a reviewed result. |
| Open-source and framework references | OpenHands exposes grouped tool calls, process/workspace views and compact context; Cline documents JSON events and model controls; Microsoft exposes workflow visualization/checkpoints. [OpenHands](https://enyst.github.io/openhands-features/index.html), [OpenHands CLI](https://github.com/OpenHands/OpenHands-CLI/blob/main/README.md), [Cline](https://docs.cline.bot/cli/cli-reference), [Microsoft](https://learn.microsoft.com/en-us/agent-framework/workflows/) | **Adopted patterns:** grouped evidence, read-only process views, explicit model controls and machine-readable snapshots. **Rejected:** Cline blanket auto-approval defaults, a second board, or a general chatbot crew. |

## 2026-12-29 cross-harness refresh

A second pass compared Roster main against sixteen public terminal harnesses:
Claude Code, Codex, Copilot CLI, Gemini CLI, Hermes, OpenCode, Cursor, Cline,
OpenHands, Amp, Continue, Kiro, Droid, Aider, Goose and Crush. Counts are
verified lower bounds from documentation opened on 2026-12-29, not market share.
Cursor CLI specifics could not be verified and are not counted, and OpenHands
documents its CLI as no longer actively maintained.

| Pattern | Harnesses documenting it | Roster decision and status |
| --- | --- | --- |
| Headless JSON output | 11 or more | **Working:** `--json` on the read-only inspection commands that list it in the catalog; `/tools` and `/why` add it. **Rejected:** Cline's one-shot default auto-approval and OpenHands' always-approving headless mode; Roster fails closed without a terminal. **Deferred:** streamed JSONL run events until there is a stable event schema. |
| MCP server management | 9 or more | **Deferred:** FEATURE_SPEC 5.4 makes Internet access opt-in. External tools need a native execution and permission boundary. `/tools` lists only the available native tools. |
| File-change rewind | 8 or more | **Deferred:** `/checkpoints` inspects records; `/rewind` and `/undo` stay unavailable until restore runs behind the native tool boundary. Restoring files from the shell without that boundary would bypass containment. |
| Plan mode before approval | 8 or more | **Working:** `/plan` previews without executing and `/question` is read-only. **Added:** `/plan --edit` revises the pending Ask and regenerates its preview. It does not directly edit or annotate generated artifacts. |
| Lifecycle hooks | 7 or more | **Rejected for now:** user hooks run arbitrary commands outside the permission gate and policy is human-owned. |
| Failure diagnosis | 7 or more | **Working:** `/doctor` checks prerequisites. **Added:** `/why` explains the last failure with a category, redacted evidence and next steps that are real commands. |
| `!` shell prefix | 5 or more | **Working:** `!COMMAND` is not sent to the model and runs one command only after an explicit permission decision. |
| Instruction bootstrap (`/init`) | 5 or more | **Partial:** `roster init` exclusively creates `roster.config.example.yml` and `ROSTER-POLICY-NOTE.md`; it does not generate repository instructions with a model. |
| Inspect edits in-terminal (`/diff`) | 4 or more | **Working:** filename-only Git diff in the issue worktree; no file bodies. These are post-edit views, not pre-apply review. |
| Completion and attention alerts | 2 or more | **Added:** `/notify` rings one terminal bell when a run needs a human. Silence while healthy, per FEATURE_SPEC 5.7. |
| Visible task checklist | 2 | **Working:** `/todos` and the rail project the coder's existing acceptance checks. No second editable list or scheduler. |
| Spend limits | 2 | **Partial:** `llm.max_requests` and the turn budgets cap work; there is no currency limit because endpoint prices are often unknown. |
| Accessible pre-apply diff | 1 | **Partial:** every write is gated and named before it happens; a screen-reader diff view is not claimed. |

### Revise before accepting

1. At `roster>`, enter `/plan Add a Status section to README.md.` Wait for
   `Plan ready`. Type `/plan --edit` instead of accepting.
2. At `plan>`, edit the original Ask, including any file list and checks.
   Append a constraint such as `Include the supported Windows versions.`
   Use Ctrl+J for a new line. Opening the editor calls no model. Enter
   requests another preview, even if the text looks like a shell command.
3. A new bounded slice needs its own Enter at `roster>`. If the revision
   requires clarification, resolve that first. Clearing the editor with
   Ctrl+C and pressing Enter or submitting `/stop` cancels the handoff.
   Neither editing nor cancelling starts a queued Ask.

The source is the pending slice, not the most recent conversation turn.
Both original and revised text must be complete, safe for recall and no more
than 4096 UTF-8 bytes. A rejected edit cancels the handoff. The edit buffer
is excluded from command history and `/why`; a valid revision becomes the
new Ask. Piped input cannot open the editor. The original draft stays on
disk; editing never grants file, tool or publication authority.

### Acceptance progress

At `steer>` during a run or `roster>` afterwards, type `/todos` and press
Enter. The response stays in scrollback. The live prompt remains available
for steering; the command never becomes a note or queued Ask.

```text
Coder checks: 1/3 done (last observed, not a review verdict)
1. [done] Preserve the existing response format.
2. [in progress] Return an empty list on first use.
3. [pending] Cover a saved session with the same name.
```

- The rail shows the done/total count. `blocked` is not done. A source edit
  can reopen checks backed by older evidence. A fresh coder context starts
  with its actual restored obligations. Use `/status` for review, even at 3/3.
- `/todos --json` returns `checklist` with `done`, `total` and `items`.
  Each item contains only `id`, `status` (`pending`, `in_progress`, `done`
  or `blocked`) and `check` (redacted, single line, at most 240 characters).
  The full task and private evidence are not changed or printed.
- Without an observed checklist the response is `No coder checklist observed
  for this run. Use /status for the current phase.` or `{"checklist":null}`.
  Single-file runs with evidence tracking off do not track a checklist.
  Other arguments print `Use /todos [--json].`
- The projection is process-only. New work, a new delivery, `/resume N` or
  saved-session resume clears it. Inspecting progress does not call a model,
  execute a tool, change a task or authorize any action.

### Tool visibility

```text
/tools
/tools --json
```

`/tools` lists the native tools the shell model may call. Each text row has the
tool name, whether it reads, executes or changes the workspace, whether a
planning-only Ask may call it and which permission gate applies. `--json` adds
a one-line purpose per tool, taken from the live tool definitions, and a test
fails if a tool is added without a policy row, so the list cannot silently
drift from what the model is offered. Both forms end with the boundaries: a
deny rule always wins, a model cannot change settings, permissions, identity,
vault, policy or workflows and cannot publish, and an unknown tool name is
refused. The command calls no model, reads no workspace files and grants
nothing. Any other argument prints `Use /tools [--json].`

### Attention alerts

```text
/notify [status|attention|all|off|test] [--json]
```

- `attention` (default) writes one BEL (0x07) after the final output of a
  submitted work line that ends `failed`, `blocked` or waiting on a permission,
  secret or clarification. `all` also rings once after a successful run of 15
  seconds or more. `off` never rings. FEATURE_SPEC 5.7 asks for notification on
  a block and silence while healthy; quick successes never ring.
- The status rail text (for example `local fail`) stays the primary signal. The
  bell is an extra cue, and a terminal that mutes BEL loses nothing else.
- It rings only when stdin and stdout are both terminals and no live steering
  input is active. Pipes, `roster -p`, read-only commands such as `/status`,
  `/help` and `/notify status`, and operator cancellations (Ctrl+C, `/stop`)
  stay silent. Each queued Ask that drains rings for its own outcome.
- A waiting line rings before the decision card. Nothing rings after the
  operator decides, because they are already at the keyboard.
- `ROSTER_NOTIFY=off|attention|all` sets the start value. The mode is process
  only: it appears in `/settings`, `/settings --json` and `/settings explain
  notify`, can be set with `/settings set notify MODE` or `/config set notify
  MODE`, is never written to private configuration and cannot be proposed by a
  model.
- `/notify test` rings once on demand, even when the mode is off, and says so
  when no bell was sent. `/notify status --json` returns `mode`, `channel`,
  `interactive` and `events`. `--json` is valid only with the status form.

Review-failed and PR-ready events from FEATURE_SPEC 5.7 are not wired; the
shell has no such state today, and the `events` list is where they would be
added.

### Failure diagnosis

```text
/why
/why --json
```

`/why` explains the last non-successful outcome of the current session without a
model call, network request or file write. Text output is:

```text
Last failure: CATEGORY (ErrorName) 5 s ago
Ask: the redacted line that failed
Cause: a plain-language explanation
Evidence: the redacted, bounded message
Next:
  1. a real Roster command to run
```

- Categories are Permission, Cancelled, Timeout, Model, Credential,
  Configuration, Tool, Workspace, Usage and Internal. Each has one to three next
  steps, and a test fails if a step names a command that is not in the catalog.
- With no failure it prints `No failures recorded in this session.`
  `--json` prints `{"failure":null}` or an object with `category`, `errorName`,
  `errorCode`, `cause`, `evidence`, `ask`, `ageSeconds`, `resolved` and `next`.
- A later successful work line sets `resolved` and the record stays, with
  `A later Ask succeeded; this failure may be resolved.` in text output. `/why`
  itself never replaces the record, but a later usage error, such as a typo,
  does, because `/why` reports the latest outcome.
- The Ask is redacted, collapsed to one line and capped at 160 characters;
  evidence is capped at 400. Redaction runs again when rendering, so a secret
  registered after the failure is still hidden. A line with an inline secret,
  settings-assistance input, or one submitted while a secret or permission
  prompt is pending records no Ask text.
- After a failed line in an interactive terminal the shell prints one dim line,
  `Run /why for the cause and next steps.`, plain under `NO_COLOR`. It is not
  printed for usage errors, non-TTY runs or one-shot prompts.
- The record is process-only, never saved with the session and cleared on
  saved-session resume. While a run is active, `/why` gives the same busy
  message as other idle-only commands.
- Classification is by error code, typed error name, then message text, so a
  reworded error can fall into the generic Internal category; the Evidence line
  always shows the real message.

## Exact Roster UX

### Retained Asks

```text
/ask TEXT
/ask --last [--json]
/ask --turns [--json]
/ask --turn N [--json]
/ask --reuse [N] [--steer]
```

- `/ask --last` prints the complete last submitted Ask in this shell session;
  it does not start an Ask or change the queue. It includes bare and explicit
  Asks, plans and clarification resumes, even when they end early. A separate
  `/question`, `/btw`, explicit workspace command, or merely adding an Ask to
  the queue does not replace it. While running, `/ask --last [--json]` only
  shows an Ask recorded for this run, up to 16,384 bytes. If unavailable,
  wait until idle. Turn selection and reuse remain idle-only.
- `--json` emits `{"text":"..."}`, or `{"text":null}` if no Ask has been
  submitted. Inspection is read-only and redacts known secrets; it does not
  change the stored Ask.
- `/ask --turns` lists retained user Asks by their session turn positions.
  Positions can have gaps: shell escapes and compacted summaries are excluded.
  `--turn N` shows one, including after resume. JSON returns `turns` of
  `{position,text}` or one such object. No assistant replies are included.
- `/ask --reuse` appends an exact copy to the existing Ask queue without
  executing it or changing the last Ask, a pending plan/clarification, or queue
  pause. It does not answer clarification. The queue's 16-entry/4096-byte limit
  applies; secret-bearing or overlong Asks fail without truncation or queue
  mutation. Supply `N` for a retained turn, or `--steer` to append a note
  instead. Truncated and redacted text cannot be replayed. `/retry` remains
  the separate saved-draft retry.
- Product trace: FEATURE_SPEC 5.7 (human interface) and 5.3 (bounded Asks).

### Session workspace and Ask memory

```text
/sessions [--json]
/session [status|list|show ID|resume ID] [--json]
/status
```

- The shell keeps up to eight redacted recent Ask/result turns in the current
  process and saves meaningful interactive sessions privately on this machine.
  Local copy/Git/worktree approvals, automatic exact grants, model results and
  failures are recorded; explicit `/git` or `/fs` commands do not replace the
  last Ask. `/history` remains separate persisted safe command history.
- Startup lists up to eight numbered sessions, newest first; an empty list is
  valid. `/session show 1` inspects the first entry; `/session resume 1`
  restores conversation, workspace and observed child rows. `/sessions`
  refreshes the numbers with up to 20 entries. A new save or JSON inspection
  cannot retarget a printed number. Unique 8+ hexadecimal ID prefixes and
  `latest` also work. Switching clears the previous session's agent phase,
  check progress, usage display and queue outcome. Resume does not restart
  processes/seats, restore permissions or replay queued Asks. Prior
  process-only sessions are not backfilled. `/agents tree` and `/agents show N`
  use the restored repository/worktree context when available.
- A successful local setup selects the actual Git-registered worktree, not a
  preserved occupied default path. The selected worktree, branch, repository
  and requested alias are shown by `/session`; `/status` shows the target and
  turn count. Relative model paths and `.` use the selected worktree. An exact
  reference to another repository or absolute path overrides it; references
  under the preserved default alias redirect to the selected worktree and its
  matching descendants. Fuzzy tokens such as `local` and `GitHub Actions` do not.
- `--json` includes `id`, `memory`, `cwd`, `workspace`, `lastAsk`,
  `lastResult`, `turnCount` and bounded `turns`. It is idle-only and read-only.
  A directory passed to a file-read tool returns a recoverable `list_dir`
  hint; it does not abort the Ask or overwrite the preserved alias.
- Normal progress separates model decisions (`Step`), tool operations and
  permission checks (`Action`), and project check outcomes (`Result`).
  Planning distinguishes directory, file, search and Git inspection, skipped
  requests and continuation after a response limit. Steering notes
  apply to the next shell model decision or native coder turn; they do not
  interrupt an in-flight response or change TASK/Allowed Files.
- Product trace: FEATURE_SPEC 5.4 (worktrees and recovery), 5.7 (human
  interface) and 5.8 (crash/continuity boundaries).

### Steering and queued Asks

```text
/steer TEXT
/steer list [--json]
/steer show N
/steer edit N TEXT
/steer queue N
/steer drop N
/steer clear

/queue TEXT
/queue list [--brief|--json]
/queue show N
/queue edit N TEXT
/queue duplicate N
/queue recall N
/queue steer N
/queue next N
/queue move FROM TO
/queue drop N
/queue pause|resume|run|clear
```

- Positions are 1-based. Steering holds 16 notes of at most 2048 bytes; the Ask
  queue holds 16 entries of at most 4096 bytes. Empty, overlong or secret-bearing
  edits fail without replacing the old entry.
- Plain text while busy steers the next shell model decision or native coder
  turn. `/queue TEXT` is a separate Ask. Steering never edits TASK.md or
  Allowed Files.
- `list` is chronological; `show` prints the complete bounded entry. `edit`
  preserves position; `duplicate` appends a copy; `drop` removes one entry.
- Live steering supports `list [--json]`, `show N` and `clear`. Text shows
  counts and numbered redacted notes from one snapshot. Inspection never
  drains pending notes. Live queue controls include `list [--brief|--json]`,
  `show N`, `pause` and `resume`. `--brief` reports count, readiness, a
  single-line redacted preview of the next Ask (120 characters) and the
  last outcome, without printing the entire backlog. The head
  already executing is not in the pending list. Pausing affects automatic
  draining, not the current run. Edit/drop/recall controls require idle input.
- While idle, `/queue steer N` and `/steer queue N` move one literal entry
  to the other list's tail. The source is removed only after successful
  validation and insertion. Neither command starts work.
- Queue and steering JSON work live and idle. Queue JSON is
  `{"paused":false,"readiness":"ready","asks":[{"position":1,"text":"..."}],"lastOutcome":null}`;
  steering JSON is `{"notes":[{"position":1,"text":"..."}]}`.
- `/queue recall N` validates the entry but does not execute it. In an attached
  terminal, Roster removes it only if the entry still matches, then prefills
  the editor. Enter submits the edited text as a new Ask. Shift+Left recalls #1
  only when the editor is empty; in nonempty text it moves left without
  overwriting the draft. A pending plan, clarification, permission or secret
  blocks recall. Non-TTY recall leaves the queue unchanged and prints the text.
- `/queue run` starts only FIFO head, even while paused; it does not unpause
  the queue. It never bypasses a pending plan, clarification, permission or
  secret, or a failed, blocked or cancelled previous run. Blocked attempts leave
  the head in place. `/queue resume` only unpauses; it does not clear a failed
  run. Queue pause remains paused after recall.
- The last queue attempt is reported by `/status` and `/queue list [--json]`;
  live `/status` and `/queue list` report it while the current work is running.
  `/agents`/`/processes` include readiness and the last outcome in their
  read-only snapshot. These views do not consume a pending permission or
  secret when dispatched; the terminal approval/secret prompt still owns input
  until resolved.
  `lastOutcome` is, for example, `{"outcome":"waiting","text":"...","detail":"permission"}`
  (`detail` is optional); outcomes are `started`, `completed`, `waiting`,
  `failed`, `blocked` and `cancelled`. `text` is a redacted 120-character
  preview and `detail` is capped at 240 characters. `-`/`null` means no attempt was made.
  `waiting` identifies `plan`, `clarification`, `permission` or `secret`.
  `completed` means dispatch returned without a reported failure, not that a
  draft, review or publication was verified. The selected entry is removed
  when execution starts; failure or denial stops automatic draining and does
  not requeue it. Resolve or retry deliberately; do not assume uncertain
  mutations can be repeated. A read-only status query never starts queued work.

### History and editor

```text
/history
/history search QUERY
```

- Search is case-insensitive over the latest 200 safe entries and prints at most
  20 matches, newest first. Query length is 1-120 bytes; control characters
  are refused. The current search command is excluded from its own results.
- Enter submits. Ctrl+J inserts a newline; Shift/Alt/Ctrl+Enter are accepted
  when the terminal emits CSI-u or modifier sequences. Esc then Enter is also a
  newline fallback. Up/Down move within a multiline draft; history applies at
  its boundary. Tab completes commands and `@path` mentions.
- The primary screen is default. Mouse wheel remains terminal scrollback;
  Roster never uses `3J` to erase it. Alternate screen remains explicit
  `ROSTER_ALT_SCREEN=1`. Ctrl+C cancels/clears; a second Ctrl+C or idle Ctrl+C
  exits. No color-only state or silent destructive action is allowed.
- Ctrl+S draft stash is not adopted: it conflicts with terminal flow control
  on some hosts and is not a durable task record. Queue recall and safe history
  provide explicit, inspectable alternatives.

### Agents and processes

```text
/agents [status|tree|list] [--json]
/agents show N [--json]
/processes [status|tree|list] [--json]
/processes show N [--json]
```

- `status` and `tree` work live and idle. They show the native
  `planner -> coder -> reviewer` topology, phase, elapsed time, observed
  active seat/state/model/worktree, queue and steering counts. `tree` adds
  observed child issue waves. Missing state is `-`; no OS PID or fake child
  process is invented.
- JSON contains `topology`, `active`, `seat`, `state`, `model`, `worktree`,
  `phase`, `step`, `elapsed`, `worktreeSource` (observed or last),
  `lastSeat`, `queue:{count,paused,readiness,lastOutcome}`, `steering`, and
  `children`. Child rows expose only `issue`, `wave`, `seat`, `state` and `model`.
- Idle `list` reads Git registrations, not individual child files. It returns
  at most 32 ordinary linked issue worktrees in numeric order, excluding the
  main checkout and attempts. Missing but registered paths can be prunable.
  JSON includes `authority: git-registration-only`, `total`, `truncated`,
  `children` (`issue`, `branch`, `worktree`, `gitLocked`, `prunable`) and
  `hint`. No registrations is a valid empty list. Use `tree` while running.
- `show N` selects only a registered ordinary `agents/N` or `issue-N` linked
  worktree (not `-aK` attempts). It reports registration, Git lock and dirty
  state, known artifact names, review/check verdicts, and bounded local log
  metadata. The log view exposes only names, seat, event, state and partial-line
  framing; raw bodies and log details stay hidden. Matching session observations
  are separate. Missing or prunable registrations, foreign Git ownership and
  mismatched assignments fail explicitly; no guessed path or parent-repo log
  fallback is used.
- `show N --json` emits `issue`, `branch`, `worktree`, `registration`, `gitLocked`,
  `dirty`, `title`, `wave`, `seat`, `state`, `event`, `review`, `checks`,
  `artifacts`, `logs`, `observed` and `authority`. Missing fields are `null`;
  text shows `-`. `gitLocked` is Git's registration lock, not a process claim.
  The canonical `roster-N-coder.log` supplies state when present; otherwise a
  sole matching log, observed state or artifact verdict can supply it. The
  evidence is local only, never worker liveness or publication authority.
- `show N` is an idle read-only control; `/status` remains available during a
  seat. Model tool requests may inspect a valid registered issue, never spawn
  or mutate it.
- `/stop` cancels only the active Roster run and awaits cleanup. `/agents` does
  not spawn, broadcast, kill-all, publish, or start a second runtime. Existing
  opt-in issue child waves remain governed by [MULTIAGENT.md](MULTIAGENT.md).

### Settings and model/hardware sources

```text
/settings [status|path|explain KEY|set KEY VALUE] [--json]
/settings list [GROUP|KEY] [--json]
/settings assist [REQUEST]
/settings propose KEY VALUE
```

- No arguments shows effective model/profile/host, effort, context budget,
  status bar, debug, verbosity, permission mode, OpenShell state, queue and
  steering. `--json` emits those safe values; `path` shows the private config
  path. It never prints keys or PEM contents.
- `list` is an offline directory built from the native configuration and
  fleet schemas plus session controls. Filter by `seat`, `fleet`, `start`,
  `profiles` or an exact field. Each row has `key`, `access` and `guidance`,
  never a configured value. `approval` means a one-time proposal, `dedicated`
  routes to a specific control, `operator` stays under manual configuration,
  `fixed` is an invariant and `read-only` is derived. Model guidance can
  select a directory entry, not supply a command for the shell to execute.
- `/settings explain KEY [--json]` inspects one safe key without changing
  session state or private config. It shows `key`, `canonicalKey`, `value`,
  `type`, `scope`, `setter`, `permission`, `permissionRequired` and `note`.
  Text output also labels the canonical key, type and yes/no permission
  requirement; help lists safe aliases and protected keys stay dedicated.
  Grouped keys and configuration aliases are accepted, including
  `seat.context_chars`, `llm.model` and `openshell.enabled`; `queue.count` and
  `queue.paused` are inspectable separately. Missing optional OpenShell values
  are `null` in JSON (`-` in text); `queue.count` has no direct setter.
  Unknown or protected keys are refused without echoing the input. It does not
  probe a model or hardware.
- Safe setters are `effort`, `context.budget`/`seat.context_chars`,
  process-only `statusbar`/`debug`/`notify`, and explicit OpenShell fields:
  `openshell.enabled`, `runtime_path`, `prover_path`, `gateway_url` and
  `sandbox_image`. OpenShell changes ask for a scoped Tool approval; a rule
  may decide it, but no blanket bypass exists. Explain reports that requirement
  without requesting approval; optional OpenShell paths/URLs are safe values
  only, and PEM paths are masked.
- `/settings assist` is an offline setup guide. Add a nonsecret single-line
  request (up to 1024 bytes) to ask the current model for one proposed value
  or a help topic. Only the request and fixed instructions are sent, without
  tools, conversation, queue or repository context. Ordinary Ask tools stay
  read-only for settings. No proposal drains the queue.
- `/settings propose KEY VALUE` previews the same change without calling a
  model. The card shows origin, old/new value, scope and destination. Each
  proposal needs a new attached-terminal decision (deny or allow once).
  Deny rules prevail; stored allows cannot substitute for consent.
- Session: `profile ID`, `model ID`, `statusbar`, `debug`, `verbosity`,
  `notify off|attention|all`. A direct `/notify` change remains local;
  a proposal always needs approval.
  A profile pins its model and endpoint and turns off automatic routing.
  `/fleet list` shows declared hardware and concurrency, not utilization.
  `hardware ID:SKU` changes a private fleet declaration without moving the
  endpoint. Use `/settings propose fleet.concurrency local-gpu:2` to edit
  one named profile. `fleet.context_max` (tokens) and
  `fleet.request_timeout_ms` use the same `ID:N` syntax. Values are positive
  integers. These edits neither probe the endpoint nor move credentials.
  Re-select the profile to refresh the active session's metadata. Fleet
  explanations show the active source, not arbitrary saved profiles.
  In the shell, `/fleet use`, `/fleet hardware` and the profile selection in
  `/remediate` share the proposal gate.
  Probes, discovery and private fleet edits require a fresh decision too.
  Inventory probes use the profile's explicit credential binding or the
  configured one for the same endpoint; a new host is probed without credentials.
  If private settings change while approval is pending, inspect them and retry
  rather than overwriting the newer version.
- Private configuration: `effort`, `context.budget`, `openshell.enabled`,
  `llm.request_timeout_ms`, `llm.max_requests`, `planner.turn_budget`,
  `seat.turn_budget`, `seat.max_attempts`, `seat.task_timeout_ms`,
  `llm.context_max` (tokens; 0 unknown), `seat.scope_expansion` (0-16),
  `seat.evidence_workspace` (boolean), `start.base` (`trunk` or `current`)
  and `start.sync` (`fetch` or `offline`). `offline` cannot prove freshness.
  An environment override blocks editing the affected start or timeout
  value. With an active fleet profile, use its limits instead of the base
  LLM context or timeout. Fleet, start, scope, evidence and token-capacity
  proposals require passkey verification when configured.
  An attempts cap does not opt a run into retries. These are future limits,
  not changes to work already in progress.
- `/model --save`, `/fleet`, `/identity`, `/vault` and `/permissions` remain
  dedicated controls. Use them, not model prompts, for raw endpoints,
  credentials, executable paths and permission changes. No model approval
  grants policy, workflow, vendor or publication authority. OpenShell
  readiness does not prove OS containment.

## Human-interface and authority rules

- Keyboard-only operation, visible defaults, explicit destructive confirmation,
  non-TTY fail-closed behavior and scriptable read-only JSON follow
  [Apple HIG accessibility](https://developer.apple.com/design/human-interface-guidelines/accessibility.md),
  [feedback](https://developer.apple.com/design/human-interface-guidelines/feedback.md),
  [keyboards](https://developer.apple.com/design/human-interface-guidelines/keyboards.md)
  and the [Command Line Interface Guidelines](https://clig.dev/).
- GitHub issues/PRs remain the board. Session queues and steering are bounded
  process state, not durable schedulers. No cron/autonomy service, Kanban DB,
  general chatbot crew, blanket auto/YOLO, or autonomous merge is added.
- The gallery supplied with the Ask is UX evidence from a different branch,
  not proof that main implements those claims. Native tests and real TTY or
  ConPTY drives are the verification authority for this increment.

## Validation

- `cargo fmt --all -- --check`
- `cargo clippy --all-targets --locked --offline -- -D warnings`
- `cargo test --all-targets --locked --offline -- --test-threads=4`
- Real Windows ConPTY: queue recall, Ctrl+J multiline input, last-Ask
  inspection/reuse, FIFO queue blockers and outcomes, registered child worktree
  inspection, settings explain JSON/text, and sensitive OpenShell setting denial.
- Windows ConPTY with a loopback model and disposable Git repository:
  `/todos` text and JSON while the native coder moves from pending to active
  to done, reopens a check after an edit, and completes it again. Verify the
  count, review handoff, applied file, idle view and reset on the next Ask.
- Real Windows ConPTY for the 2026-12-29 increment: `/tools` text, JSON and
  usage error; `/notify` bell counts (zero for healthy and read-only lines,
  exactly one for failure, permission wait and model error, none when off or
  piped); `/why` after a denial, a closed model endpoint, a redacted secret and
  a usage error, including the dim hint and the `NO_COLOR` form.

The initial matrix baseline passed 934 native tests on Windows; steering passed
937 and queue lifecycle passed 944 in full local runs. Child visibility passed
13 focused native tests and settings passed 20 focused native tests; each
published increment also requires the full GitHub `tests` check. The identity,
vault and update baseline passed 38 focused native tests. The 2026-12-29
increment passed 786 library tests and 228 integration tests (1,014 in total),
with `cargo fmt --all -- --check` and strict clippy clean. Windows runs used the
bundled Rust LLD linker and `RUST_MIN_STACK=16777216`. The ConPTY drives used a
mocked passkey verifier and a loopback model, not Windows Hello or real
hardware. This is not a live model/hardware, macOS/Linux terminal, or OS
containment claim.
