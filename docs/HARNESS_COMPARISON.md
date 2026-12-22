# AI Agent Harness & CLI Comparison Matrix

Canonical benchmark reference for **github-agent-roster** against leading AI coding CLIs and multi-agent orchestration harnesses. Use this catalog when evaluating feature parity, designing CLI UX upgrades, or verifying safety invariants against [FEATURE_SPEC.md](./FEATURE_SPEC.md).

## Tracked Reference Harnesses (10)

1. **Claude Code** (Anthropic)
2. **OpenAI Codex CLI** (OpenAI)
3. **GitHub Copilot CLI** (GitHub)
4. **Hermes Agent** (NousResearch)
5. **Cursor CLI** (Anysphere)
6. **Gemini CLI** (Google)
7. **OpenCode V2** (Anomaly)
8. **Google Antigravity** (Google)
9. **Amp** (Sourcegraph)
10. **Goose** (Block / AAIF)

## Capability Matrix

| Capability Pillar | Leading Field Reference | Roster Implementation (Waves 24–49) | Spec Link |
|---|---|---|---|
| **Working Status & Telemetry** | Claude `Ctrl+O` detail toggle & statusline; Codex grouped activity; Windows Terminal `OSC 9;4` progress | Pinned live dock, `● PLAN › ○ RUN › ○ VERIFY` pipeline, native `OSC 9;4` taskbar progress + `OSC 0` dynamic title, 25s stall watchdog, live tool/token counters (honest `unknown` when unmeasured), `/status`, `/insight`, `/watch` | § 5.6, § 5.7 |
| **Failed States & Recovery** | Gemini fallback consent & reset hints; Claude ordered fallback models; Copilot external-edit rollback guard | 10-category failure taxonomy, red `✗ FAILED` & amber `⊘ CANCELLED` cards, `/incidents [list\|stats\|export\|clear]`, `/why [ID]`, `/fleet failover`, `/fleet reset`, `/retry [#N] [--failover] [--model M] [--with HINT]`, instant `0.16s` `Ctrl+C` | § 5.4, § 5.8 |
| **Clarifications & Ambiguity** | Hermes `clarify` options + custom text + timeout; Claude `AskUserQuestion` + previews; Codex `request_user_input` `Tab` note + unanswered guard; LangGraph durable interrupts | Multi-question repo-grounded + LLM-dynamic wizard, `(Recommended)`, smooth `Other` custom input, `Space` multi-select, `Tab` note, `why` rationale, `preview` scope/impact card, non-destructive `investigate`/`discuss`, per-question `decide` (`agent_decided`), Codex unanswered guard, durable `.roster/clarify-inbox.json` (`defer` + `? N inbox`), reusable repo presets (`/clarify preset`), `/clarify export`, agent `ask_user` tool | § 5.3, § 5.7 |
| **Queued Asks & Steering** | Copilot `Enter` steer vs `Ctrl+Q` queue; Codex `Enter` steer vs `Tab` queue + separate steer/queue state | Mid-run `Enter` steer + `Tab`/`/q` queue, `[HIGH]`/`[LOW]` priority, conditional `[ON-SUCCESS]`/`[ALWAYS]` policies with auto-pause on failure, `/queue edit\|move\|swap\|dup\|step\|run-all\|export\|import`, live next-Ask dock preview, durable `.roster/queue.json` | § 5.7 |
| **Sub-Agents & DAGs** | Goose concurrency cap + auto-queue; Claude worktree-isolated subagents & peek/attach; OpenCode V2 per-agent telemetry; Hermes `output_schema` handoff | `/agents top\|tree\|spawn\|after\|wait\|logs\|summary\|kill\|clean`, concurrency cap `/agents limit` with `"queued"` slot waiting, per-agent token/duration telemetry, linked `/agents retry --profile\|--model`, `/agents send\|inbox\|broadcast`, safe dry-run `/agents merge [--apply]` | § 5.2, § 5.4 |
| **Fleet Tasking & Distribution** | OpenRouter latency/cost/throughput routing; LiteLLM cooldown circuit breakers; Hermes profile lanes | Multi-GPU fleet profiles, `/fleet health\|status\|board\|balance\|route\|explain\|budget\|failover\|reset`, `/distribute --strategy fanout\|race\|consensus\|pipeline\|map-reduce`, `/fleet compare` scorecard + `/fleet judge` advisory synthesis, local hardware first | § 5.2, § 5.6 |
| **Permissions & Approval Cards** | Claude `/permissions` (`deny > ask > allow`, typed rules); Codex `--sandbox` + ExecPolicy (`forbidden > prompt > allow`); Copilot `--allow-tool`/`--deny-tool`; Hermes once/session/always/deny | Strict `deny > ask > allow` with immutable managed denies (`agent-policy.yml`, `.github/workflows`, `.env`, `*.pem`, `*.key`, destructive wipes), `/permissions status\|prompt\|auto\|sandbox\|allow\|deny\|test\|explain\|dirs\|reset`, interactive `[y]` once / `[s]` session / `[a]` always (rule preview) / `[n]` deny card | § 3, § 5.1, § 5.4 |
| **Cross-Platform Drives, WSL2 & OS Navigation** | Claude `/add-dir`; Copilot `--add-dir`; Codex `--add-dir` writable roots; Gemini `/directory add` + folder trust | `/drives` (`/mounts`, `/env`) cross-platform read-only discovery (Windows Dev Drives ReFS + WSL2 distros + Windows & WSL toolchains; macOS `/Volumes` + Homebrew + Xcode; Linux `/mnt`/`/media`/`/srv` + toolchains), `/directory` (`/add-dir`) explicit scoped path grants (`--read-only`/`--write`, session/persistent), permission-gated `/fs copy\|mkdir\|move\|ls` (`/copy-repo`) & `/exec`, plus agentic `discover_host_environment` & `host_fs_action` tools | § 3, § 5.4, § 5.7 |
| **Identity, Review & SDLC Authority** | Missing as a unified contract in standalone coding CLIs | GitHub App bot identity, `AI-Agent`/`AI-Model`/`AI-Run` trailers, independent read-only Reviewer seat, human-owned `agent-policy.yml` & workflows, zero Kanban DB | § 5.1, § 5.5, § 7 |

## Safety Invariants (Non-Negotiable)

- **Discovery never grants permission:** `/drives`, `/mounts`, and `discover_host_environment` are strictly read-only and never authorize writes outside the active workspace.
- **Deny always wins:** Immutable managed denies (`agent-policy.yml`, `.github/workflows`, `.env`, private keys, root/drive destructive commands) and explicit operator `/permissions deny` rules cannot be bypassed even in `auto` mode.
- **Explicit cross-boundary consent:** Copying, moving, creating directories, or executing host commands outside `cwd` and granted directories requires interactive operator approval (`[y/s/a/n]`) with exact resolved paths, risk tier, and proposed rule preview; headless/non-TTY execution fails closed.
- **Honest metrics & no silent switches:** Unmeasured token/cost values stay unknown (`-`); failover or model overrides are always announced explicitly.
