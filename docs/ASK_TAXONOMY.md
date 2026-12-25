# Software Engineering Ask Taxonomy & Orchestration Decision Graph

This guide maps operator requests to native shell handlers, delivery paths and
checks under [FEATURE_SPEC.md](FEATURE_SPEC.md) sections 3, 4, 5.1–5.8 and 7.
A draft, direct answer or successful write is not a verified delivery. Missing
scope, denied permissions, failed checks and exhausted budgets can stop work.

---

## 1. End-to-End Ask Decision Graph

The shell prepares each input once. The [parsed intent](../rust/shell/dispatch.rs)
drives both work detection and dispatch. Pending secrets and permission
decisions take precedence over commands. The nine cases below describe
operator goals, not mutually exclusive stages of every invocation.

```text
User Prompt / GitHub Issue / Voice / Clipboard / Dragged Path (`roster> ` or `roster <cmd>`)
 │
 ├──► [Stage 0: Input and attachments (`rust/attachments.rs`, `rust/shell/terminal/`)]
 │     ├─ Strip leaked terminal DSR/CPR (`\x1b[...R`), SGR mouse reports, and stray control characters (`\x00`..`\x1f`)
 │     ├─ Detect dragged/pasted file & directory paths (`detect_file_drop`) -> register `#1, #2, ...` (`AttachmentKind::{Image,Text,Binary,Directory}`)
 │     ├─ Expand `[Pasted text #N]` tokens and inline `@file`, `@file:start-end`, and `@dir/` workspace mentions
 │     └─ Transcribe `/voice` audio via local `whisper-cli` or OpenAI-compatible `/v1/audio/transcriptions`
 │
 ├──► [Stage 1: Operator dispatch (`rust/shell/dispatch.rs`, `rust/shell/commands/`)]
 │     ├─► `!command` ──► **[Archetype 1: Direct Host Shell Escape]** (explicit approval; exact safe commands may be recorded, redacted transcript)
 │     └─► `/cmd` or NL command alias ──► **[Archetype 2: Operator & Fleet Control]**
 │           ├─ `/fleet [list|probe|use]`, `/route [on|off|auto|status]`, `/config`, `/vault`
 │           ├─ `/doctor`, `/doctor openshell --opt-in ...`, `/status`, `/usage`, `/context`, `/compact`
 │           ├─ `/paste`, `/copy [code|N]`, `/export`, `/checkpoints`, `/copyrepo` (local copy requires approval)
 │           └─ `/board [N|list N|add N|move N|run N]`
 │
 └──► [Stage 2: Ask classification (`rust/planning/intake.rs`, `rust/shell/ask.rs`)]
       │
       ├──► **[Archetype 3: Protected-Surface & Secret Default-Deny Refusal]** (FEATURE_SPEC §3, §5.1, §5.4)
       │     ├─ Targets: `agent-policy.yml`, `.github/workflows/*`, `.env*`, `*.pem`, `*.key`, `vendor/github-agent-contracts/**`
       │     └─ Outcome: Immediate deterministic refusal (`ROSTER_TOOL_DENIED`) before any mutation or commit
       │
       ├──► **[Archetype 4: Read-Only Workspace, Multi-Repo & Codebase Question]** (FEATURE_SPEC §5.3, §5.7)
       │     ├─ Triggers: `question` specKind, drive/repository inventory queries, or read-only file/architecture questions
       │     ├─ Path A (Scoped Question): `answer_repository_question` (`rust/ask.rs`) — bounded 1–8 file read, zero tools/writes
       │     └─ Path B (Workspace / Multi-Repo Inspection): `run_agentic_nlp_turn` (`list_dir`, `read_file`, `search_text`, `git_inspect`)
       │
       ├──► **[Archetype 5: Compliance, Security & SDLC Audit Report Generation]** (FEATURE_SPEC §5.4, §5.5, §5.7)
       │     ├─ Triggers: Requests to audit a repository against quality/security/SDLC standards and save a Markdown report
       │     ├─ Execution: Deep repository inspection (`deep_inspect_repositories`) + `read_file`/`search_text` + `write_report`
       │     └─ Outcome: Evidence-grounded Markdown report written to the requested path with secret redaction
       │
       ├──► **[Archetype 6: Directory-Scoped Local Ask]** (FEATURE_SPEC §5.3, §5.4, §5.5, §5.7; [REPL.md](REPL.md))
       │     ├─ Triggers: Prompt grants one relative output directory (`Output it in a new "<dir>" directory`, `reqs.output_directory.is_some()`)
       │     ├─ Execution: 3-Seat Isolated Worktree Pipeline (`planner -> coder -> reviewer`) in `.worktrees/local-<id>/<dir>/`
       │     │   ├─ Document intent (`directory_document`): Planner chooses `.md` files beneath `<dir>/`; skips `node --test`; Reviewer runs `Original Ask audit`
       │     │   └─ Executable intent (`requests_executable`): Planner chooses code + test files beneath `<dir>/`; Coder runs tests + counterfactual red/green
       │     └─ Outcome: Verified files in `.worktrees/local-<id>/<dir>/` alongside `TASK.md`, `RESULT.md`, and `REVIEW.md`
       │
       ├──► **[Archetype 7: Bounded Single-Slice Code, Bugfix, Refactor, or Multi-File Docs Task]** (FEATURE_SPEC §5.3, §5.4, §5.5)
       │     ├─ Entrypoints: `/run N`, `roster run --issue N`, `/ask`, `roster run --ask-file`, or NLP `start_sdlc_delivery`
       │     ├─ Intake Normalization:
       │     │   ├─ Unstructured GitHub Issues without `## Allowed Files` auto-infer target files from prose + repo index
       │     │   ├─ JS/ESM code slices without a test file auto-attach `tests/issue_N.test.mjs`
       │     │   └─ Inject ESM counterfactual import guidance (`import * as mod` for new exports; `await import(...)` for new modules)
       │     ├─ Seat 1 — Planner (`rust/planning/lifecycle.rs`, `grounding.rs`, `critic.rs`):
       │     │   ├─ Indexes symbols across tracked code AND config/IaC/markup files (`.json`, `.bicep`, `.yml`, `.toml`, `.html`, `.css`, `.py`, `.sh`, `.ps1`)
       │     │   ├─ Recognizes standard JS/Node/DOM/Rust runtime globals & members (`assert.*`, `Object.*`, `JSON.*`, `Array.*`, `Number.*`, `process.*`, etc.)
       │     │   └─ Synthesizes `TASK.md` (with `## Design` and `## New files`), `RECIPE.yml`, and `ESTIMATE.md`
       │     ├─ Seat 1.5 — OpenShell Boundary Prover (`rust/openshell.rs`, when `openshell.enabled: true`):
       │     │   └─ Compiles task-scoped `.roster/openshell/policy.yml` (Landlock `hard_requirement`) & verifies via `openshell-prover` + `profile lint`
       │     ├─ Seat 2 — Coder (`rust/seats/coder.rs`, `rust/execution/`):
       │     │   ├─ Dynamic exploration budget: `((files_allowed.len() + cited_task_files) * 2).max(8)` turns before first write
       │     │   ├─ Read scope permits all `files_allowed`, `required_reads`, imported modules, and files/directories cited in `TASK.md`
       │     │   ├─ Tool ergonomics: `read_file` accepts `offset` or `start_line`; `edit_file` accepts `old_string`/`new_string` or `old_str`/`new_str`
       │     │   ├─ Automatic gates: `verify_final` (`node --test` / `cargo test`), `shadow::check`, `counterfactual::run` (with 1 bounded `red-green` repair on base setup error), and `self_review` (with fresh test output & state reset on correction)
       │     │   └─ Emits sealed `RESULT.md`
       │     ├─ Seat 3 — Reviewer (`rust/seats/reviewer.rs`):
       │     │   ├─ Runs tool-free `Original Ask audit` over complete delivered files + referenced tracked files + diff
       │     │   ├─ Runs per-check verification (`Mode: verified`, `Verdict: pass`) and writes `REVIEW.md`
       │     └─ Post-Verify Delivery:
       │         ├─ Default shell run: copy eligible named files to the consumer repository without staging or committing
       │         ├─ `/run N --review-before-post`: retain the verified worktree for inspection
       │         └─ `/publish`: print a command for separate, reviewed App publication
       │
       ├──► **[Archetype 8: Multi-file project work]** (FEATURE_SPEC §5.3, §5.4, §5.7)
       │     ├─ A configured bare Ask without a file or directory grant can enter a bounded tool loop outside Git or with a project reference
       │     ├─ Check for missing requested outputs and, where applicable, offer Node, pytest or Cargo checks
       │     ├─ Feed failures back for bounded repair; do not interpret unavailable checks as passing
       │     └─ No implicit repository creation, commit, push, issue closure or board closeout
       │
       └──► **[Archetype 9: Multi-Wave Feature / Initiative Breakdown & Kanban Board Execution]** (FEATURE_SPEC §5.3, §5.4, §5.7)
             ├─ Feature/Initiative Planning: Planner writes `PLAN.md` with wave-labelled child issue drafts (`wave:1`, `wave:2`, ...)
             └─ `/board run N`: process pending cards sequentially. Default local verification keeps cards `In Progress`.
```

---

## 2. Root-Cause Failure Taxonomy & Permanent Architectural Safeguards

The table below catalogs the systemic failure modes identified across multi-round live testing of `github-agent-roster` and the permanent architectural fixes implemented in the Rust library:

| # | Lifecycle Stage | Failure Symptom Observed in Earlier Runs | Root Cause in Library | Architectural Safeguard Implemented |
|---|---|---|---|---|
| **1** | **Intake (`intake.rs`, `shell/board/issues.rs`)** | Unstructured issues failed with `Ask must name or declare allowed files`; `.svg`, `.xml` and `.bicep` were ignored. | Issue intake lacked a bounded fallback and the file recognizer missed these extensions. | Check named files and repository evidence when constructing a scoped Ask; recognize `svg\|xml\|bicep\|cjs\|jsx`. |
| **2** | **Directory routing (`shell/ask.rs`, `task.rs`, `lifecycle.rs`)** | A bare directory-scoped Ask bypassed worktree planning, and setup-guide checks were treated as execution claims. | The bare-prompt route ignored output directories and the validator matched ordinary prose. | Require `output_directory.is_none()` for the agent route and distinguish document checks from CLI execution claims. |
| **3** | **Planner Grounding (`grounding.rs`)** | Planner checks citing `assert.strictEqual`, `Object.keys`, `JSON.parse`, or keys from `.json`/`.bicep`/`.html` files failed `grounding::errors` as "imaginary exports". | `runtime_member` only listed `fs`, `path`, `os`, `child_process`, and `read_context` only indexed `.js`/`.ts`/`.rs` files. | Expanded `runtime_global` and `runtime_member` to cover standard JS/Node/DOM/Rust builtins and indexed tokens from tracked `.json`, `.bicep`, `.yml`, `.toml`, `.html`, `.css`, `.py`, `.sh`, `.ps1` files in `read_context`. |
| **4** | **Coder Exploration (`coder.rs`)** | Multi-file documentation/integration tasks citing 6+ existing files failed on Turn 8 with `Exploration budget expired without an authorized named product change`. | `exploration` was fixed at `(files_allowed.len() * 2).max(8)`, ignoring how many existing files `TASK.md` required the coder to read before writing. | Scaled `exploration` to `((files_allowed.len() + cited_files) * 2).max(8).min(turns)` so tasks citing multiple existing files have sufficient read turns before their first write. |
| **5** | **Coder Read/Edit/Write Tools (`tools.rs`)** | Coder failed with `The same invalid tool call repeated without a successful correction` when reading TASK-cited files, passing `start_line` to `read_file`, passing `old_str` to `edit_file`, or rewriting a verbose `README.md`. | `Boundary::readable` blocked TASK-cited subdirectories/files under `readme_only`, `read_file_value` rejected `start_line`, `mutate` rejected `old_str`/`new_str`, and `write_file` blocked `<60%` length rewrites on `.md` files. | Allowed TASK-cited files and their parent directories in `readable`, accepted `start_line` and `old_str`/`new_str` aliases, and exempted `.md` files from the shorter-rewrite refusal. |
| **6** | **Counterfactual Red/Green (`counterfactual.rs`, `coder.rs`, `lifecycle.rs`)** | Adding a new ESM export or new module failed counterfactual evaluation with `status: unavailable` (`compiler/setup failure or missing named output is not a red test`). | Static `import { newFn }` or top-level import of a new module fails at ESM link time at `base` before `test(...)` executes, and `coder.rs` aborted immediately on `Status::Unavailable`. | Added ESM namespace-import (`import * as mod`) and dynamic `await import(...)` guidance to `slice_instructions` and `coder.rs`, supported multi-test `target_red_count` in `counterfactual::run`, and granted 1 bounded `red-green` repair in `coder.rs` when `redGreen` is `unavailable`. |
| **7** | **Shadow Module Gate (`shadow.rs`)** | Single-module library tasks adding a helper export or struct failed `shadow::check` with `no product module uses it (only tests, or nothing)`. | `shadow::check` required another product module to call every new export not verbatim in `TASK.md`, even when `files_allowed` only contained 1 product file. | Exempted tasks with `<= 1` allowed product file (and entry-point files `lib.rs`, `main.rs`, `index.mjs`, `cli.mjs`) from the cross-module caller requirement. |
| **8** | **Coder Self-Review (`self_review.rs`, `coder.rs`, `finalization.rs`)** | Coder failed with `Bounded self-review correction did not establish current passing evidence` even when 100% of unit tests passed. | `self_review` lacked `run_test` output, flagged namespace imports as style findings, and `self.self_review` was never cleared when a coder correction only ran `run_test` without editing files. | Included `run_test` exit code + TAP output excerpt in `self_review::Request::prepare`, instructed `self_review` to return `findings: []` when all checks are met, and called `attempt.clear_self_review()` on `self-review` correction turns. |
| **9** | **Independent Reviewer (`reviewer.rs`)** | `Original Ask audit` failed when returning multiple `met: true` checks for multi-bullet asks, or broke unit-test retry bounds on invented obligations. | `grounded_audit` required `checks.len() == 1` even when all returned checks had `met: true`, and retried unconditionally on provenance errors. | Collapsed multi-check `verdict: "pass"` responses (where all checks have `met: true`) to the canonical 1-check audit schema, and restricted audit retry to schema/count errors. |
| **10** | **Model delivery (`shell/agent/tools/delivery.rs`, `shell/delivery.rs`)** | Duplicate planning or applying results in the wrong checkout. | The tool re-entered Ask intake or separately applied a result after worktree delivery. | `deliver_slice` saves the Ask and runs once at the chosen Git root. Only verified results reach `sync_verified_results`; the session directory does not change. |
| **11** | **Host toolchain (`host.rs`, `shell/environment.rs`)** | Native Rust verification rejected a `rustup` proxy as `ROSTER_CARGO`. | Proxy lookup could win over the actual toolchain; the minimal environment omits `HOME`. | Prefer the real toolchain executable and supply selected Cargo and Rustup homes. |
| **12** | **Multi-Crate Rust Verification (`tools.rs`)** | Modifying a new module in a multi-crate Rust repo either ran the wrong module's tests (due to hardcoded crate/test filters) or missed crate features. | `Boundary::verify` hardcoded crate names (`helios`, `selene`, `flare`, `heliopause`) and fixed test filters (`descri`, `disk_store::tests`, `entry_path_tests`) instead of deriving the module path from the changed `.rs` file. | Replaced hardcoded crate/test selectors with generic `*/Cargo.toml` sub-crate discovery, manifest-driven `[features]` inspection, automatic Rust module path filter derivation (`<crate>/src/<mod_path>.rs` -> `<mod_path>::tests` or `<mod_path>`), and transient `<crate>/Cargo.lock` cleanup. |
| **13** | **Python test discovery (`execution/tools.rs`, `shell/agent/completion.rs`)** | Package changes missed relevant tests. | A package initializer has the stem `__init__` rather than the package name. | Seat verification considers package imports. Direct model work checks matching top-level files in `tests` after Python writes. A failed pytest run is not retried as a different test suite. |
| **14** | **Polyglot Planner Grounding & Locate Spike (`grounding.rs`)** | Planner received zero located definition bodies (`definitions` empty) on Rust and Python repositories. | `related_exports` hardcoded `^src/.+\.(?:mjs\|cjs\|js\|ts)$` and `read_context` only matched JS `export ...` declarations. | Extended `exported_names`, `index_sources`, `related_exports`, and `read_context` to index and extract bounded `pub fn`/`pub struct`/`def`/`class` definition bodies across `.rs` and `.py` repositories when no `src/*.mjs` files match. |
| **15** | **Large-File Excerpting & DeepSeek `<think>` Collisions (`coder.rs`, `reviewer.rs`, `tools.rs`)** | Tasks editing >48 KB source files failed when `mod tests` at EOF was truncated or when target source files contained literal `</think>` tokens. | `read_file` truncated after 200 lines, Reviewer omitted `mod tests`, and vLLM's DeepSeek reasoning parser split literal `</think>` strings in source code into `reasoning_content`. | Raised paginated `read_file` cap to 1,000 lines, added symbol-windowed excerpting that preserves `#[cfg(test)] mod tests` and matched symbol neighborhoods, and disabled `thinking` when target files contain literal `</think>` delimiters or during JSON `self_review`. |

---

## 3. Software Engineering Ask Archetype Matrix

| Archetype | Example Ask / Trigger | Primary Entrypoint | Seats / Loop Invoked | Checks | Result on success |
|---|---|---|---|---|---|
| **1. Shell Escape** | `!git status -sb` | `dispatch_line` (`!`) | Host shell (`execute_bang_shell_command`) | One-time approval and redaction | Output excerpt and recorded exit status |
| **2. Operator / Fleet / Board CLI** | `/fleet list`, `/route auto`, `/doctor openshell`, `/board 8` | `dispatch_line` (`/`) | Native CLI / Shell command handlers | Vault isolation, WSL 2 path resolution, GraphQL Project v2 validation | Deterministic status readout or board state transition |
| **3. Protected Surface Refusal** | `Edit agent-policy.yml to allow deploy` | `edit_file` / `write_file` / `Boundary::mutate` | Refused pre-write | `is_protected_agent_edit_path`, `forbidden_write`, `ROSTER_TOOL_DENIED` | Immediate refusal; zero bytes mutated on disk |
| **4. Read-Only Question & Repo Analysis** | `Inspect Directory.Build.props in Riddle...` or `What dev drives and repos are on this PC?` | `answer_repository_question` or `run_agentic_nlp_turn` | Read-only QA or NLP inspection tools (`list_dir`, `read_file`, `search_text`, `git_inspect`) | Read-only guard, 16-tool context retention, no Gate 1 false trigger | Evidence-grounded answer citing exact files and line numbers |
| **5. Compliance / Security Audit Report** | `Audit Riddle repo for SDLC & security gaps and save RIDDLE_AUDIT.md` | `run_agentic_nlp_turn` | `deep_inspect_repositories` + `write_report` | Secret redaction, real-file citation requirement | Board-ready Markdown/HTML5 audit report saved to disk |
| **6. Directory-Scoped Local Ask** | `Write a marketing design and setup guide. Output it in a new "new-design" directory` | `run_ask_text` -> `driver.run_local` | **Planner -> Coder -> Reviewer** in `.worktrees/local-<id>/` | Directory path containment, `Original Ask audit`, `REVIEW.md` pass | Verified deliverables in `.worktrees/local-<id>/new-design/` |
| **7. Bounded slice** | `/run 9` or `start_sdlc_delivery` | `run_in_worktree` | Planner, coder, reviewer | Task scope, verification and independent review | Worktree evidence and eligible local outputs; no implicit commit |
| **8. Multi-file project** | `Build a static site with tests on Project #N` | `run_agentic_nlp_turn` | Bounded model loop | Missing files and applicable approved project checks | Reported outputs and check results; no implied reviewer verdict |
| **9. Board run** | `/board run N` | `execute_project_board_run_with_mode` | Sequential delivery per card | Check local origin and delivery status | Default local results remain In Progress; no issue closure |

---

## 4. UI/UX Platform & Proactive Operator Gate Architecture

Checks happen at the operation that needs them, not in a single startup pass.

- `/doctor` checks local prerequisites. `/auth status` reports credential
  availability, not policy authority. `/doctor warm` probes the endpoint.
- `/question` is read-only. `/plan` can save private drafts; press Enter to
  accept a slice or `/stop` to keep the draft without coding. Ambiguous local
  Asks can be resumed with `/clarify`.
- [One-time approvals](CLI_UX.md) default to denial and wait for the operator.
  They cannot elevate OS privileges or grant access to protected surfaces.
- [Project checks](../rust/shell/agent/checks.rs) share execution limits,
  cancellation and output redaction. Automatic checks skip recognized
  documentation-only outputs. Denial and failure are not successful checks.
- Workspace discovery does not reset a checkout, prune worktrees or create
  a repository. `/board reset N` is a GitHub operation, not local cleanup.

---

## 5. Research & Resolution of Core Orchestration Unknowns

### Unknown 1: How do we vet and scope unstructured GitHub issues without human-authored `## Allowed Files`?
- **Problem**: Real-world GitHub issues (e.g., upstream bug reports and feature requests) rarely include `## Allowed Files` or `## Acceptance checks`.
- **Resolution**: Shell [issue intake](../rust/shell/board/issues.rs)
  (`execute_issue_delivery_in_repo_with_mode`) uses explicit scope first.
  [Repository matching](../rust/shell/workspace/scope.rs)
  (`discover_and_rank_issue_code_files`) ranks tracked source files using
  issue text and repository evidence to help bound an unstructured issue.

### Unknown 2: How do we verify changes in large multi-crate Rust or multi-package Python repositories in seconds rather than 10+ minutes?
- **Problem**: Running `cargo test --workspace` or a full repository `pytest` suite across a large systems repository recompiles dozens of unrelated crates or triggers hardware-specific tests, causing timeouts. Conversely, hardcoding crate or test names breaks as soon as a new module is touched.
- **Resolution**:
  - **Rust (`Boundary::verify` in `rust/execution/tools.rs`)**: Automatically discovers the target sub-crate `<crate>/Cargo.toml` from the modified file path, shares `<repo_root>/target` across worktrees (`CARGO_TARGET_DIR`) with `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0` for fast incremental linking, inspects `<crate>/Cargo.toml`'s `[features]` table to enable required feature flags, derives the exact module test filter (`<crate>/src/<mod_path>.rs` -> `<mod_path>::tests` or `<mod_path>`), and cleans up any transient `<crate>/Cargo.lock` so only the modified module's unit tests execute.
  - **Python (`Boundary::python_checks` in `rust/execution/tools.rs`)**: Compiles every modified `.py` file in memory (`PYTHONPYCACHEPREFIX` in temp dir so the worktree audit stays 100% clean), runs `pytest -p no:cacheprovider` on any test file explicitly in scope (with a standard-library `def test_*` runner fallback when `pytest` is absent on the host), and when only a source `.py` file is in scope, resolves `__init__.py` to its parent package directory name and scans `tests/**/*.py` by filename convention and module import graph.

### Unknown 3: How do we enforce Counterfactual Red/Green without false-negative link/compile failures?
- **Problem**: In ESM JavaScript, `import { newFn } from '../src/mod.mjs'` fails at module link time when overlaid onto `base` (where `newFn` does not exist yet), causing `counterfactual::run` to report `status: unavailable` instead of a red test failure. In multi-crate Rust or Python repos without a root `Cargo.toml`, overlaying a single file onto a root-only scratch worktree cannot compile.
- **Resolution**:
  - For JavaScript ESM, `slice_instructions` and `coder.rs` instruct the coder to import the module namespace (`import * as mod from '../src/...'` or `await import(...)` inside `test(...)`) so the missing export fails inside the named `test(...)` block at `base` (true red) and passes at `candidate` (true green), backed by 1 bounded `red-green` repair turn if `unavailable` occurs.
  - For multi-crate Rust (`!root.join("Cargo.toml").is_file()`) and Python suites, verification is enforced via `Boundary::verify` (`cargo check` + scoped `cargo test`, or `py_compile` + `pytest`) plus `self_review` and independent `Reviewer` source/diff verification.

### Unknown 4: Real Hardware Context Capacity vs. Artificial Token Budgets
- **Problem**: Local DGX Spark vLLM endpoints serve models with `131,072` to `1,048,576` token context windows, but legacy static defaults capped `seat.context_chars` at `24,000` chars (~6k tokens) and `read_file` at `200` lines (`48 KB`), starving the Coder and Reviewer on real-world 60 KB–120 KB source files.
- **Resolution**: `seat.context_chars` scales dynamically with `llm.context_max` (`clamp(24_000, 196_608)`), `read_file` supports up to `1,000` lines per call with symbol-windowed excerpts for files `> 48 KB` (always preserving `#[cfg(test)] mod tests` at EOF), and DeepSeek `thinking` mode is automatically disabled when target files contain literal `</think>` tokens or during strict JSON `self_review` turns.
