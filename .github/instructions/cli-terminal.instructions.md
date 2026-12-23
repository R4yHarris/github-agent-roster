---
description: "Use when implementing, debugging, testing or reviewing interactive CLI, terminal UI, ANSI/VT100 rendering, ConPTY/PTY input, multi-line composer, scrollback, or self-update code in github-agent-roster."
applyTo: "rust/shell.rs,rust/local_cli.rs,rust/main.rs,rust/attachments.rs,install.ps1,install.sh,docs/HARNESS_COMPARISON.md"
---

# CLI and Terminal UX Development

Follow root [AGENTS.md](../../AGENTS.md), [Rust instructions](rust.instructions.md),
[Cargo instructions](cargo.instructions.md), and the canonical
[CLI Terminal UX skill](../../skills/cli-terminal-ux/SKILL.md).

## Commands

Run validation from the worktree root (on Windows, load MSVC `vcvars64.bat`,
`RUSTUP_HOME=D:\.rustup`, `CARGO_HOME=D:\.cargo`, and `CARGO_TARGET_DIR` inside
one `cmd.exe` invocation):

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --lib shell::
cargo test --lib local_cli::
```

## Screen Buffer, Scrolling, and Exit Invariants

- **Stay on the Primary Screen Buffer by default (never lock scrolling):**
  - Do **not** emit Alternate Screen (`\x1b[?1049h`) on interactive startup unless
    explicitly opted in via `ROSTER_ALT_SCREEN=1` AND paired with `\x1b[?1007l`
    plus full in-app SGR mouse-wheel (`\x1b[?1000h\x1b[?1006h`) transcript
    scrolling.
  - Why: Windows Terminal, VS Code Terminal, iTerm2, and xterm have no native
    scrollback in Alternate Screen and enable Alternate Scroll Mode (`?1007h`),
    which removes the scrollbar thumb and converts mouse-wheel ticks into
    `\x1b[A`/`\x1b[B` arrow keys that hijack prompt history.
  - Clean viewport takeover without losing scrolling: emit
    `\x1b[2J\x1b[H\x1b[?2004h\x1b[0m` plus `OSC 0` title on the primary screen
    buffer (`format_fullscreen_enter_seq`). Row 1 starts cleanly with the Roster
    banner while native scrollbar, mouse-wheel scrolling, and drag-to-select
    remain 100% functional.
- **Never erase native scrollback during normal repaints:**
  - Do **not** emit `\x1b[3J` (ED3) on resize, redraw, or dock repaint; use
    `\x1b[2J\x1b[H` or per-row `\x1b[<r>;1H\x1b[2K` so the user's scrollback
    history stays intact.
- **Always run complete teardown on exit:**
  - Never emit bare `\x1b[r` on exit: resetting `DECSTBM` teleports the cursor
    to `(1, 1)` without clearing the viewport, leaving the TUI painted over the
    user's shell.
  - Always emit `format_clean_exit_teardown()` (`\x1b[?2026l\x1b[r\x1b[2J\x1b[H\x1b[?2004l\x1b[?25h\x1b[0m`
    plus `OSC 9;4;0`, and `\x1b[?1049l` only when alt-screen was actually entered)
    from `/q`, `/exit`, `Ctrl+D`, and `RawTerminalGuard::drop` on both Windows
    and Unix.

## Multi-Line Composer, Dock, and Flicker Prevention

- **Auto-growing, terminal-height-capped multi-line composer:**
  - Never trap long or pasted asks in a single horizontally clipped row.
  - Compute visual rows via `compute_composer_layout` with word-aware soft
    wrapping, Unicode display widths (`display_char_width`), explicit newlines
    (`Shift+Enter` `\x1b[13;2u`/`\x1b[27;2;13~`, `Alt+Enter`, trailing `\`,
    bracketed paste `\x1b[200~...\x1b[201~`), and aligned continuation rails
    (`roster> ` on line 1, `      │ ` on continuation lines).
  - Cap visible input rows dynamically to `composer_max_visible_lines(term_rows)`
    (`2..=12` rows) so the transcript pane never collapses on small terminals.
  - Show line/char counts and scroll indicators (`▲ N above · lines X-Y of Z · ▼ M below`)
    in the top dock border whenever input wraps or overflows.
  - Support 2D vertical navigation (`↑`/`↓` move across visual lines first and
    recall history only from row 0 / last row; `PgUp`/`PgDn` page long prompts).
- **Atomic synchronized frames and shrink cleanup:**
  - Wrap every dock, tray, and popup repaint in DEC Mode 2026
    (`\x1b[?2026h\x1b[?25l ... \x1b[?25h\x1b[?2026l`) under `stdout_draw_lock()`.
  - Never embed raw `\n` inside cursor-addressed dock sequences; position every
    row explicitly with `\x1b[<row>;1H\x1b[2K`.
  - Track `total_above = cur_popup_rows + extra_composer_rows`; whenever it
    shrinks (clear, delete, submit, popup close), clear every vacated row and
    restore `DECSTBM \x1b[1;<scroll_bottom>r` so zero ghost borders remain.
  - Before painting bottom popups (slash completion or clarification pickers),
    check the live cursor row and push transcript lines upward if needed so
    popups never overwrite Impact Previews or Confirm summaries.
  - Do not print mid-run steer lines directly to stdout when the pinned thinking
    dock already renders `pending_steer` (prevents duplicate `Steer #1` redraws).

## Platform, Runtime, and State Guardrails

- **Windows stack safety:** Keep large async REPL dispatchers heap-boxed
  (`Box::pin(self.dispatch_line_inner(line))`) and split heavy command handlers
  into separate async methods to prevent Windows debug `STATUS_STACK_OVERFLOW`
  (`0xc00000fd`).
- **Windows Terminal progress and title:** Emit `OSC 9;4;3;0` (working),
  `OSC 9;4;1;<pct>` (progress), `OSC 9;4;2;100` (error), `OSC 9;4;0;0` (clear on
  completion/exit), and `OSC 0` window titles.
- **WSL2 UNC and case-sensitive paths:** Always pass
  `--no-optional-locks -c safe.directory=* -c core.filemode=false` to `git`,
  preserve exact directory casing (`Barberlytics` vs `barberlytics`), and never
  hijack target repository discovery into `~/.roster/installation`.
- **Clarification integrity:** Never let natural-language translation bypass
  `/clarify mode always`, and never drop `pending_clarification` during
  inspection subcommands (`/clarify show|defaults|...`).
- **Self-update and installers:** Fast-path when `HEAD == origin/<branch>` and
  the binary exists (rebuild only on new commits or `--force`), auto-pair Dev
  Drive `.cargo`/`.rustup`, auto-select an installed `RUSTUP_TOOLCHAIN` when no
  default is configured, clear stale `session-state` `RUSTFLAGS`, honor
  `CARGO_TARGET_DIR`, swap locked Windows `.exe` files atomically via `.old`,
  and never persist temporary paths into `HKCU:\Environment`.

## Verification Gates

- Unit tests alone are insufficient for terminal UX changes. Always verify
  interactive changes in a real PTY / Windows ConPTY cell-grid harness asserting:
  1. Clean Row 1 startup takeover with primary scrollback unlocked (no default
     `\x1b[?1049h` and no `\x1b[3J`).
  2. Multi-line prompt wrapping with zero horizontal clipping and aligned rails.
  3. Height-capped overflow scrolling with `▲ above`/`▼ below` and `↑`/`↓` 2D nav.
  4. Zero ghost rows on shrink/clear/submit and non-overlapping popups.
  5. Zero leftover TUI rows on `/q` exit.
- Follow Rust rules strictly: zero comments in new Rust code, `unsafe_code = "forbid"`,
  zero `.unwrap()`/`.expect()`/`.panic!()`, and zero new Cargo dependencies.

## Boundaries

- **Always do:** Preserve native scrolling, test live in ConPTY/PTY, keep diff
  surgical, and coordinate across active worktrees (`git worktree list`) before
  editing shared CLI files.
- **Ask first:** Introducing new Cargo crates, changing default keybindings, or
  enabling Alternate Screen / mouse capture by default.
- **Never do:** Emit `\x1b[?1049h` without full in-app mouse scrollback, emit
  `\x1b[3J` on normal redraws, emit bare `\x1b[r` on exit, clip multi-line asks
  to one line, or commit comments in Rust source.
