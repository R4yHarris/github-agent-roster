mod busy;
mod consent;
mod editor;
mod raw;

use crate::Error;
use crate::shell::ShellHistory;
use editor::repaint_editor_line;
use raw::RawTerminalGuard;
use std::io::Write;
use std::path::Path;

pub(super) use busy::LiveRunInputGuard;
#[cfg(test)]
pub(super) use busy::route_busy;
pub(super) use consent::permission_menu;
#[cfg(test)]
pub(super) use editor::format_multiline_editor_repaint;

pub use busy::route_live_run_line;
pub use editor::{EditorStep, LineEditor};

pub(super) fn terminal_columns() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&c| c >= 20)
        .unwrap_or(80)
}

pub(super) fn read_interactive_line(
    stdout: &mut std::io::Stdout,
    prompt_str: &str,
    history: &ShellHistory,
    secret_mode: bool,
    cols: usize,
    cwd: &Path,
    pastes_dir: Option<&Path>,
) -> Result<Option<String>, Error> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        if let Some(guard) = RawTerminalGuard::enter() {
            let mut editor = if secret_mode {
                LineEditor::new(Vec::new(), true)
            } else {
                LineEditor::with_history(history.snapshot(), false)
            }
            .with_cwd(cwd);
            if let Some(dir) = pastes_dir {
                editor = editor.with_pastes_dir(dir);
            }
            let mut prev_cursor_row = 0_usize;
            let mut pending = Vec::new();
            loop {
                let chunk = guard.read_chunk()?;
                if chunk.is_empty() {
                    let _ = stdout.write_all(b"\r\n");
                    let _ = stdout.flush();
                    return Ok(None);
                }
                let pressed_tab = chunk == b"\t";
                match editor.feed_bytes(&mut pending, &chunk) {
                    EditorStep::Continue { changed } => {
                        if changed {
                            repaint_editor_line(
                                stdout,
                                prompt_str,
                                &editor,
                                &mut prev_cursor_row,
                                cols,
                            )?;
                        } else if pressed_tab {
                            let candidates = editor.tab_candidates();
                            if !candidates.is_empty() {
                                let hint = format!("\r\n  {}\r\n", candidates.join("  "));
                                stdout
                                    .write_all(hint.as_bytes())
                                    .and_then(|()| stdout.flush())
                                    .map_err(|e| Error::new("Error", e.to_string()))?;
                                prev_cursor_row = 0;
                                repaint_editor_line(
                                    stdout,
                                    prompt_str,
                                    &editor,
                                    &mut prev_cursor_row,
                                    cols,
                                )?;
                            }
                        }
                    }
                    EditorStep::CancelLine => {
                        repaint_editor_line(
                            stdout,
                            prompt_str,
                            &editor,
                            &mut prev_cursor_row,
                            cols,
                        )?;
                    }
                    EditorStep::ClearScreen => {
                        stdout
                            .write_all(b"\x1b[2J\x1b[H")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        prev_cursor_row = 0;
                        repaint_editor_line(
                            stdout,
                            prompt_str,
                            &editor,
                            &mut prev_cursor_row,
                            cols,
                        )?;
                    }
                    EditorStep::Submit(line) => {
                        if !secret_mode {
                            let _ = editor.move_end();
                            let _ = repaint_editor_line(
                                stdout,
                                prompt_str,
                                &editor,
                                &mut prev_cursor_row,
                                cols,
                            );
                        }
                        stdout
                            .write_all(b"\r\n")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        return Ok(Some(line));
                    }
                    EditorStep::Eof => {
                        stdout
                            .write_all(b"\r\n")
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                        return Ok(None);
                    }
                }
            }
        }
    }
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    let read_bytes = reader
        .read_line(&mut line)
        .map_err(|e| Error::new("Error", e.to_string()))?;
    if read_bytes == 0 {
        stdout
            .write_all(b"\n")
            .and_then(|()| stdout.flush())
            .map_err(|e| Error::new("Error", e.to_string()))?;
        return Ok(None);
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
}
