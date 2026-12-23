use crate::Error;
use std::io::{IsTerminal, Write};

pub(in crate::shell) struct ScreenGuard {
    alternate: bool,
    #[cfg(windows)]
    original_mode: Option<u32>,
}

pub(in crate::shell) fn takeover_sequence(title: &str, alternate: bool) -> String {
    let title: String = title
        .chars()
        .filter(|ch| !ch.is_control())
        .take(96)
        .collect();
    let mut sequence = String::new();
    if alternate {
        sequence.push_str("\x1b[?1049h\x1b[?1007l");
    }
    sequence.push_str("\x1b[?2026h\x1b[2J\x1b[H\x1b[?25h\x1b[?2026l");
    sequence.push_str(&format!("\x1b]0;{title}\x07"));
    sequence
}

pub(in crate::shell) fn exit_sequence(alternate: bool) -> String {
    let mut sequence = String::from("\x1b[?2026l\x1b[?2004l\x1b[?25h\x1b[0m");
    if alternate {
        sequence.push_str("\x1b[?1049l");
    } else {
        sequence.push_str("\x1b[2J\x1b[H");
    }
    sequence.push_str("\x1b]9;4;0;0\x07");
    sequence
}

impl ScreenGuard {
    pub(in crate::shell) fn enter(title: &str, alternate: bool) -> Result<Option<Self>, Error> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Ok(None);
        }
        #[cfg(windows)]
        let original_mode = {
            let handle = winapi_util::HandleRef::stdout();
            let mode = winapi_util::console::mode(&handle).ok();
            if let Some(mode) = mode {
                let _ = winapi_util::console::set_mode(&handle, mode | 0x0004);
            }
            mode
        };
        let mut stdout = std::io::stdout();
        stdout
            .write_all(takeover_sequence(title, alternate).as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|e| Error::new("TerminalError", e.to_string()))?;
        Ok(Some(Self {
            alternate,
            #[cfg(windows)]
            original_mode,
        }))
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        let mut stdout = std::io::stdout();
        let _ = stdout
            .write_all(exit_sequence(self.alternate).as_bytes())
            .and_then(|()| stdout.flush());
        #[cfg(windows)]
        if let Some(mode) = self.original_mode {
            let handle = winapi_util::HandleRef::stdout();
            let _ = winapi_util::console::set_mode(&handle, mode);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_takeover_keeps_scrollback_and_exit_releases_the_terminal() {
        let sequence = takeover_sequence("Roster\nDemo", false);
        assert!(sequence.starts_with("\x1b[?2026h\x1b[2J\x1b[H"));
        assert!(sequence.ends_with("\x1b]0;RosterDemo\x07"));
        assert!(!sequence.contains("\x1b[?1049h"));
        assert!(!sequence.contains("\x1b[3J"));
        let exit = exit_sequence(false);
        assert!(exit.contains("\x1b[?2004l\x1b[?25h"));
        assert!(exit.contains("\x1b[2J\x1b[H"));
        assert!(!exit.contains("\x1b[?1049l"));
        assert!(!exit.contains("\x1b[3J"));
    }

    #[test]
    fn alternate_screen_is_opt_in_and_disables_arrow_scroll() {
        let enter = takeover_sequence("Roster", true);
        assert!(enter.starts_with("\x1b[?1049h\x1b[?1007l"));
        assert!(exit_sequence(true).contains("\x1b[?1049l"));
    }
}
