# AI harness permission comparison

Reviewed 2026-12-24. This is Roster's tracked comparison list, recovered from
Git history and refreshed against current public documentation. It is a
feature comparison, not a parity claim or a benchmark. The operator contract
is [PERMISSIONS.md](PERMISSIONS.md); product boundaries are
[FEATURE_SPEC.md](FEATURE_SPEC.md) sections 3, 5.1, 5.4, 5.7, 5.8 and 7.
For steering, queues, agents/processes, settings and terminal UX beyond
permissions, use [NEXT_GENERATION_CLI.md](NEXT_GENERATION_CLI.md).

## Tracked harnesses

| Harness | Permission patterns worth borrowing | Roster decision |
| --- | --- | --- |
| [Claude Code](https://code.claude.com/docs/en/permissions) | Typed allow/ask/deny rules; deny before ask before allow; project-local saved rules; manual, plan and accept-edits modes; explicit comments on a decision | Adopt typed rules, precedence, project scope, read-only and bounded accept-edits. Reject blanket bypass and model-authorized policy changes. |
| [OpenAI Codex](https://learn.chatgpt.com/docs/agent-approvals-security) | Sandbox and approval are separate; once/session decisions; granular shell, MCP, skill and network approvals; network off by default | Adopt separate sandbox status, explicit scopes and non-TTY fail-closed. Network/MCP rule evaluation is reserved until a native tool surface exists. |
| [GitHub Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/use-copilot-cli/allowing-tools) | Allow/deny tool patterns; current repository or directory persistence; reset to baseline; available/excluded tool sets; deny beats allow | Adopt rule IDs, project scope, reset, test/explain and explicit directory grants. Reject allow-all and blanket shell grants. |
| [Hermes Agent](https://setup-hermes.com/docs/user-guide-security) | Once/session/always/deny; hardline deny floor; unattended deny; destructive slash confirmation; visible approval scope | Adopt aliases and hard floors, no timeout in attached terminals, and fail-closed unattended behavior. Reject smart-model auto approval and YOLO. |
| [Cursor CLI](https://cursor.com/docs/cli/reference/permissions) | Shell, Read, Write, WebFetch and MCP patterns; allow/deny lists; command-base and argument matching | Adopt typed patterns and bounded shell matching. The live Cursor URL redirected to Grok during review; [indexed corroboration](https://github.com/aranticlabs/arantic-docs/blob/main/docs/cursor/permissions.md) is not treated as authoritative current Cursor behavior. |
| [Gemini CLI](https://github.com/google-gemini/gemini-cli/blob/main/docs/reference/policy-engine.md) and [trusted folders](https://google-gemini.github.io/gemini-cli/docs/cli/trusted-folders.html) | Default/auto-edit/plan modes; policy tiers; trusted folder and parent-folder decisions; untrusted folders force prompts | Adopt explicit directory grants and read-only/accept-edits modes. Reject blanket folder trust and YOLO; directory grants never authorize shell or publication. |
| [OpenCode V2](https://opencode.ai/docs/permissions.md) | Allow/deny/ask; typed action resources; compound command scanning; external-directory boundary; project-saved approvals | Adopt typed actions, explicit external boundaries and fail-closed compound shell allow matching. Roster keeps deny > ask > allow instead of last-match-wins. |
| [Google Antigravity](https://antigravity.google/docs/permissions/?app=cli) | Deny > ask > allow; sandbox separate from permission; action-scoped approvals; exact matching for unsafe shell constructs | Adopt precedence, sandbox status, action risk and exact compound matching. Reject Turbo/full-filesystem authority. |
| [Amp](https://ampcode.com/news/tool-level-permissions) | Tool and argument matching; allow/reject/ask/delegate; explicit defaults | Adopt typed rule matching and explicit defaults. Reject external permission delegates; Roster policy remains local and inspectable. |
| [Goose](https://goose-docs.ai/docs/guides/managing-tools/goose-permissions.md) | Manual/smart/autonomous modes; read/write classification; unified provider approval UI | Adopt bounded read-only and accept-edits modes, with one native approval card. Reject autonomous default and model-classified blanket approvals. |

## Additional references

| Harness | Relevant behavior | Roster use |
| --- | --- | --- |
| [Devin](https://docs.devin.ai/cli/reference/permissions) | Once/session/project/global scopes; command editing; sandbox and direct file edits are separate | Preserve once/session/machine exact grants and add project rules. Do not silently edit a pending command. |
| [OpenHands](https://docs.openhands.dev/sdk/guides/security) | Confirmation policy; risk levels; unknown risk prompts; rejection feedback | Show LOW/MEDIUM/HIGH, default deny, and a reason for each decision. No model-only risk grant. |
| [Continue](https://docs.continue.dev/cli/tool-permissions) | Allow/ask/exclude; headless ask tools excluded; persistent permission file | Use explicit rules and non-TTY fail-closed; do not silently omit an approval-required action. |
| [Cline](https://docs.cline.bot/sdk/guides/permission-handling) | Tool enabled/disabled and auto-approve are separate; exact command matching | Keep tool availability separate from approval. Do not adopt its permissive default. |
| [Aider](https://aider.chat/docs/scripting.html) | `--yes` and auto-commit controls | Reject blanket yes and automatic publication; keep App-only publishing. |
| [Windsurf](https://docs.windsurf.com/windsurf/terminal) | Allow/deny command lists; deny wins; allowlist-only mode | Adopt explicit deny precedence and bounded command patterns. |
| [LangGraph](https://github.com/langchain-ai/langgraphjs/blob/main/docs/docs/agents/human-in-the-loop.md), [CrewAI](https://docs.crewai.com/v1.15.37/en/guides/frontend/human-in-the-loop), [Microsoft Agent Framework](https://learn.microsoft.com/en-us/agent-framework/agents/tools/tool-approval), [OpenAI Agents SDK](https://openai.github.io/openai-agents-js/guides/human-in-the-loop/) | Interrupt/resume, exact pending call identity, approval/rejection feedback | Preserve pending action identity and fail closed; do not add a second queue or runtime. |

## Roster permission inventory

| Feature | Native status | Exact behavior |
| --- | --- | --- |
| Four-choice approval card | Working | Deny default; once; session; permanent machine grant. Numeric and letter aliases; arrows, Tab, Enter, Space, Esc and `?` help. |
| Typed rules | Working | `Read`, `Write`, `Delete`, `Shell`, `Git`, `Network`, `Mcp`, `Tool`; allow/ask/deny; session/project/machine scopes. |
| Rule precedence | Working | Managed hard deny > operator deny > ask > allow > directory grant > exact grant > mode > default ask. Git push/publication is App-only. |
| Policy test | Working | `/permissions test ACTION TARGET [--json]` evaluates without execution and reports decision, reason and source. |
| Directory grants | Working | `/directory add PATH [--read-only|--write] [--scope session|project|machine]`; default read-only/session; write implies read, not shell or publication. |
| Permission modes | Working | `prompt`, `read-only`, `accept-edits`; process-only. No blanket auto, YOLO or bypass. |
| Sandbox status | Informational | `/permissions sandbox` reports OpenShell configuration; it does not claim OS containment or enable a sandbox. |
| Revocation and reset | Working | `/permissions revoke ID`, `remove ID`, `clear SCOPE`, `reset`; reset clears only session overrides and restores prompt mode. |
| Host command gate | Working | `!COMMAND` and `/exec COMMAND` share the same permission gate; compound allow patterns fail closed unless exact. |
| Network/MCP rules | Evaluation only | Rules can be tested and stored; native shell has no network/MCP execution surface, so no tool is enabled or claimed. |

## Identity and passkey storage

Identity and passkey storage follow the platform boundaries in
[IDENTITY.md](IDENTITY.md): Windows PasswordVault/Hello, macOS Keychain,
Linux Secret Service and explicit operator verifiers. GitHub App identity
remains separate from human GitHub authentication.

## Human-interface references

- [Apple HIG: Accessibility](https://developer.apple.com/design/human-interface-guidelines/accessibility.md): keyboard access, no color-only signals, adaptable feedback.
- [Apple HIG: Feedback](https://developer.apple.com/design/human-interface-guidelines/feedback.md): visible status, actionable failure, warnings for irreversible effects.
- [Apple HIG: Keyboards](https://developer.apple.com/design/human-interface-guidelines/keyboards.md): familiar shortcuts and keyboard-only operation.
- [Command Line Interface Guidelines](https://clig.dev/): human-first prompts, TTY-only interaction, explicit destructive confirmation and scriptable non-interactive behavior.
