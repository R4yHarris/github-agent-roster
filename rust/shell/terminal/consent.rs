use super::raw::RawTerminalGuard;
use crate::Error;
use std::io::Write;

#[derive(Default)]
struct PermissionInput {
    allow: bool,
    pasting: bool,
    pending: Vec<u8>,
}

impl PermissionInput {
    fn feed(&mut self, chunk: &[u8]) -> Option<bool> {
        const START: &[u8] = b"\x1b[200~";
        const END: &[u8] = b"\x1b[201~";
        if chunk.is_empty() || chunk.iter().any(|byte| matches!(byte, 3 | 4)) {
            return Some(false);
        }
        self.pending.extend_from_slice(chunk);
        if self.pasting || self.pending.windows(START.len()).any(|s| s == START) {
            self.allow = false;
            self.pasting = !self.pending.windows(END.len()).any(|s| s == END);
            if self.pasting {
                let remove = self.pending.len().saturating_sub(END.len() - 1);
                self.pending.drain(..remove);
            } else {
                self.pending.clear();
            }
            return None;
        }
        let decision = match self.pending.as_slice() {
            b"\x1b[A\r" | b"\x1b[B\r" | b"\x1b[A\n" | b"\x1b[B\n" | b"\t\r" | b"\t\n" => {
                Some(!self.allow)
            }
            b"\x1b[A" | b"\x1b[B" | b"\t" => {
                self.allow = !self.allow;
                None
            }
            b"2" => Some(true),
            b"\r" | b"\n" | b"\r\n" => Some(self.allow),
            b"1" | b"n" | b"N" => Some(false),
            _ => {
                let escape = self.pending.iter().rposition(|&b| b == 27);
                if let Some(start) = escape.filter(|&i| START.starts_with(&self.pending[i..])) {
                    self.pending.drain(..start);
                    return None;
                }
                self.allow = false;
                None
            }
        };
        self.pending.clear();
        decision
    }
}

pub(in crate::shell) fn permission_menu() -> Result<bool, Error> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(Error::type_error(
            "Denied: approval requires an interactive terminal. Run roster and repeat the request.",
        ));
    }
    let guard = RawTerminalGuard::enter().ok_or_else(|| {
        Error::new(
            "TerminalError",
            "Cannot open permission menu. No action taken.",
        )
    })?;
    #[cfg(windows)]
    {
        use winsafe::prelude::*;
        guard
            .in_handle
            .FlushConsoleInputBuffer()
            .map_err(|e| Error::new("TerminalError", format!("Cannot clear pending input: {e}")))?;
    }
    let mut stdout = std::io::stdout();
    let mut input = PermissionInput::default();
    let failure = |e| Error::new("TerminalError", format!("Permission menu: {e}"));
    writeln!(stdout, "Up/Down then Enter, or press 1 or 2. No timeout.").map_err(failure)?;
    loop {
        let (deny, once) = if input.allow { (" ", ">") } else { (">", " ") };
        write!(
            stdout,
            "\r\x1b[2K{deny} 1. Deny\n\r\x1b[2K{once} 2. Allow once"
        )
        .and_then(|()| stdout.flush())
        .map_err(failure)?;
        if let Some(answer) = input.feed(&guard.read_chunk()?) {
            writeln!(stdout).map_err(failure)?;
            return Ok(answer);
        }
        write!(stdout, "\x1b[1A").map_err(failure)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_input_requires_a_fresh_choice_after_a_split_paste() {
        for width in 1..=24 {
            let mut input = PermissionInput::default();
            assert_eq!(input.feed(b"\t"), None);
            for chunk in b"\x1b[200~2\r\x1b[B\r2\x1b[201~".chunks(width) {
                assert_eq!(input.feed(chunk), None);
            }
            assert_eq!(input.feed(b"\r"), Some(false));
        }
        let mut input = PermissionInput::default();
        assert_eq!(input.feed(b"\x1b["), None);
        assert_eq!(input.feed(b"B\r"), Some(true));
        assert_eq!(PermissionInput::default().feed(b"2"), Some(true));
        assert_eq!(PermissionInput::default().feed(b"\t\x03"), Some(false));
    }
}
