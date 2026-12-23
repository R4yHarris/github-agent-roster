# AGENTS.md

This repository is **github-agent-roster**: a standalone orchestrator for
software tasks. A builtin planner then a builtin coder run in the same process
and issue worktree; neither Hermes, Claude Code, nor Copilot is required.

GitHub is the board and the forge. This repo owns planning, task files, coder
execution, skills, tools, memory, and worktrees. Identity, policy, trailers,
and `agent-pr.mjs` live in **github-agent-contracts**, the GitHub publish SDK
only. This repo does not replace git.
The GitHub App is the authenticated principal; neither the model, a GHCP
subagent name, nor `AI_*` metadata grants policy capabilities.

## Product spec

[docs/FEATURE_SPEC.md](docs/FEATURE_SPEC.md) is the product intent. Every change
must trace to a feature in its section 5, respect the principles (section 3) and
the "what not to build" list (section 7), and move toward the harness
acceptance criteria (section 8). Cite the spec section in the PR body. If a
change contradicts the spec, stop and ask a human to amend the spec first.

## Hard boundaries

- Work only in this repository unless a task says to read the contracts pack as a dependency.
- Do not invent a Kanban database. Issues + PRs are the queue.
- Do not commit PEMs, tokens, or `.env`.
- Do not edit `agent-policy.yml` in a consumer repo; humans own policy.
- Publish reviewed code changes only from the current feature worktree's
  repository root, when ready to PR, using `node vendor\github-agent-contracts\scripts\agent-pr.mjs --message "..." --model GPT-6.1-Sol --merge-when-green`
  with both App credentials set. Never leave a draft PR for the human.
- Never `git commit` as the signed-in human when `GITHUB_APP_ID` is set, even
  if the App private-key path is missing. Stop instead of using human credentials.
- Never use `gh pr create` or `git push` with human credentials for GHCP publication.
- Never edit `.github/workflows/*` from the coder seat; humans own workflows.

## Publish metadata

For GHCP-authored changes with no completed Roster seat, declare the actual
model (`AI_MODEL=GPT-6.1-Sol` here, or explicit `--model`) and use
`AI_PROVIDER=github-copilot`, `AI_MODEL_VERSION=-`, and `AI_EFFORT=x` for this
Max session. `AI_CONTEXT_MAX=1000000` is declared capacity only: clear
`AI_CONTEXT_USED` and `AI_CONTEXT_OUT`; both compact slots must be `-`.
Use a `ghcp-<date-or-pid>` session and the branch slug or issue ID as task.

If this process completed a Roster seat, its response-backed run object wins
over GHCP environment declarations, model flags, and later LLM configuration.
Never replace measured seat model/usage with this Copilot session's settings.
See [metrics](docs/METRICS.md) and the [GHCP example](docs/GHCP.md).

## Rust migration

Ray approved the full Rust rewrite on 2026-10-15; follow
[the current migration prompt](prompts/04-rust-migration.md) and
[FEATURE_SPEC 5.4](docs/FEATURE_SPEC.md). Ray subsequently directed this branch
to remove the Node implementation and oracle-preservation changes. Main and Git
history preserve the legacy implementation; do not copy it here or maintain a
parallel runtime, frozen checkout or Node fallback. Implement and test the Rust
replacement directly, porting behavioral checks without weakening expectations.
Deletion does not prove equivalent behavior or a completed rewrite.

For Rust work, read the [Rust language instructions](.github/instructions/rust.instructions.md)
and [Cargo instructions](.github/instructions/cargo.instructions.md).
Select the `rust-implementation` and `rust-cargo` task skills explicitly,
plus `rust-tokio` for asynchronous process/transport work. Read the
[Tokio instructions](.github/instructions/tokio.instructions.md) for that work.
For interactive CLI, terminal UI, ANSI/ConPTY, scrollback, or self-update work,
read the [CLI Terminal instructions](.github/instructions/cli-terminal.instructions.md)
and select the `cli-terminal-ux` skill.
New Rust code has no comments except required license/copyright notices.
Use clear types and tests, minimal dependencies and measured performance.
Never trade cancellation, containment, truthful provenance or independent
verification for speed. This approval grants no live experiment, workflow,
policy, vendor or publishing bypass.

## Contracts dependency

Use the required [`vendor/github-agent-contracts`](vendor/github-agent-contracts)
Git submodule, pinned to the latest reviewed contracts commit. Clone with `git clone --recurse-submodules`,
or initialize an existing checkout with `git submodule update --init --recursive`.
Do not copy contracts source into this tree or rewrite files in the submodule.

Use [`resolve_contracts_path`](rust/paths.rs): submodule first, then
`GITHUB_AGENT_CONTRACTS`, then the sibling `../github-agent-contracts`.
Fail if no candidate contains the `scripts/agent-pr.mjs` file. See
[the dependency guide](docs/DEPENDENCY.md).

## Start of work

Before any agent, LLM, or hardware work, start from a known state:
`git fetch --prune origin`, check `git status -sb` (clean, not behind),
`git submodule update --init --recursive`, and confirm the issue is open.
Branch new work from fresh `origin/<default>`, never a stale local HEAD.
Roster runs do this automatically (`start.base`/`start.sync`, `--base`,
`--no-fetch`); see [one task loop](docs/ONE_TASK_LOOP.md).

## First loop (v0)

1. Human states an ask (`roster ask` creates a GitHub issue when `gh` is available, otherwise an offline draft).
2. Stub or configured LLM planner reads its own recent memory and writes a three-seat RECIPE and one TASK in the issue worktree, without app-code tools.
3. Builtin coder loads AGENTS.md, TASK.md, skills, and its own recent memory into a separate bounded loop in that worktree.
4. Builtin reviewer reads the task checks, coder RESULT.md, and diff with read-only requests only, plus a harness run of the read-only CLI paths the checks name, then writes REVIEW.md in the same process. It cannot write, merge, or publish.
5. Configured coder runs the approved checks for the task language; Roster's own Rust changes require Cargo checks. Roster-managed publication requires a passing REVIEW.md unless `--skip-review` is explicit. It uses `agent-pr.mjs` only on explicit request and comments with the verified PR URL, real model ID, and coder AI-Run. It does not close the issue.
6. Human posts `AI-Eval:` on the PR, then closes the issue.

With no LLM endpoint, the deterministic stub writes a RESULT summary and does
not change code or run tests. There is no concurrent swarm or separate task
board. See [same-session seats](docs/MULTIAGENT.md) and [SDLC](docs/SDLC.md).

GHCP subagent names `planner` and `coder` map to these sequential builtin seats
in one run/worktree; reviewer is a later read-only builtin seat, not another
chat, queue, or runtime. The parent Copilot calls
the native run API for a fresh App-authenticated issue, then the App publisher
only for explicitly requested reviewed changes. Fresh issue delivery is
implemented; native publication/resume and the rest of the delivery CLI remain incomplete.
It must not
`git commit` as R4yHarris when `GITHUB_APP_*` is set. Follow the
[GHCP bridge](docs/GHCP.md) for publication and HTTP 422 handling.

## Publication learnings

GitHub closing keywords in commit messages and PR bodies ignore prose negation:
writing `do not close` followed by an issue reference can still close that issue.
For an incomplete parent, write `Parent <issue reference> remains open` instead;
reserve closing keywords for the exact completed scope and verify issue/project
state after merge. Preserve original commits when correcting an unintended
closure: reopen the issue, reconcile its project status and correct the mutable
PR body, without inventing acceptance or amending provenance.
