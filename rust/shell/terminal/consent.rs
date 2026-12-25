use super::raw::RawTerminalGuard;
use crate::Error;
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) enum PermissionChoice {
    Deny,
    Once,
    Session,
    Permanent,
}

impl PermissionChoice {
    pub(in crate::shell) fn allows(self) -> bool {
        self != Self::Deny
    }

    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Deny => "Deny",
            Self::Once => "Allow once",
            Self::Session => "Allow for this session",
            Self::Permanent => "Allow permanently",
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Once,
            2 => Self::Session,
            3 => Self::Permanent,
            _ => Self::Deny,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) struct PermissionOptions {
    pub(in crate::shell) session: bool,
    pub(in crate::shell) permanent: bool,
}

impl Default for PermissionOptions {
    fn default() -> Self {
        Self {
            session: true,
            permanent: true,
        }
    }
}

impl PermissionOptions {
    fn enabled(self, index: usize) -> bool {
        match index {
            2 => self.session,
            3 => self.permanent,
            _ => true,
        }
    }
}

struct PermissionInput {
    selected: usize,
    options: PermissionOptions,
    help: bool,
    pasting: bool,
    pending: Vec<u8>,
}

impl PermissionInput {
    fn new(options: PermissionOptions) -> Self {
        Self {
            selected: 0,
            options,
            help: false,
            pasting: false,
            pending: Vec::new(),
        }
    }

    fn move_selection(&mut self, forward: bool) {
        for _ in 0..4 {
            self.selected = if forward {
                (self.selected + 1) % 4
            } else {
                (self.selected + 3) % 4
            };
            if self.options.enabled(self.selected) {
                break;
            }
        }
    }

    fn select_edge(&mut self, first: bool) {
        self.selected = if first {
            0
        } else {
            (0..4)
                .rev()
                .find(|index| self.options.enabled(*index))
                .unwrap_or(0)
        };
    }
}

impl PermissionInput {
    fn feed(&mut self, chunk: &[u8]) -> Option<PermissionChoice> {
        const START: &[u8] = b"\x1b[200~";
        const END: &[u8] = b"\x1b[201~";
        if chunk.is_empty() || chunk.iter().any(|byte| matches!(byte, 3 | 4)) {
            return Some(PermissionChoice::Deny);
        }
        self.pending.extend_from_slice(chunk);
        if self.pasting || self.pending.windows(START.len()).any(|s| s == START) {
            self.selected = 0;
            self.pasting = !self.pending.windows(END.len()).any(|s| s == END);
            if self.pasting {
                let remove = self.pending.len().saturating_sub(END.len() - 1);
                self.pending.drain(..remove);
            } else {
                self.pending.clear();
            }
            return None;
        }
        let mut index = 0;
        while index < self.pending.len() {
            let byte = self.pending[index];
            if byte == 0x1b {
                let rest = &self.pending[index..];
                if START.starts_with(rest) && rest.len() < START.len() {
                    self.pending.drain(..index);
                    return None;
                }
                if rest.starts_with(b"\x1b[H")
                    || rest.starts_with(b"\x1b[1~")
                    || rest.starts_with(b"\x1b[7~")
                {
                    let advance = if rest.starts_with(b"\x1b[H") { 3 } else { 4 };
                    self.select_edge(true);
                    index += advance;
                    continue;
                }
                if rest.starts_with(b"\x1b[F")
                    || rest.starts_with(b"\x1b[4~")
                    || rest.starts_with(b"\x1b[8~")
                {
                    let advance = if rest.starts_with(b"\x1b[F") { 3 } else { 4 };
                    self.select_edge(false);
                    index += advance;
                    continue;
                }
                if rest.starts_with(b"\x1b[A")
                    || rest.starts_with(b"\x1b[Z")
                    || rest.starts_with(b"\x1b[1;5A")
                {
                    let advance = if rest.starts_with(b"\x1b[1;5A") { 6 } else { 3 };
                    self.move_selection(false);
                    index += advance;
                    continue;
                }
                if rest.starts_with(b"\x1b[B") || rest.starts_with(b"\x1b[1;5B") {
                    let advance = if rest.starts_with(b"\x1b[B") { 3 } else { 6 };
                    self.move_selection(true);
                    index += advance;
                    continue;
                }
                if rest.len() < 3 && (b"\x1b[".starts_with(rest) || b"\x1b[Z".starts_with(rest)) {
                    self.pending.drain(..index);
                    return None;
                }
                if rest == b"\x1b" {
                    self.pending.drain(..index);
                    return None;
                }
                self.selected = 0;
                index += 1;
                continue;
            }
            match byte {
                b'\t' => self.move_selection(true),
                b'?' | b'h' | b'H' => self.help = !self.help,
                b'1' | b'n' | b'N' => {
                    self.pending.clear();
                    return Some(PermissionChoice::Deny);
                }
                b'2' | b'y' | b'Y' => {
                    self.pending.clear();
                    return Some(PermissionChoice::Once);
                }
                b'3' if self.options.session => {
                    self.pending.clear();
                    return Some(PermissionChoice::Session);
                }
                b's' | b'S' if self.options.session => {
                    self.pending.clear();
                    return Some(PermissionChoice::Session);
                }
                b'4' if self.options.permanent => {
                    self.pending.clear();
                    return Some(PermissionChoice::Permanent);
                }
                b'a' | b'A' if self.options.permanent => {
                    self.pending.clear();
                    return Some(PermissionChoice::Permanent);
                }
                b' ' | b'\r' | b'\n' => {
                    let choice = PermissionChoice::from_index(self.selected);
                    self.pending.clear();
                    return Some(choice);
                }
                _ => self.selected = 0,
            }
            index += 1;
        }
        self.pending.clear();
        None
    }
}

pub(in crate::shell) fn permission_hint(options: PermissionOptions) -> String {
    let mut choices = vec!["1 Deny", "2 Allow once"];
    if options.session {
        choices.push("3 Allow for this session");
    }
    if options.permanent {
        choices.push("4 Allow permanently");
    }
    let keys = if options.permanent {
        "1-4 (n/y/s/a)"
    } else if options.session {
        "1-3 (n/y/s)"
    } else {
        "1-2 (n/y)"
    };
    format!(
        "{}\nUp/Down then Enter, or press {keys}. Esc/Ctrl+C denies; ? help.",
        choices.join(" | ")
    )
}

fn permission_frame(
    selected: usize,
    options: PermissionOptions,
    color: bool,
    columns: usize,
    help: bool,
) -> String {
    let fit = |text: &str| {
        text.chars()
            .take(columns.saturating_sub(1).max(1))
            .collect::<String>()
    };
    let mut lines = vec!["Permission request - choose a scope".to_owned()];
    for index in 0..4 {
        let choice = PermissionChoice::from_index(index);
        let enabled = options.enabled(index);
        let marker = if index == selected { ">" } else { " " };
        let suffix = if !enabled {
            " (unavailable for this action)"
        } else {
            ""
        };
        let line = format!("{marker} {}. {}{suffix}", index + 1, choice.label());
        let line = fit(&line);
        let styled = if color && index == selected {
            format!("\x1b[7;36m{line}\x1b[0m")
        } else if color && !enabled {
            format!("\x1b[90m{line}\x1b[0m")
        } else {
            line
        };
        lines.push(styled);
    }
    lines[0] = fit(&lines[0]);
    let keys = if options.permanent {
        "1-4 or n/y/s/a"
    } else if options.session {
        "1-3 or n/y/s"
    } else {
        "1-2 or n/y"
    };
    let hint = format!("Up/Down select | Enter confirm | {keys} | ? help | Esc deny");
    lines.push(fit(if help {
        "Once: not saved | Session: process | Permanent: machine | Esc/Ctrl+C deny"
    } else {
        &hint
    }));
    lines.join("\r\n")
}

pub(in crate::shell) fn flush_permission_input() -> Result<(), Error> {
    #[cfg(windows)]
    {
        use std::io::IsTerminal;
        use winsafe::prelude::*;
        if std::io::stdin().is_terminal() {
            let mut handle = winsafe::HSTD::GetStdHandle(winsafe::co::STD_HANDLE::INPUT)
                .map_err(|e| Error::new("TerminalError", e.to_string()))?;
            handle.leak().FlushConsoleInputBuffer().map_err(|e| {
                Error::new(
                    "TerminalError",
                    format!("Cannot clear pending permission input: {e}"),
                )
            })?;
        }
    }
    Ok(())
}

pub(in crate::shell) fn permission_menu(
    options: PermissionOptions,
) -> Result<PermissionChoice, Error> {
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
    let mut stdout = std::io::stdout();
    let mut input = PermissionInput::new(options);
    let failure = |e| Error::new("TerminalError", format!("Permission menu: {e}"));
    let color = std::env::var_os("NO_COLOR").is_none();
    let mut painted = false;
    loop {
        let frame = permission_frame(
            input.selected,
            options,
            color,
            super::terminal_columns(),
            input.help,
        );
        let prefix = if painted { "\x1b[5A\r" } else { "" };
        let sequence = format!(
            "{prefix}\x1b[2K\x1b[?2026h{}\x1b[?2026l",
            frame.replace("\r\n", "\r\n\x1b[2K")
        );
        stdout
            .write_all(sequence.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(failure)?;
        painted = true;
        let chunk = guard.read_chunk()?;
        if chunk == b"\x1b" {
            let clear = "\x1b[5A\r\x1b[J";
            writeln!(stdout, "{clear}Decision: Deny.")
                .and_then(|()| stdout.flush())
                .map_err(failure)?;
            return Ok(PermissionChoice::Deny);
        }
        if let Some(answer) = input.feed(&chunk) {
            let clear = "\x1b[5A\r\x1b[J";
            writeln!(stdout, "{clear}Decision: {}.", answer.label())
                .and_then(|()| stdout.flush())
                .map_err(failure)?;
            return Ok(answer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_input_requires_a_fresh_choice_after_a_split_paste() {
        for width in 1..=24 {
            let mut input = PermissionInput::new(PermissionOptions::default());
            assert_eq!(input.feed(b"\t"), None);
            for chunk in b"\x1b[200~2\r\x1b[B\r2\x1b[201~".chunks(width) {
                assert_eq!(input.feed(chunk), None);
            }
            assert_eq!(input.feed(b"\r"), Some(PermissionChoice::Deny));
        }
        let mut input = PermissionInput::new(PermissionOptions::default());
        assert_eq!(input.feed(b"\x1b["), None);
        assert_eq!(input.feed(b"B\r"), Some(PermissionChoice::Once));
        assert_eq!(
            PermissionInput::new(PermissionOptions::default()).feed(b"2"),
            Some(PermissionChoice::Once)
        );
        assert_eq!(
            PermissionInput::new(PermissionOptions::default()).feed(b"\t\x03"),
            Some(PermissionChoice::Deny)
        );
    }

    #[test]
    fn permission_input_supports_all_scopes_and_disabled_choices() {
        let options = PermissionOptions::default();
        assert_eq!(
            PermissionInput::new(options).feed(b"3"),
            Some(PermissionChoice::Session)
        );
        assert_eq!(
            PermissionInput::new(options).feed(b"4"),
            Some(PermissionChoice::Permanent)
        );
        let mut input = PermissionInput::new(options);
        assert_eq!(input.feed(b"\x1b[B"), None);
        assert_eq!(input.feed(b"\x1b[B"), None);
        assert_eq!(input.feed(b"\r"), Some(PermissionChoice::Session));
        let disabled = PermissionOptions {
            session: true,
            permanent: false,
        };
        let mut input = PermissionInput::new(disabled);
        assert_eq!(input.feed(b"4"), None);
        assert_eq!(input.feed(b"\x1b[A"), None);
        assert_eq!(input.feed(b"\r"), Some(PermissionChoice::Session));
        let frame = permission_frame(3, disabled, false, 80, false);
        assert!(frame.contains("4. Allow permanently (unavailable for this action)"));
        assert!(frame.contains("1-3 or n/y/s"));
        assert!(permission_frame(0, options, false, 80, false).contains("1-4 or n/y/s/a"));
        assert!(permission_hint(options).lines().all(|line| line.len() < 80));
        assert_eq!(
            PermissionInput::new(options).feed(b"s"),
            Some(PermissionChoice::Session)
        );
        assert_eq!(
            PermissionInput::new(options).feed(b"a"),
            Some(PermissionChoice::Permanent)
        );
        let mut input = PermissionInput::new(options);
        assert_eq!(input.feed(b"?"), None);
        assert!(input.help);
        assert_eq!(input.feed(b"\x1b[F"), None);
        assert_eq!(input.feed(b"\r"), Some(PermissionChoice::Permanent));
        let mut input = PermissionInput::new(options);
        assert_eq!(input.feed(b"\x1b[F"), None);
        assert_eq!(input.feed(b"\x1b[H"), None);
        assert_eq!(input.feed(b" "), Some(PermissionChoice::Deny));
    }
}
