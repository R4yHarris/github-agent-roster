---
name: cli-terminal-ux
description: "Use when implementing, debugging, testing or reviewing interactive CLI, terminal UI, VT100/ANSI rendering, ConPTY/PTY input, scrollback, multi-line composer, or self-update behavior in github-agent-roster."
---

# CLI Terminal UX

## When to use

Select for any task modifying interactive terminal UX, raw input handling,
bottom dock rendering, multi-line prompt composition, popups, clarifications,
terminal resize/exit teardown, or self-update/installer flows.

## Procedure

1. Read root `AGENTS.md`, `.github/instructions/cli-terminal.instructions.md`,
   and `.github/instructions/rust.instructions.md`.
2. Check active worktrees (`git worktree list`) if multiple agents are improving
   CLI UX so work remains cleanly isolated.
3. Preserve native terminal scrolling: stay on the Primary Screen Buffer
   (`\x1b[2J\x1b[H`, never `\x1b[?1049h` by default and never `\x1b[3J` on normal
   repaints) so scrollbar thumbs, mouse-wheel scrolling, and drag-to-select work
   natively without mouse wheel hijacking prompt history.
4. Keep the bottom composer auto-growing and terminal-height-capped
   (`composer_max_visible_lines` + `compute_composer_layout`), with word-aware
   wrapping, aligned continuation rails, `▲ above`/`▼ below` indicators, 2D
   `↑`/`↓` + `PgUp`/`PgDn` navigation, synchronized output (`\x1b[?2026h`..`l`),
   and complete vacated-row cleanup on shrink/submit.
5. Guard exit teardown via `format_clean_exit_teardown()` in both explicit quit
   commands and `RawTerminalGuard::drop` (Windows and Unix).
6. Keep heavy async REPL dispatchers heap-boxed (`Box::pin`) to avoid Windows
   debug stack overflows (`0xc00000fd`), and guard concurrent stdout writes under
   `stdout_draw_lock()`.
7. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`,
   `cargo test --lib shell::`, and live ConPTY/PTY verification before finishing.

## Learnings

- **Wrong:** Enter `\x1b[?1049h` (Alternate Screen) for fullscreen takeover.
  **Right:** Clear the primary viewport with `\x1b[2J\x1b[H` so Row 1 starts
  cleanly while keeping Windows Terminal's scrollbar and mouse wheel unlocked
  (alt-screen turns mouse wheel into `Up`/`Down` arrow keys via `?1007h`).
- **Wrong:** Emit `\x1b[r` alone on exit.
  **Right:** Emit `\x1b[?2026l\x1b[r\x1b[2J\x1b[H\x1b[?2004l\x1b[?25h\x1b[0m` +
  `OSC 9;4;0` so cursor teleportation never leaves Roster painted over the shell.
- **Wrong:** Render long prompts on one horizontally scrolled row.
  **Right:** Use `compute_composer_layout` capped to `composer_max_visible_lines(rows)`
  with zero raw `\n` inside cursor-addressed dock output.
- **Wrong:** Write temporary toolchain paths into `HKCU:\Environment` or assume
  `RUSTUP_HOME` has a default toolchain on Dev Drives.
  **Right:** Fast-path up-to-date checks, auto-pair `<root>/.cargo` + `<root>/.rustup`,
  auto-select an installed `RUSTUP_TOOLCHAIN`, and clear stale `session-state` `RUSTFLAGS`.

## Stop condition

Stop on broken native scrolling, ghost dock borders, popup overlap, stack
overflow, non-zero clippy/test failures, or missing live PTY verification.
This packet grants no network, credential, policy, or publishing bypass.
