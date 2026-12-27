# Same-session builtin seats

One human GitHub issue is the Ask. One invocation runs three builtin seats in
sequence, in the same process and issue worktree:

```sh
roster run --issue 42
roster run --issue 42 --seats planner,coder,reviewer
```

`--seats planner,coder,reviewer` is the default and supported selection;
the older `--seats planner,coder` spelling aliases that full sequence.
With `--issue N`, the older `--seat coder` flag is accepted as an alias for
that sequence. Without an issue, `roster run --seat coder --runtime builtin`
runs the [single coder stack](SEAT.md) on an existing TASK.md instead.
`--runtime builtin` remains available for CI and GHCP. Use
`roster prepare --issue N` for a handoff without executing the seats.
The default is not a concurrent swarm, two Copilot chats, or a Hermes Kanban loop.
GitHub Issues and PRs are the board; no additional task database or issue
is created.
`--auto-model` explicitly selects a registered fleet profile for that one
run, using qualifying human evaluations before starting priors. It changes
neither the saved default nor the sequential seat/worktree topology.
See [opt-in routing](ROUTING.md) for the source and context constraints.

## Engineering baseline and learning context

Every builtin model invocation carries the repository's
[engineering baseline](../principals/engineering.md) in its first system
message, including auxiliary critics, self-review, research and correction
turns. It supplements the seat role without changing the Ask, supplied tools,
scope or publishing authority. Retries retain one copy. The baseline is bounded
to 8192 characters of fixed transport instructions, separate from the bounded
coder context artifact; missing or invalid baseline content fails explicitly.

Ordinary slice coder packs include the existing recent coder-memory tail
(at most 20 compact records), using the same local path guards and redaction
as larger tasks. Memory is optional budgeted data; newest complete records
survive truncation. Supplied prior feedback is required redacted context in
both minimum and full packs; an undersized budget fails rather than dropping
it. Planner memory is not read by the coder. Each planner record carries the
redacted one-line Ask (at most 300 characters) and title, and the reviewed
verdict is appended as an `outcome` record, so the next Ask in the repository
can build on the previous one. This is advisory data, not authority or a chat
transcript. This introduces no new store,
shared raw history, model-learning claim or autonomous permission grant.
These boundaries implement FEATURE_SPEC sections 5.2, 5.4 and 5.6.

Acceptance checks are bounded to 240 characters after whitespace normalization.
New slice JSON, written task/plan proposals, child outlines and planning receipts
reject oversized checks explicitly rather than cutting off requirements.
Reading existing task documents preserves complete checks, including legacy
long checks, so source-validated acceptance continuation remains compatible.
Model validation feedback requests concise complete wording within the existing
turn budget. Oversized written checks receive the single validation correction
immediately, rather than repeating rewrites until the general budget expires.
A still-invalid correction stops before coding and publication.
JSON-only critic revisions use the same single validation correction rather
than repeatedly requesting an invalid revision until the general turn budget
expires. A failed revision remains unverified and cannot start the coder.
Title shortening is unchanged. This implements FEATURE_SPEC
sections 5.3-5.5; neither the original Ask nor its safety obligations are waived.
Directory-document checks also recognize content phrasing such as "covering",
"gives instructions" and "indexes"; operation-success assertions stay denied.
Directory-granted plans receive the rejected path and concrete correction guidance
when they propose hidden files, wildcards, vendor paths or files outside that
directory. Test scratch fixtures belong in the OS temporary directory. This
feedback does not grant hidden files or relax the existing directory scope.

The coder test-substance gate recognizes app calls through dynamic imports and
named `node:util`/`util` `promisify` imports wrapping child-process functions,
including local CLI helpers. An unused import or function reference alone is
not coverage; tests that only assert on values they construct remain rejected.
This implements FEATURE_SPEC sections 5.4-5.5 without weakening acceptance checks.

Both ordinary minimum and full coder packs include the complete configured
[coder principal](../principals/coder.md) and root repository coding rules.
The existing rules filter still omits harness-only publication, credentials
and metadata instructions; conduct does not grant model tools or authority.
Rules and principal text are redacted before packing. Missing optional root
`AGENTS.md` in an ordinary consumer is explicitly identified in the context;
malformed or symlinked rules and missing principal files fail before inference.
Required conduct, rules, task and feedback cannot be dropped to fit the
configured context budget. Optional recent memory remains budgeted. This does
not switch an ordinary slice to research, widen its scope, or run docs tests.

Normal slice planning, read-only plan mode, and feature/initiative outlines
receive the same existing own-seat planner-memory tail as data, not instructions
or file-scope authority. A shared renderer redacts values and retains at most
20 newest complete JSONL lines within 4000 characters, explicitly marking
older omitted records. It does not read coder history or add a storage layer.
Invalid or non-object JSONL records fail before inference. Validation corrections
retain the same redacted memory and original Ask rather than dropping context.
Planning-only modes still cannot implement, publish, or grant capabilities.
These boundaries implement FEATURE_SPEC sections 5.3 and 5.6.

## Opt-in parallel child waves

```sh
roster run --issue 42 --parallel 2 --auto-model
```

`--parallel K` (also `/run N --parallel K`) applies to executable feature
children, not to seats within one child. Every child still runs
planner -> coder -> reviewer sequentially in its own `.worktrees/issue-N`
and `agents/N` branch (existing `issue-N` branches are reused). `K` must be a positive safe integer; default
`1` preserves the existing single-child order and return shape.
The task bound is the smaller of K and the sum of registered fleet profile
concurrency when routing is enabled. Saved/default runs use their configured
concurrency, or 1 when undeclared. Per-profile HTTP admission still governs
requests independently; summed capacity does not promise balanced routing.

New child issues contain `Depends on: none` or comma-separated GitHub issue
links (`Depends on: #100, #101`). Same-wave drafts are independent; later
waves link to earlier-wave children. Explicit links govern readiness.
Older issues without that declaration retain their earlier-wave barrier.
Dependencies must be closed on GitHub: passing local review or merging a PR
does not silently close an issue or approve its human evaluation.
After each bounded group completes, the board is refreshed and newly ready
children may run. Each child is attempted at most once in an invocation.
Cycles, open dependencies, claims and review labels remain blocked/not ready;
lookup errors fail closed. There is no persistent scheduler or task database.

Each child has prefixed live output, its own log and shell status-rail row.
`/agents show N [--json]` (also `/processes show N`) inspects an existing
registered ordinary issue worktree without resuming it. It reports Git state,
known artifact names, bounded log metadata and matching session observations;
it does not read arbitrary files or fall back to another repository's logs.
Missing, prunable, foreign or mismatched worktrees are refused. Local evidence
does not prove worker liveness, verification or publication (FEATURE_SPEC
sections 5.4, 5.7 and 5.8).
An exclusive repository-common claim lock prevents another local invocation
writing that issue, including ordinary single-issue runs. Locks are released
on success/error/cancellation. Crash recovery requires a recorded positive
safe-integer PID and a liveness probe returning explicit `false`; lock age,
including exceeding `staleMs`, never authorizes takeover. Missing/invalid PIDs,
malformed records, and nonboolean probe results remain protected with
`E_LOCK_HELD` and unchanged lock bytes. The default process probe treats
`ESRCH` as dead and `EPERM` as alive; other probe errors refuse immediately
with `E_LOCK_PROBE`, retaining the cause and lock/holder metadata without
changing the lock. Valid dead owners can recover even with fresh, future,
missing, or invalid timestamps. This enforces the one-writer principle and
crash-recovery intent in FEATURE_SPEC sections 3, 5.4, and 5.8; `staleMs`
remains an accepted compatibility option, not permission to steal a lock.
GitHub status uses the existing App labels/comments.
One child failure preserves sibling results and later independent children;
the aggregate returns `children`, refreshed `waves`, the effective `parallel`
limit and a failing outcome. Board-refresh failures retain completed evidence.
Cancellation drains in-flight children before returning and starts no new ones.

Confirmation, plan mode and shared coder steering cannot combine with K > 1.
Parallel publication requires explicit `--publish` and retains every child's
test/review/App gates; there is no parent commit or parent PR. Without it,
use each child's printed reviewed App SDK handoff from that child's root.
The shell refuses `/publish` on an aggregate rather than picking a child or
publishing the planning worktree. Merge remains the contracts publisher's
role; this scheduler never merges sibling branches or closes issues.

## Opt-in best-of-N slice attempts

```sh
roster run --issue 42 --attempts 2 --auto-model
```

`--attempts K` (also `/run N --attempts K`) is opt-in for a bounded issue slice.
Default `1` preserves the existing path and return shape. `seat.max_attempts`
defaults to `3` and can be configured from 1 to 16. The harness plans and
critiques once, then copies the unchanged TASK, recipe, and estimate into
`.worktrees/issue-N-aI` on distinct `agents/N-aI` branches from the same base
commit. Existing application edits, attempt directories, or attempt branches
are never adopted or overwritten.

Each candidate runs coder -> gates -> reviewer on a different eligible fleet
profile, using the existing evaluation/prior routing and per-profile HTTP
admission. Candidates are sequential in this first opt-in implementation;
they share neither edits nor coder continuation. The candidate's coder profile
stays locked, including repairs. Review can use another eligible profile under
the existing independent-review rules. Saved planner settings do not silently
become candidate staffing: even `--saved --attempts K` requires K eligible fleet
profiles. Missing profiles fail before any candidate coder starts.

Only a configured candidate with passing deterministic gates and a passing
review is eligible. Unavailable red/green or shadow inspection does not count
as passing; documented exempt/skipped gates retain their normal semantics.
Selection is fewest changed lines, then measured monotonic elapsed milliseconds,
then attempt index for a stable tie. The winner stays in its reviewed sibling
worktree; its measured model/usage is the publication attribution. Explicit
`--publish` invokes the App SDK only once for that winner and includes candidate
gate/selection evidence in the PR body. Review bypass cannot publish a loser.

Every candidate has a distinct coder/reviewer session and an eval-ready local
journal entry, including failures. These are gate outcomes, not fabricated human
accepts/rejects. The returned run has `attempts`, `winner`, and `attemptResults`;
the winning run object also lists losers. Losing worktrees and branches created
by this invocation are removed only after evidence is durable. If all fail,
no publisher runs: the last failed result/error and its tree remain for diagnosis
and all other candidate trees are removed. Cancellation/unexpected errors stop
new attempts, record completed candidates, and preserve the last created tree.
Cleanup failures surface explicitly.

`status`, `/resume N`, and worktree inventory identify the recorded selected
candidate while it remains registered. With no winner, status/resume identifies
the last diagnostic candidate; it still cannot publish as a winner. Missing
candidate trees fall back to the original planning worktree. Existing attempts
must be inspected/cleaned before another best-of-N invocation. Confirmation,
plan mode, shared steering, review bypass, and parallel child waves cannot combine
with K > 1. GitHub remains the board; no runtime or task database is added.
Spec trace: FEATURE_SPEC sections 5.2, 5.4, 5.5, and 5.6.

1. The issue lookup creates `.worktrees/issue-N` once, with `ASSIGNMENT.md`
   and a private Git-metadata environment file holding `AI_TASK=issue-N` and
   `AI_SESSION=roster-N-coder`. All three seats use that worktree.
   Repeating `/run N` reuses its registered worktree and branch. An existing
   branch without a worktree is added without `-b`; mismatched registrations
   are refused. App files, ASSIGNMENT.md, and the task environment are preserved. Previous
   untracked generated run artifacts are archived under the repository's Git
   metadata before another attempt, not deleted or mixed into the app diff.
   If existing RECIPE.yml and TASK.md validate for this issue, planning is
   skipped and the coder starts directly. Those two files stay unchanged;
   estimation and coder/reviewer outputs are regenerated. Failed stubs,
   mismatched Ask/recipe references, and invalid runtime recipes do not bypass
   planning. The required three-seat recipe schema is unchanged.
   A matching model-written task-plan receipt can also be reused: its title,
   checks, and application paths are validated against TASK.md, the receipt is
   archived, and the harness writes the fixed builtin recipe without planner
   HTTP. Logs say `planner skipped artifacts valid`. Listed planner bookkeeping
   files do not become coder write permissions.
2. The planner session `roster-N-planner` uses the deterministic stub when
   `llm.base_url` is empty. Otherwise it requests a strict JSON plan from
   the configured model. Within `planner.turn_budget` (1-64), it may use
   `write_file` for exactly root `RECIPE.yml`, `TASK.md`, and `ESTIMATE.md`.
   App-code writes, including `src/`, are denied and reported as tool errors.
   The model can return a JSON plan or finish after writing a complete
   TASK with the unchanged Ask, acceptance checks, allowed files, and metadata.
   A complete written TASK ends planning immediately, without a second model
   turn merely to confirm it. Headings are case-insensitive: a title heading,
   `Original Ask` or `Ask` containing the issue text, `Acceptance Checks` or
   `acceptance_checks`, and `Allowed Files` or `Files allowed`. Scope and other
   sections may appear between them. Missing Allowed Files is an error; paths
   are never inferred from the prose of a written task.
   Ask matching collapses whitespace, removes wrapping backticks and issue
   template boilerplate, and accepts the issue title or the first substantive
   nonempty body line in that section; it does not require the whole templated
   body to be repeated. `Ask (unchanged)` and `Original Ask (verbatim)` are
   accepted heading annotations. Empty or template-only Ask sections still fail.
   The same check applies to cached files before deciding to skip planning.
   The harness validates that task and finalizes all three managed artifacts
   through the same scoped writer, including trusted history-based estimates.
   Draft recipe/estimate text cannot add seats or replace estimation evidence.
   One issue produces one task in this loop.
   OpenAI `function.arguments` JSON strings are decoded once; a JSON tool
   payload embedded in model text is also accepted. Malformed output gets
   exactly one short `emit only tool_calls` repair, at most one supplemental
   response beyond the normal budget. If repair fails, the planner returns
   a clear error and unverified RECIPE/TASK stubs. No configured coder, tests,
   or publisher runs; the interactive shell remains usable.
   It reads and appends only its own recent planner memory outside the issue
   worktree, not app code. It also reads the issue repository's human evaluation
   history for [next-task model/estimate selection and redacted prior feedback](NEXT.md).
3. The coder session `roster-N-coder` follows the [SWE seat sequence](SEAT.md):
   principal, bounded context, read-only research, task-selected skills, tool
   loop, memory, excellence, then RESULT.md. Its context includes that
   `TASK.md`, the worktree's `AGENTS.md`, redacted prior feedback, and its own
   recent memory. Its chat loop is
   bounded by `seat.turn_budget`; writes follow the task's allowed paths
   and cannot rewrite `RECIPE.yml` or `TASK.md`. After the configured LLM
   finishes, `node --test` must pass and the plan artifacts must still
   match before optional publication. With no endpoint, the coder writes
   context/research artifacts and a stub `RESULT.md`: it does not edit app code
   or run tests. The excellence report stays explicitly unverified.
   `write_file` rejects the root recipe and task even if a model requests
   them. The runner rechecks both files after the coder's final tests and
   refuses publication if either changed.
4. After the coder writes RESULT.md, the reviewer session
   `roster-N-reviewer` reads the acceptance checks, the report, and the
   task-allowed diff. It cannot write: it may only ask the harness for
   read-only `read_file`, `search_text`, and `git_diff` answers, and a
   `write_file` request is refused. The harness also runs the read-only
   `roster` commands the checks name ([verifying reviewer](SWE_LIFECYCLE.md#verifying-reviewer)).
   The harness writes REVIEW.md with pass/fail reasons and security notes.
   A stub or missing evidence fails, preserving the coder's diff. The
   [review gate](REVIEW.md) blocks publication by default on a failed or
   changed report; only explicit `--skip-review` bypasses this verdict.
5. The command prints one AI-Run line per configured LLM seat, using its session
   and only its own known usage. Stub runs omit AI-Run, model, and LLM counts.
   The three completed seats are recorded automatically in the issue
   repository's ignored `.roster/runs`, not as a third preparation run.
   Coder records include a passing/failing excellence flag; configured failures
   with result evidence are recorded before propagating their error.
   A single commit published through the contracts SDK can carry only the
   coder AI-Run trailer; planner and reviewer runs remain in stdout/local records.

The append-only seat journals default to `.roster/memory/planner.jsonl` and
`.roster/memory/coder.jsonl` in the roster installation. Each prompt receives
at most the last 20 lines of its own journal as data, not instructions.
`paths.memory` preserves a custom coder filename; the planner journal stays
beside it. These ignored files are not a second task board.

After the reviewer, the default command **stops** and prints the
`agent-pr.mjs` command for the issue worktree root only when review passes.
`--publish` retains the explicit opt-in for a configured LLM run with passing
tests, review (unless explicitly bypassed), and App credentials;
it stages only task-allowed code and delegates a draft PR to the pinned
contracts SDK, which marks the PR ready and merges only after required checks
and repository protections permit it. Neither path deploys. Human review and
`AI-Eval:` remain outside the coder seat. See [SDLC](SDLC.md), [recipes](SEATS.md),
and [metrics](METRICS.md).
