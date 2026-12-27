---
description: "Use when implementing or testing terminal CLI steering, queues, agents, settings, permissions, scrolling, and host filesystem UX."
applyTo: "rust/shell/**/*.rs,rust/shell.rs,docs/CLI_UX.md,docs/PERMISSIONS.md,docs/NEXT_GENERATION_CLI.md"
---

# CLI terminal development

## Commands and tests

- Run `cargo fmt --all -- --check`, strict all-target Clippy and focused native
  shell/CLI tests. Drive the native binary in a real TTY or ConPTY for changes
  to input, repaint, approval cards or scrollback.
- Keep terminal proof in disposable fixtures. Do not modify the operator's
  real repository, drive grants or App credentials during a test.

## Project knowledge

- `rust/shell/terminal` owns raw input and repaint; `rust/shell/permissions`
  owns policy, rules, grants and approval UX. `docs/PERMISSIONS.md` is the
  exact operator contract; `docs/HARNESS_COMPARISON.md` is the reference list.
- The primary screen is the default. Never erase scrollback with `3J` or
  switch to an alternate screen unless explicitly opted in.
- Queue recall is nonexecuting: remove a matching entry only in an attached
  terminal, prefill the editor and wait for Enter. Shift+Left recalls only
  from an empty editor; never overwrite a draft.
- Keep steering separate from queued Asks. Live edit/drop controls must not
  race a drained steering note; expose them only while idle.
- `/agents` and `/processes` are read-only projections of native seats and
  observed child waves. Never invent OS PIDs or start another runtime.
- `/settings` reports effective safe values. Sensitive OpenShell changes use
  the existing permission gate; secrets, PEM contents and policy stay hidden.
- Ctrl+J is the portable multiline fallback. Preserve primary-screen wheel
  scrollback and do not interpret queued/piped input as approval.

## Standards and boundaries

- Default to deny. Show action, target, cwd, risk, decision reason and source.
  Use text plus color; never rely on color alone.
- Keep Up/Down, Tab/Shift+Tab, Enter/Space, Esc/Ctrl+C, numeric 1-4 and
  `n/y/s/a` behavior stable. `?` explains scopes without approving.
- Never accept queued, piped, scripted or bracketed-pasted approval. A
  non-TTY call fails closed; a saved explicit rule may decide it.
- Managed deny > operator deny > ask > allow. Directory grants do not grant
  shell, elevation, network, MCP or publication authority.
- Do not claim OS sandbox containment from a permission mode or status string.
  OpenShell readiness is separate and must be verified.
- Passkey status is not user verification. Keep OS prompts explicit, never
  store key contents in identity config, and mask/refuse inline secrets before
  repaint or history persistence.
- Keep prompt/rail repaint idempotent after approval, denial and failure.
  Preserve scrollback, cursor position and queued input; never paint a second
  empty prompt or rail.
- No blanket auto/YOLO/bypass, no human publication fallback, and no edits to
  policy, workflows or vendor sources.

## Output contract

Report the exact command, affected surface, scope, risk and verification.
Record failures and platform gaps; do not call a screenshot or unit test proof
of OS containment, elevation or publication.
