# Roster permission UX contract

This is the exact operator contract for native Roster. It implements
[FEATURE_SPEC.md](FEATURE_SPEC.md) sections 3, 5.1, 5.4, 5.7 and 5.8 without
creating a second queue, runtime, policy owner or sandbox claim. See the
[harness comparison](HARNESS_COMPARISON.md) for the tracked reference list.

## Approval card

Every action that is not already allowed shows a bounded card:

```text
[Permission Required]
<exact action and resolved targets>
Risk: MEDIUM | Action: Read + Write
Cwd: D:\oss\example
Decision: ASK (no rule grants this action)
Source: default
Proposed rule: Write(out.txt)
> 1. Deny
  2. Allow once
  3. Allow for this session
  4. Allow permanently
Up/Down select | Enter confirm | 1-4 or n/y/s/a | ? help | Esc deny
```

Rules for the card:

- Deny is selected by default. Selection is a visible `>` marker and color;
  color is never the only signal.
- `Up/Down` and `Tab/Shift+Tab` move selection; `Home/End` select the first or
  last enabled choice. `Enter` or `Space` confirms.
- `1` or `n` denies; `2` or `y` allows once; `3` or `s` allows for the current
  process; `4` or `a` allows permanently on this machine. Direct choices act
  immediately; an extra Enter is ignored without painting a duplicate prompt.
- `Esc`, Ctrl+C and Ctrl+D deny. `?` toggles a one-line scope explanation.
- A decision waits without a timeout in an attached terminal. A pipe, queued
  Ask, model response, bracketed paste or `--yes` cannot approve.
- `Once` is never stored. `Session` is recorded for this process and does not
  apply after restart. `Permanent` records the exact action on this machine.
  Project-scoped patterns are configured explicitly with `/permissions`.
- Denial performs no action, marks the state blocked and stops queue draining.
  The next prompt is painted once; no duplicate rail or empty continuation row.
- The card never collects OS passwords. Windows UAC and Linux/macOS sudo are
  separate native prompts; a Roster grant does not replace them.
- Proposed path rules are relative inside the current workspace and absolute
  for external targets. The action description still shows the resolved path.

`cargo_test` offers all four choices. Its permanent grant is scoped to the
exact `cargo_test` action and repository path, not to every project or shell
command. The card states that scope; `/permissions list` shows the recorded
grant and `/permissions revoke ID` removes it. Cargo/rustc discovery is
separate from permission and never installs or changes global PATH.

## Commands

```text
/permissions
/permissions status
/permissions mode prompt|read-only|accept-edits
/permissions allow|ask|deny Kind(pattern) [--scope session|project|machine]
/permissions rules
/permissions list
/permissions test ACTION TARGET [--json]
/permissions explain Kind(target)
/permissions remove ID
/permissions revoke [session|permanent|project|machine] ID
/permissions clear session|project|machine|permanent|all
/permissions reset
/permissions sandbox [status]
/permissions dirs
/directory list
/directory add PATH [--read-only|--write] [--scope session|project|machine]
/directory remove PATH|ID
/add-dir PATH [--read-only|--write] [--scope session|project|machine]
/exec COMMAND [ARGS]
```

`/permissions` and `/permissions status` are read-only. `/permissions prompt`
is a compatibility alias for `mode prompt`; `/permissions ask` with no rule
is also that alias. `/permissions ask RULE` creates an ask rule. `--persistent`
and `--always` are aliases for `--scope machine`.

`/exec` is the discoverable alias for `!COMMAND`; both use the same shell
permission gate. `/directory` grants filesystem authority only. It never
grants shell, elevation, network, MCP or publication authority.

## Rule syntax and precedence

Supported kinds are `Read`, `Write`, `Delete`, `Shell`, `Git`, `Network`,
`Mcp` and `Tool`. Examples:

```text
/permissions deny Shell(git push*) --scope machine
/permissions ask Shell(npm install*) --scope project
/permissions allow Shell(git status*) --scope session
/permissions allow Read(src/**) --scope project
/permissions ask Write(src/**) --scope project
/permissions deny Delete(src/generated/**) --scope project
/permissions test fs:write src/lib.rs
/permissions test cmd:host rm -rf /
```

Rules are exact unless they contain `*`. For paths, `*` stays within one path
segment and `**` is recursive. Relative patterns resolve against the current
worktree; project configuration is stored at the canonical repository root.
For shell patterns, `*` matches arguments. A compound shell command cannot
match a broad allow pattern; it must match the exact command. Deny and ask
rules also inspect quoted/compound command segments. A malformed or ambiguous
shell command is not silently authorized.

Precedence is fixed:

1. Managed hard deny: edits to policy, workflows and vendor contracts; Git
   metadata, secrets, destructive root/drive wipes and Git push/publication.
2. Operator deny, in any scope.
3. Operator ask, in any scope. Ask overrides exact saved grants and allow rules.
4. Operator allow, in any scope.
5. Explicit directory grant, for read/write only.
6. Exact recorded grant, for the current action.
7. Session permission mode.
8. Default: ask for mutations and external access; read inside the active
   workspace and known read-only Git inspection are allowed.

Blanket allow rules are refused for Shell, Write, Delete, Git, Network, MCP
and Tool. A bare `deny Shell` or `ask Shell` is allowed and means `Shell(*)`.
Protected edits cannot be overridden by any rule, grant or mode. Reading
policy, workflows and vendor contracts is allowed when not separately denied;
Git metadata and secrets remain unreadable.
Repository instructions under `.github/instructions` are not workflow files;
they remain permissioned edits, not managed hard denies.

## Scopes and persistence

| Scope | Storage | Lifetime |
| --- | --- | --- |
| Session | `~/.roster/permissions/session-<id>-rules.json` | Current process only; recorded and revocable |
| Project | `<canonical repo>/.roster/permissions/rules-project.json` | Shared by linked worktrees; ignored by Git |
| Machine | `~/.roster/permissions/rules-machine.json` | Current machine/user; explicit only |
| Exact permanent grant | `~/.roster/permissions/permanent.json` | Existing four-choice menu grant; exact action only |
| Exact session grant | `~/.roster/permissions/session-<id>.json` | Existing four-choice menu grant; current process only |

Rules and directory grants are private, single-link, bounded JSON. Concurrent
writers use the existing state lock. Malformed or linked configuration fails
closed and reports the path. `/permissions list` shows IDs and scopes;
`/permissions remove ID` removes a rule or directory grant; `/permissions
revoke ID` removes an exact grant and also checks rules/directories. IDs accept
unique prefixes of at least eight hexadecimal characters.

Permission state contains action patterns and paths, not passwords or key
contents. For OS-backed vault master keys, passkey verification and GitHub App
identity setup, see [IDENTITY.md](IDENTITY.md). When passkey verification is
required, `/passkey verify` unlocks permission edits and reusable decisions;
`/passkey forget` clears verification without deleting existing grants.
Settings proposals and verification itself always need fresh approval, even
with a matching allow rule. An applicable deny still blocks them.

`/permissions reset` clears session grants, rules and directory grants and
returns to prompt mode. It preserves project and machine configuration.
`/permissions clear all` is explicit and clears all three rule scopes plus
session/permanent exact grants.

## Directory grants

`/directory add` defaults to read-only for this session. `--write` explicitly
adds read/write access. The directory must exist and be real; symlinks and
reparse points are refused. Network UNC shares are refused; local drives and
named WSL shares are supported. Broad write grants for roots, drives, homes
and system directories are refused; grant a bounded child directory.

Write access implies read access. Directory grants never authorize deletion,
shell commands, elevation, network, MCP or publication. Discovery alone never
grants access. `/directory list` and `/permissions dirs` show IDs, access and
scope; `/directory remove PATH|ID` revokes them.

## Modes and sandbox

| Mode | Behavior |
| --- | --- |
| `prompt` | Default. Ask for mutations and external access unless a rule or grant decides them. |
| `read-only` | Deny mutations and external tools. Known read-only shell/Git actions and workspace reads may run. |
| `accept-edits` | Auto-accept bounded workspace file writes, creates, edits and mkdirs. Shell, Git, delete, network, MCP and publication still ask. |

Modes are process-only and never override a managed deny or explicit ask rule.
`auto`, `always`, `yolo` and `bypass` are refused: Roster has no independent
classifier or blanket approval authority.

`/permissions sandbox [status]` is informational. It reports OpenShell
configuration and the native host-user boundary; it does not claim OS
containment or enable a sandbox. Use `/doctor openshell --opt-in` for actual
readiness checks. Native shell actions run as the current OS user.

Network and MCP rule kinds are stored and testable, but no native network/MCP
execution surface is enabled by this feature. A rule does not enable a tool.

## Human-interface mapping

- **Keyboard and focus:** arrows, Tab, Home/End, Enter/Space and Esc; no
  mouse-only action and no hidden default.
- **Feedback:** action, risk, target, cwd, decision reason and source are
  visible before execution; failures explain why and what to do next.
- **Destructive actions:** HIGH risk, default deny, explicit scope and
  immutable floors; deletion and elevation never become blanket approvals.
- **Accessibility:** text labels and `>` selection accompany color; no
  timeout; `?` help; narrow terminals keep the same row count.
- **Non-interactive:** no TTY means no prompt; fail with actionable guidance.
  A saved explicit rule may decide a call, but a pipe or queued input cannot
  create approval.

## Verification

Native tests cover rule precedence, exact grants versus ask rules, project and
linked-worktree matching, directory access, bounded patterns, shell compounds,
managed denies, modes, persistence, revocation and keyboard aliases. Live
Windows ConPTY proof covers the card, `?`, Esc, `n/y/s/a`, `/permissions
test`, `/directory`, `/exec`, and a single prompt after denial or failure.
