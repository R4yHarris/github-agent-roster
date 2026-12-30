# Roster CLI: from install to a verified result

## Start and steer

After [installation](INSTALL.md), run `roster` in your project. `/` opens
help, Tab completes commands, and Up/Down navigate multiline drafts before
recalling safe history at the boundary. Start with
`/question --files README.md -- How do I run the tests?` for an answer
without edits. Use `/plan TEXT` for a preview, or `/ask TEXT` for a local
task. A configured endpoint is needed for model work. Offline evidence,
drafts and plans are not verified code changes.

- `roster -i "TEXT"` starts with a local Ask and keeps the terminal open.
- `roster -p "TEXT"` or `roster -p -` runs once without a shell banner.
  A local Ask may still use your configured model. Use `roster question`
  for read-only evidence, not a general task prompt.
- `roster ask "TEXT"` is issue/draft intake, **not** the print-mode shortcut.
  Recognized local copies bypass issue intake. For private paths prefer the
  explicit `/copyrepo` command rather than relying on prose recognition.

Interactive startup shows offline GitHub App readiness, passkey guidance
when required, and up to eight saved shell sessions, newest first.
Use `/auth status` to check credential sources and vault storage without
displaying passwords. `/update --check` refreshes the cached update warning.
Each numbered row starts with the Ask, then shows a short ID, UTC time,
last state, turn count, observed child count and workspace name.
An empty list is valid: `No saved sessions. Start with an Ask or /help.`
Use `/session show 1` to check the first entry's full paths, last Ask, result
and observed child seats. `/session resume 1` restores its conversation and
workspace. Numbers stay tied to the displayed list until `/sessions` refreshes
it (up to 20 entries). A unique ID prefix of at least eight hexadecimal
characters or `latest` also works. Resume never restarts a seat or process,
restores permissions, or replays queued Asks. Older process-only sessions
are not backfilled.

During a model run, `/status` and `/usage` inspect progress. Say
`/steer Keep the API unchanged` for the next model decision or coder turn, or
`/queue Add a usage example` for a separate task. Plain text while busy is
steering. `/stop` requests cancellation; wait for cleanup before retrying.
In a shell Ask, `Step` explains a model decision, `Action` names the tool
operation or permission check, and `Result` reports how a project check
ended. For `cargo_test`, choose **4. Allow permanently** to reuse that exact
check in that repository. See [permissions](PERMISSIONS.md) for passkey
requirements and revocation. A model decision is not a claim that `PLAN.md` was
written; file actions name the actual artifact. Fresh unscoped Asks in a Git
checkout select that checkout and enter read-only planning: Roster inspects
evidence and proposes a bounded first slice, allowed files and checks; it does
not start migration code, tests or publication. While a model response is
pending, the shell reports a heartbeat at 10 seconds, again at 20 and 30
seconds, then every 30 seconds, with `/status`, `/steer` and `/stop` available.
The rail returns to `idle` after a completed read-only action; a pending
clarification or approval shows `waiting`, and a ready plan stays `plan`.
During work, compare `/ask --last` (the current run's recorded Ask),
`/steer list [--json]` (pending guidance) and `/queue list --brief` (the next
separate Ask). These inspections never consume work. `/queue list [--json]`,
`/queue show N`, `/queue pause|resume`
and `/agents tree` or `/processes --json` remain available. Use `/stop` to
cancel the current run, not the queue. While idle, use `/queue move 2 1` and
`/queue run` to control order. `/queue edit N TEXT`, `/queue duplicate N`
and `/queue recall N` manage entries without starting them; Shift+Left recalls
the first entry only when the editor is empty. `/agents tree` shows observed
native seats and child waves; while idle use `/agents list` to find registered
issue numbers, then `/agents show N [--json]` to inspect one without resuming
it. `/settings` shows effective safe settings. Use `/settings list fleet`
for model source controls or `/settings list` for all setup routes.
`/settings explain KEY [--json]` reports its value, type, scope, dedicated
setter and permission requirement without changing it. `/settings assist`
shows offline setup guidance; append a nonsecret request for a single
model proposal. `/settings propose KEY VALUE` goes directly to the same
one-time review. No model writes secrets or policy.
`/queue list [--json]`, `/status` and `/agents` report queue readiness and the
last attempt without starting work. `/queue run` preserves the FIFO head when
blocked; failures are not silently requeued. Resolve or retry deliberately.
`/ask --last [--json]` inspects the last submitted Ask without running it;
`/ask --turns` lists retained positions. `/ask --reuse [N] [--steer]`
copies to the queue or steering without execution. `/queue steer N` and
`/steer queue N` move entries while idle without replacing pending decisions.
`/session [status] [--json]` shows the active repository, selected worktree,
branch and bounded recent Ask/result memory. Follow-up Asks stay in that
workspace unless they explicitly name another repository or absolute path.
Interactive sessions save bounded redacted context privately on this machine;
`/history` remains separate persisted command history. `/status` also shows
the active workspace, recent-turn count and last agent step/phase.
`/verbosity quiet` reduces narration;
`normal` shows progress and `verbose` includes tools and streaming. For
all controls see the [shell reference](REPL.md).

Permission UX is defined in [PERMISSIONS.md](PERMISSIONS.md): typed
allow/ask/deny rules, directory grants, process-only modes, explicit scopes,
keyboard aliases, no timeout and default deny. The tracked research list and
adopted/rejected patterns are in [HARNESS_COMPARISON.md](HARNESS_COMPARISON.md).
The broader next-generation feature matrix and exact UX are in
[NEXT_GENERATION_CLI.md](NEXT_GENERATION_CLI.md).
GitHub App identity setup, passkey verification and OS-backed vault migration
are in [IDENTITY.md](IDENTITY.md).

## Local-only copy from WSL to a Windows Dev Drive

From the Windows `roster>` prompt, with an existing `D:\dev` directory:

```text
/copyrepo "\\wsl.localhost\Ubuntu\home\me\sample project" "D:\dev\sample project"
```

From inside that WSL distribution:

```text
copy repo from "/home/me/sample project" to "/mnt/d/dev/" local only
```

A trailing separator appends the source directory name. Roster shows the
source and destination before copying. **Deny** is selected by default.
Use Up/Down (or Tab) to move the highlight, then Enter to confirm. Direct
keys are `1` Deny, `2` Allow once, `3` Allow for this session and `4` Allow
permanently when offered; `n/y/s/a` are aliases and `?` shows scope help.
The menu waits without a timer. Esc, Ctrl+C or Ctrl+D
denies. A pipe, queued Ask, model response or `--yes` cannot approve. The
menu ignores bracketed pastes and resets the selection to Deny. Denial
leaves the destination untouched. Change the request and retry for a fresh
decision.

Once is never stored. Session grants are recorded for the current Roster
process and stop applying after restart. Permanent grants are machine-scoped,
private and revocable; `/permissions status` shows the exact paths.
`/permissions list` shows grant IDs and scopes, `/permissions revoke ID`
removes a grant, and `/permissions clear session|permanent|all` clears a
scope. Grants match exact actions, paths and, for shell commands, the working
directory; file mutations are scoped to the operation and path, not contents.
They never widen policy or replace OS/GitHub authority. Unsafe
shell commands and project deletion cannot be permanently approved.
The `cargo_test` project check offers a permanent grant for that exact check
and repository path only. It is recorded after operator approval, survives
restart and is revocable through `/permissions`; it does not authorize other
checks or repositories. Roster discovers installed Cargo/rustc toolchains
without requiring a global PATH edit and reports an actionable error if no
usable toolchain exists.

Use `/permissions test ACTION TARGET [--json]` to inspect a decision without
executing it, `/directory add PATH [--read-only|--write]` for explicit
external access, and `/exec COMMAND` as the discoverable alias for `!`.
`/permissions mode read-only|accept-edits` is process-only. No mode or rule
can override managed hard denies, and `/permissions sandbox` reports status
only; it does not claim OS containment.

Approval runs as the current OS user. It cannot elevate privileges, mount a
drive, change ACLs, override policy or collect an OS password. If access fails,
choose a writable parent or arrange access with your administrator. The copy
does not use a model, Git clone or remote service. It includes Git history,
configuration, untracked and uncommitted files. Use a trusted, quiescent
source and a private destination: this is **not** a secret scrubber.

The source must be a standalone repository. Existing targets for `/copyrepo`, nested
destinations, linked worktrees, symlinks/reparse points, Git object alternates,
and private entries such as `.roster`, `.env` and private-key files are
refused, not silently skipped. Limits: 64 GiB, 500,000 entries, 128 levels.
Each new file is read back and its SHA-256 checked. This verifies file bytes,
not identical OS permissions or timestamps. If interrupted after creation,
inspect the reported partial directory and retry with a new target. A compound
local copy + Git init/worktree setup can safely resume a matching existing
destination; it verifies source and destination bytes and Git history, ignores
mutable Git administration and Roster-managed `.worktrees`/`.roster` state,
and never overwrites a difference. That setup preserves an occupied default
worktree path and uses the next numbered path, such as
`rust-backend-migration-2`; it reports the preserved and selected paths.
The selected path becomes this shell session's active workspace for follow-up
Asks. A reference to the preserved default path redirects to the selected
worktree, including descendants; it never overwrites the preserved directory. `/session` exposes
both paths, and a directory read returns an actionable `list_dir` hint rather
than ending the Ask.
Fresh setup copies do not import source Git
worktree registrations. A retry quarantines only a stale registration that is
byte-identical to the source registration, under
`<destination>/.git/roster-quarantine/worktrees/`; locked, changed or
unproven registrations are refused. The source worktree is never pruned,
removed or overwritten. A failed or denied action stops automatic queue
processing.

## Research and feature choices

Documentation review, 2026-12-23. These are documented interaction patterns,
not benchmark results or claims of feature parity. The scope is the operator
loop in [FEATURE_SPEC](FEATURE_SPEC.md) 5.1, 5.4, 5.7 and 5.8. Sections 3
and 7 rule out a second board, implicit grants and unlimited retries.

| Primary source | Useful pattern | Roster behavior to check |
| --- | --- | --- |
| [Hermes CLI](https://hermesagent.com/docs/user-guide/cli) and [security](https://hermesagent.com/docs/user-guide/security) | Multiline input, history, one-shot queries, scoped approvals with a visible action | Show the exact local operation, highlight the selected scope and let the operator deny, approve once, record a session grant or record a permanent grant. Unlike timed approval modes, wait indefinitely while the terminal is attached. |
| [GitHub Copilot CLI](https://docs.github.com/en/copilot/get-started/cli-quickstart) | Platform-specific setup, interactive start and `-p` for scripts | Show native platform and next steps, distinguish local prompts from issue intake, keep script output clean. |
| [Claude Code commands](https://code.claude.com/docs/en/commands) | Separate queued work from immediate status and usage inspection | A status check must not start work, consume a decision or become a queued prompt. |
| [OpenAI Codex CLI](https://learn.chatgpt.com/docs/codex/cli) | Same install/update path, active-turn steering, permissions and separate review | Preserve edits on updates, distinguish a coder note from the next Ask, and never widen the approved task. |
| [Cursor CLI](https://cursor.com/docs/cli/overview) | Interactive versus print mode, Ask versus Plan, separate OS authority | Make read-only questions and plan confirmation discoverable. Never collect a system password or turn an approval into elevation. |
| [Google Antigravity CLI](https://antigravity.google/docs/getting-started?tab=cli) and [installation](https://github.com/google-antigravity/antigravity-cli) | Native shell entry, initial prompt, keyboard-first controls, status line and usage | Start from `roster`, provide quick controls, and let operators choose the amount of narration without hiding errors. |

The useful extras here are discoverability, paste and history, queue editing,
quiet operation, explicit progress, and a recovery action when work stops.
They complement existing `/plan`, `/question`, `/paste`, `/history`, `/usage`,
`/recap` and `/retry`. They do not require a GUI, a background agent service,
unattended system privileges or a new package distribution channel.
