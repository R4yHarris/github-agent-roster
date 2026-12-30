mod busy;
mod consent;
mod editor;
mod raw;
mod screen;

use crate::Error;
use crate::shell::ShellHistory;
use editor::repaint_editor_line;
use raw::RawTerminalGuard;
use std::io::Write;
use std::path::Path;

#[cfg(test)]
pub(super) use busy::route_busy;
pub(super) use busy::{LiveDisplay, LiveQueue, LiveRunInputGuard};
pub(super) use consent::{
    PermissionChoice, PermissionOptions, flush_permission_input, permission_hint, permission_menu,
};
#[cfg(test)]
pub(super) use editor::format_multiline_editor_repaint;
pub(super) use screen::ScreenGuard;

pub use busy::route_live_run_line;
pub use editor::{EditorStep, LineEditor};

pub(super) struct InteractiveLineOptions<'a> {
    pub(super) secret_mode: bool,
    pub(super) cols: usize,
    pub(super) cwd: &'a Path,
    pub(super) pastes_dir: Option<&'a Path>,
    pub(super) draft: Option<&'a str>,
}

pub(super) fn terminal_columns() -> usize {
    terminal_dimensions().0
}

fn terminal_dimensions() -> (usize, usize) {
    #[cfg(windows)]
    {
        let handle = winapi_util::HandleRef::stdout();
        if let Ok(info) = winapi_util::console::screen_buffer_info(&handle) {
            let rect = info.window_rect();
            let columns = (i32::from(rect.right) - i32::from(rect.left) + 1).max(20) as usize;
            let rows = (i32::from(rect.bottom) - i32::from(rect.top) + 1).max(10) as usize;
            return (columns, rows);
        }
    }
    #[cfg(unix)]
    {
        if let Ok(tty) = std::fs::File::open("/dev/tty")
            && let Ok(output) = std::process::Command::new("stty")
                .arg("size")
                .stdin(tty)
                .output()
            && output.status.success()
            && let Ok(text) = String::from_utf8(output.stdout)
        {
            let mut values = text.split_whitespace();
            if let (Some(rows), Some(cols)) = (values.next(), values.next())
                && let (Ok(rows), Ok(cols)) = (rows.parse::<usize>(), cols.parse::<usize>())
                && rows >= 10
                && cols >= 20
            {
                return (cols, rows);
            }
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&c| c >= 20)
        .map(|cols| {
            (
                cols,
                std::env::var("LINES")
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(24),
            )
        })
        .unwrap_or((80, 24))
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
    read_interactive_line_with_options(
        stdout,
        prompt_str,
        history,
        InteractiveLineOptions {
            secret_mode,
            cols,
            cwd,
            pastes_dir,
            draft: None,
        },
    )
}

pub(super) fn read_interactive_line_with_options(
    stdout: &mut std::io::Stdout,
    prompt_str: &str,
    history: &ShellHistory,
    options: InteractiveLineOptions<'_>,
) -> Result<Option<String>, Error> {
    use std::io::{BufRead, IsTerminal};
    let InteractiveLineOptions {
        secret_mode,
        cols,
        cwd,
        pastes_dir,
        draft,
    } = options;
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        if let Some(guard) = RawTerminalGuard::enter() {
            let mut editor = if secret_mode {
                LineEditor::new(Vec::new(), true)
            } else {
                LineEditor::with_history(history.snapshot(), false)
            }
            .with_cwd(cwd)
            .with_layout(cols, terminal_dimensions().1, prompt_str);
            if let Some(dir) = pastes_dir {
                editor = editor.with_pastes_dir(dir);
            }
            let mut prev_cursor_row = 0_usize;
            let mut pending = Vec::new();
            if let Some(text) = draft {
                editor.set_draft(text)?;
                repaint_editor_line(stdout, prompt_str, &editor, &mut prev_cursor_row, cols)?;
            }
            loop {
                let chunk = guard.read_chunk()?;
                if chunk.is_empty() {
                    let _ = stdout.write_all(b"\r\n");
                    let _ = stdout.flush();
                    return Ok(None);
                }
                let (current_cols, current_rows) = terminal_dimensions();
                editor = editor.with_layout(current_cols, current_rows, prompt_str);
                let pressed_tab = chunk == b"\t";
                match editor.feed_bytes(&mut pending, &chunk) {
                    EditorStep::Continue { changed } => {
                        if changed {
                            repaint_editor_line(
                                stdout,
                                prompt_str,
                                &editor,
                                &mut prev_cursor_row,
                                current_cols,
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
                                    current_cols,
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
                            current_cols,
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
                            current_cols,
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
                                current_cols,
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
    if draft.is_some() {
        return Err(Error::type_error(
            "Cannot open the interactive draft editor. No draft submitted.",
        ));
    }
    if secret_mode {
        return Err(Error::type_error(
            "Secret input requires an interactive terminal with echo disabled; no value was read.",
        ));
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
