use crate::Error;
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::process::Command as StdCommand;

#[cfg(windows)]
pub(super) struct RawTerminalGuard {
    pub(super) in_handle: winsafe::HSTD,
    orig_in_mode: winsafe::co::CONSOLE,
    out_handle: Option<(winsafe::HSTD, winsafe::co::CONSOLE)>,
}

#[cfg(windows)]
impl RawTerminalGuard {
    pub(super) fn enter() -> Option<Self> {
        use winsafe::{self as w, co, prelude::*};
        let mut in_guard = w::HSTD::GetStdHandle(co::STD_HANDLE::INPUT).ok()?;
        let in_handle = in_guard.leak();
        let orig_in_mode = in_handle.GetConsoleMode().ok()?;
        let mut raw_in = orig_in_mode;
        raw_in &= !(co::CONSOLE::ENABLE_LINE_INPUT
            | co::CONSOLE::ENABLE_ECHO_INPUT
            | co::CONSOLE::ENABLE_PROCESSED_INPUT);
        raw_in |= co::CONSOLE::ENABLE_VIRTUAL_TERMINAL_INPUT;
        in_handle.SetConsoleMode(raw_in).ok()?;
        let out_handle = w::HSTD::GetStdHandle(co::STD_HANDLE::OUTPUT)
            .ok()
            .and_then(|mut g| {
                let h = g.leak();
                let orig_out = h.GetConsoleMode().ok()?;
                let _ = h.SetConsoleMode(
                    orig_out
                        | co::CONSOLE::ENABLE_PROCESSED_OUTPUT
                        | co::CONSOLE::ENABLE_VIRTUAL_TERMINAL_PROCESSING,
                );
                Some((h, orig_out))
            });
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004h")
            .and_then(|()| std::io::stdout().flush());
        Some(Self {
            in_handle,
            orig_in_mode,
            out_handle,
        })
    }

    pub(super) fn read_chunk(&self) -> Result<Vec<u8>, Error> {
        use winsafe::{self as w, prelude::*};
        let mut wbuf = w::WString::new_alloc_buf(64);
        let n = self
            .in_handle
            .ReadConsole(&mut wbuf, None)
            .map_err(|e| Error::new("Error", e.to_string()))?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let slice = &wbuf.as_slice()[..n as usize];
        Ok(String::from_utf16_lossy(slice).into_bytes())
    }
}

#[cfg(windows)]
impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        use winsafe::prelude::*;
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004l")
            .and_then(|()| std::io::stdout().flush());
        let _ = self.in_handle.SetConsoleMode(self.orig_in_mode);
        if let Some((ref out_h, orig_out)) = self.out_handle {
            let _ = out_h.SetConsoleMode(orig_out);
        }
    }
}

#[cfg(unix)]
pub(super) struct RawTerminalGuard {
    saved_stty: String,
}

#[cfg(unix)]
impl RawTerminalGuard {
    pub(super) fn enter() -> Option<Self> {
        use std::io::IsTerminal;
        use std::process::Stdio;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return None;
        }
        let out = StdCommand::new("stty")
            .arg("-g")
            .stdin(Stdio::inherit())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let saved_stty = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        if saved_stty.is_empty() {
            return None;
        }
        let status = StdCommand::new("stty")
            .args([
                "-icanon", "-echo", "-isig", "-icrnl", "min", "1", "time", "0",
            ])
            .stdin(Stdio::inherit())
            .status()
            .ok()?;
        if !status.success() {
            return None;
        }
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004h")
            .and_then(|()| std::io::stdout().flush());
        Some(Self { saved_stty })
    }

    pub(super) fn read_chunk(&self) -> Result<Vec<u8>, Error> {
        let mut buf = [0_u8; 64];
        let n = std::io::stdin()
            .read(&mut buf)
            .map_err(|e| Error::new("Error", e.to_string()))?;
        Ok(buf[..n].to_vec())
    }
}

#[cfg(unix)]
impl Drop for RawTerminalGuard {
    fn drop(&mut self) {
        use std::process::Stdio;
        let _ = std::io::stdout()
            .write_all(b"\x1b[?2004l")
            .and_then(|()| std::io::stdout().flush());
        let _ = StdCommand::new("stty")
            .arg(&self.saved_stty)
            .stdin(Stdio::inherit())
            .status();
    }
}
