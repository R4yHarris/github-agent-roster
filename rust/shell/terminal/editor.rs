use crate::Error;
use crate::shell::{complete_command, strip_vt_only};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorStep {
    Continue { changed: bool },
    Submit(String),
    ClearScreen,
    CancelLine,
    Eof,
}

pub struct LineEditor {
    chars: Vec<char>,
    cursor: usize,
    history: Arc<Vec<String>>,
    history_index: Option<usize>,
    saved_draft: String,
    secret_mode: bool,
    in_bracketed_paste: bool,
    paste_buffer: String,
    pastes_dir: Option<PathBuf>,
    paste_counter: usize,
    kill_buffer: String,
    cwd: PathBuf,
    layout: Option<(usize, usize, usize)>,
}

struct VisualLine {
    text: String,
    start: usize,
    end: usize,
}

fn char_width(ch: char) -> usize {
    if ch.is_control()
        || matches!(ch as u32, 0x0300..=0x036f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0xfe20..=0xfe2f)
    {
        0
    } else if matches!(ch as u32, 0x1100..=0x115f | 0x2329..=0x232a | 0x2e80..=0xa4cf | 0xac00..=0xd7a3 | 0xf900..=0xfaff | 0xfe10..=0xfe19 | 0xfe30..=0xfe6f | 0xff00..=0xff60 | 0x1f300..=0x1faff | 0x20000..=0x3fffd)
    {
        2
    } else {
        1
    }
}

fn visual_lines(chars: &[char], width: usize) -> Vec<VisualLine> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\n' || chars[index] == '\r' {
            lines.push(VisualLine {
                text: chars[start..index].iter().collect(),
                start,
                end: index,
            });
            if chars[index] == '\r' && chars.get(index + 1) == Some(&'\n') {
                index += 1;
            }
            index += 1;
            start = index;
            continue;
        }
        let mut end = start;
        let mut used = 0;
        let mut split = None;
        while end < chars.len() && !matches!(chars[end], '\n' | '\r') {
            let next = char_width(chars[end]);
            if used + next > width && end > start {
                break;
            }
            used += next;
            end += 1;
            if chars[end - 1].is_whitespace() && used >= width / 2 {
                split = Some(end);
            }
        }
        if end == chars.len() || matches!(chars[end], '\n' | '\r') {
            lines.push(VisualLine {
                text: chars[start..end].iter().collect(),
                start,
                end,
            });
            if end == chars.len() {
                return lines;
            }
            index = end;
            if chars[index] == '\r' && chars.get(index + 1) == Some(&'\n') {
                index += 1;
            }
            index += 1;
            start = index;
            continue;
        }
        let boundary = split.unwrap_or(end);
        lines.push(VisualLine {
            text: chars[start..boundary].iter().collect(),
            start,
            end: boundary,
        });
        start = boundary;
        index = boundary;
    }
    if lines.is_empty() || chars.last().is_some_and(|ch| matches!(ch, '\n' | '\r')) {
        lines.push(VisualLine {
            text: String::new(),
            start,
            end: chars.len(),
        });
    }
    lines
}

fn cursor_line(lines: &[VisualLine], cursor: usize) -> (usize, usize) {
    for (index, line) in lines.iter().enumerate() {
        if cursor < line.end
            || index + 1 == lines.len()
            || cursor <= line.end && lines[index + 1].start > line.end
        {
            return (
                index,
                line.text
                    .chars()
                    .take(cursor.saturating_sub(line.start))
                    .map(char_width)
                    .sum(),
            );
        }
    }
    (lines.len().saturating_sub(1), 0)
}

fn composer_cap(rows: usize) -> usize {
    if rows < 12 {
        2
    } else if rows < 18 {
        3
    } else {
        (rows.saturating_sub(8) / 3).clamp(3, 12)
    }
}

fn sensitive_command(chars: &[char]) -> bool {
    let text = chars.iter().collect::<String>();
    let mut words = text.split_whitespace();
    let (Some(command), Some(verb)) = (words.next(), words.next()) else {
        return false;
    };
    (command.eq_ignore_ascii_case("/auth")
        && (verb.eq_ignore_ascii_case("token") || verb.eq_ignore_ascii_case("set")))
        || (command.eq_ignore_ascii_case("/vault") && verb.eq_ignore_ascii_case("set"))
}

fn inline_secret_start(chars: &[char]) -> Option<usize> {
    if !sensitive_command(chars) {
        return None;
    }
    let mut index = chars
        .iter()
        .position(|ch| !ch.is_whitespace())
        .unwrap_or(chars.len());
    let mut words = 0;
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index == chars.len() {
            break;
        }
        if words == 3 {
            return Some(index);
        }
        while index < chars.len() && !chars[index].is_whitespace() {
            index += 1;
        }
        words += 1;
    }
    None
}

impl LineEditor {
    pub fn new(history: Vec<String>, secret_mode: bool) -> Self {
        Self::with_history(Arc::new(history), secret_mode)
    }

    pub(super) fn with_history(history: Arc<Vec<String>>, secret_mode: bool) -> Self {
        Self {
            chars: Vec::new(),
            cursor: 0,
            history,
            history_index: None,
            saved_draft: String::new(),
            secret_mode,
            in_bracketed_paste: false,
            paste_buffer: String::new(),
            pastes_dir: None,
            paste_counter: 0,
            kill_buffer: String::new(),
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            layout: None,
        }
    }

    pub(super) fn with_layout(mut self, cols: usize, rows: usize, prompt: &str) -> Self {
        self.layout = Some((
            cols.saturating_sub(1).max(1),
            strip_vt_only(prompt).chars().map(char_width).sum(),
            composer_cap(rows),
        ));
        self
    }

    pub fn with_cwd(mut self, cwd: &Path) -> Self {
        self.cwd = cwd.to_path_buf();
        self
    }

    pub fn with_pastes_dir(mut self, dir: &Path) -> Self {
        self.pastes_dir = Some(dir.to_path_buf());
        self
    }

    fn flush_bracketed_paste(&mut self) -> bool {
        let pasted = std::mem::take(&mut self.paste_buffer);
        if pasted.is_empty() {
            return false;
        }
        let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n");
        let collapsed = self
            .pastes_dir
            .as_ref()
            .filter(|_| {
                !self.secret_mode
                    && !sensitive_command(&self.chars)
                    && !sensitive_command(&normalized.chars().collect::<Vec<_>>())
            })
            .and_then(|dir| {
                crate::attachments::collapse_large_paste(&normalized, self.paste_counter + 1, dir)
            });
        let to_insert = if let Some((token, _)) = collapsed {
            self.paste_counter += 1;
            token
        } else {
            normalized
        };
        let mut changed = false;
        for ch in to_insert.chars() {
            changed |= self.insert_char(ch);
        }
        changed
    }

    pub fn tab_candidates(&self) -> Vec<String> {
        if self.secret_mode || inline_secret_start(&self.chars).is_some() {
            return Vec::new();
        }
        let current = self.text();
        if current.starts_with('/') && !current.contains(' ') {
            let (matches, _) = complete_command(&current);
            return if matches.len() > 1 {
                matches
            } else {
                Vec::new()
            };
        }
        if let Some(at_pos) = current.rfind('@') {
            if at_pos == 0
                || current
                    .as_bytes()
                    .get(at_pos - 1)
                    .is_some_and(u8::is_ascii_whitespace)
            {
                let partial = &current[at_pos + 1..];
                if !partial.contains(char::is_whitespace) {
                    let matches = crate::attachments::complete_workspace_path(partial, &self.cwd);
                    if matches.len() > 1 {
                        return matches.into_iter().take(12).collect();
                    }
                }
            }
        }
        if let Some(rest) = current
            .strip_prefix("/paste ")
            .or_else(|| current.strip_prefix("/attach "))
        {
            if !rest.contains(char::is_whitespace) {
                let matches = crate::attachments::complete_workspace_path(rest, &self.cwd);
                if matches.len() > 1 {
                    return matches.into_iter().take(12).collect();
                }
            }
        }
        Vec::new()
    }

    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub(in crate::shell) fn set_queue_draft(&mut self, text: &str) -> Result<(), Error> {
        if self.secret_mode || text.len() > 4096 {
            return Err(Error::type_error(
                "Queue recall requires a nonsecret editor and an Ask of at most 4096 bytes.",
            ));
        }
        self.chars = text.chars().collect();
        self.cursor = self.chars.len();
        self.history_index = None;
        self.saved_draft.clear();
        Ok(())
    }

    fn visible_chars(&self) -> Vec<char> {
        let mut visible = self.chars.clone();
        if let Some(start) = inline_secret_start(&visible) {
            for ch in &mut visible[start..] {
                if !ch.is_whitespace() {
                    *ch = '*';
                }
            }
        }
        visible
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            true
        } else {
            false
        }
    }

    pub fn move_right(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    pub fn move_home(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor = 0;
            true
        } else {
            false
        }
    }

    pub fn move_end(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.cursor = self.chars.len();
            true
        } else {
            false
        }
    }

    pub fn move_word_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let mut idx = self.cursor;
        while idx > 0 && self.chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        while idx > 0 && !self.chars[idx - 1].is_whitespace() {
            idx -= 1;
        }
        self.cursor = idx;
        true
    }

    pub fn move_word_right(&mut self) -> bool {
        if self.cursor >= self.chars.len() {
            return false;
        }
        let mut idx = self.cursor;
        while idx < self.chars.len() && !self.chars[idx].is_whitespace() {
            idx += 1;
        }
        while idx < self.chars.len() && self.chars[idx].is_whitespace() {
            idx += 1;
        }
        self.cursor = idx;
        true
    }

    pub fn insert_char(&mut self, ch: char) -> bool {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
        self.history_index = None;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn delete_word_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let end = self.cursor;
        self.move_word_left();
        let start = self.cursor;
        self.kill_buffer = self.chars[start..end].iter().collect();
        self.chars.drain(start..end);
        self.history_index = None;
        true
    }

    pub fn kill_to_end(&mut self) -> bool {
        if self.cursor < self.chars.len() {
            self.kill_buffer = self.chars[self.cursor..].iter().collect();
            self.chars.truncate(self.cursor);
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn kill_to_start(&mut self) -> bool {
        if self.cursor > 0 {
            self.kill_buffer = self.chars[0..self.cursor].iter().collect();
            self.chars.drain(0..self.cursor);
            self.cursor = 0;
            self.history_index = None;
            true
        } else {
            false
        }
    }

    pub fn yank(&mut self) -> bool {
        if self.kill_buffer.is_empty() {
            return false;
        }
        let killed: Vec<char> = self.kill_buffer.chars().collect();
        for ch in killed {
            self.chars.insert(self.cursor, ch);
            self.cursor += 1;
        }
        self.history_index = None;
        true
    }

    pub fn history_up(&mut self) -> bool {
        if self.secret_mode || self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_index {
            None => {
                self.saved_draft = self.text();
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.history_index = Some(next_idx);
        self.chars = self.history[next_idx].chars().collect();
        self.cursor = self.chars.len();
        true
    }

    pub fn history_down(&mut self) -> bool {
        if self.secret_mode {
            return false;
        }
        let Some(idx) = self.history_index else {
            return false;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_index = Some(next_idx);
            self.chars = self.history[next_idx].chars().collect();
            self.cursor = self.chars.len();
        } else {
            self.history_index = None;
            self.chars = self.saved_draft.chars().collect();
            self.cursor = self.chars.len();
        }
        true
    }

    fn vertical(&mut self, offset: isize) -> bool {
        if self.secret_mode || self.history_index.is_some() {
            return if offset < 0 {
                self.history_up()
            } else {
                self.history_down()
            };
        }
        let (cols, prompt, _) = self.layout.unwrap_or((79, 8, 12));
        let width = cols.saturating_sub(prompt + 1).max(1);
        let lines = visual_lines(&self.chars, width);
        let (row, column) = cursor_line(&lines, self.cursor);
        let target = if offset < 0 {
            row.checked_sub(offset.unsigned_abs())
        } else {
            row.checked_add(offset as usize)
        };
        let Some(target) = target.filter(|target| *target < lines.len()) else {
            return if offset < 0 {
                self.history_up()
            } else {
                self.history_down()
            };
        };
        if target == row {
            return false;
        }
        let line = &lines[target];
        let mut used = 0;
        let mut index = 0;
        for ch in line.text.chars() {
            let width = char_width(ch);
            if used + width > column {
                break;
            }
            used += width;
            index += 1;
        }
        self.cursor = (line.start + index).min(line.end);
        true
    }

    fn page(&mut self, down: bool) -> bool {
        if self.history_index.is_some() {
            return if down {
                self.history_down()
            } else {
                self.history_up()
            };
        }
        let (cols, prompt, cap) = self.layout.unwrap_or((79, 8, 6));
        let width = cols.saturating_sub(prompt + 1).max(1);
        let lines = visual_lines(&self.chars, width);
        let (row, _) = cursor_line(&lines, self.cursor);
        let target = if down {
            row.saturating_add(cap).min(lines.len().saturating_sub(1))
        } else {
            row.saturating_sub(cap)
        };
        if target == row {
            return false;
        }
        self.vertical(target as isize - row as isize)
    }

    pub fn tab_complete(&mut self) -> bool {
        if self.secret_mode || inline_secret_start(&self.chars).is_some() {
            return false;
        }
        let current = self.text();
        if current.starts_with('/') && !current.contains(' ') {
            let (matches, _) = complete_command(&current);
            return match matches.as_slice() {
                [only] => {
                    let completed = format!("{only} ");
                    self.chars = completed.chars().collect();
                    self.cursor = self.chars.len();
                    true
                }
                [first, rest @ ..] => {
                    let mut prefix_len = first.len();
                    for m in rest {
                        prefix_len = first
                            .bytes()
                            .zip(m.bytes())
                            .take(prefix_len)
                            .take_while(|(a, b)| a == b)
                            .count();
                    }
                    if prefix_len > current.len() {
                        self.chars = first[..prefix_len].chars().collect();
                        self.cursor = self.chars.len();
                        true
                    } else {
                        false
                    }
                }
                [] => false,
            };
        }
        if let Some(at_pos) = current.rfind('@') {
            if at_pos == 0
                || current
                    .as_bytes()
                    .get(at_pos - 1)
                    .is_some_and(u8::is_ascii_whitespace)
            {
                let partial = &current[at_pos + 1..];
                if !partial.contains(char::is_whitespace) {
                    let matches = crate::attachments::complete_workspace_path(partial, &self.cwd);
                    if let [only] = matches.as_slice() {
                        let suffix = if only.ends_with('/') { "" } else { " " };
                        let next_text = format!("{}@{only}{suffix}", &current[..at_pos]);
                        self.chars = next_text.chars().collect();
                        self.cursor = self.chars.len();
                        return true;
                    }
                }
            }
        }
        if let Some((prefix, rest)) = current
            .strip_prefix("/paste ")
            .map(|r| ("/paste ", r))
            .or_else(|| current.strip_prefix("/attach ").map(|r| ("/attach ", r)))
        {
            if !rest.contains(char::is_whitespace) {
                let matches = crate::attachments::complete_workspace_path(rest, &self.cwd);
                if let [only] = matches.as_slice() {
                    let suffix = if only.ends_with('/') { "" } else { " " };
                    let next_text = format!("{prefix}{only}{suffix}");
                    self.chars = next_text.chars().collect();
                    self.cursor = self.chars.len();
                    return true;
                }
            }
        }
        false
    }

    pub fn feed_bytes(&mut self, pending: &mut Vec<u8>, chunk: &[u8]) -> EditorStep {
        pending.extend_from_slice(chunk);
        let mut changed = false;
        while !pending.is_empty() {
            let b = pending[0];
            match b {
                b'\r' => {
                    if pending.starts_with(b"\r\n") {
                        pending.drain(0..2);
                    } else {
                        pending.drain(0..1);
                    }
                    if self.in_bracketed_paste {
                        self.paste_buffer.push('\n');
                        continue;
                    }
                    if !pending.is_empty() {
                        if !pending.starts_with(b"\x1b[201~") {
                            changed |= self.insert_char('\n');
                        }
                        continue;
                    }
                    if self.cursor == self.chars.len() && self.chars.last() == Some(&'\\') {
                        self.chars.pop();
                        self.cursor = self.chars.len();
                        changed |= self.insert_char('\n');
                        continue;
                    }
                    return EditorStep::Submit(self.text());
                }
                b'\n' => {
                    pending.drain(0..1);
                    if self.in_bracketed_paste {
                        self.paste_buffer.push('\n');
                    } else {
                        changed |= self.insert_char('\n');
                    }
                }
                0x03 => {
                    pending.drain(0..1);
                    if !self.chars.is_empty() {
                        self.chars.clear();
                        self.cursor = 0;
                        self.history_index = None;
                        return EditorStep::CancelLine;
                    }
                    return EditorStep::Eof;
                }
                0x04 => {
                    pending.drain(0..1);
                    if self.chars.is_empty() {
                        return EditorStep::Eof;
                    }
                    changed |= self.delete_forward();
                }
                0x7f | 0x08 => {
                    pending.drain(0..1);
                    changed |= self.backspace();
                }
                0x01 => {
                    pending.drain(0..1);
                    changed |= self.move_home();
                }
                0x05 => {
                    pending.drain(0..1);
                    changed |= self.move_end();
                }
                0x02 => {
                    pending.drain(0..1);
                    changed |= self.move_left();
                }
                0x06 => {
                    pending.drain(0..1);
                    changed |= self.move_right();
                }
                0x10 => {
                    pending.drain(0..1);
                    changed |= self.history_up();
                }
                0x0e => {
                    pending.drain(0..1);
                    changed |= self.history_down();
                }
                0x0b => {
                    pending.drain(0..1);
                    changed |= self.kill_to_end();
                }
                0x15 => {
                    pending.drain(0..1);
                    changed |= self.kill_to_start();
                }
                0x17 => {
                    pending.drain(0..1);
                    changed |= self.delete_word_left();
                }
                0x19 => {
                    pending.drain(0..1);
                    changed |= self.yank();
                }
                0x0c => {
                    pending.drain(0..1);
                    return EditorStep::ClearScreen;
                }
                b'\t' => {
                    pending.drain(0..1);
                    changed |= self.tab_complete();
                }
                0x1b => {
                    if pending.len() == 1 {
                        break;
                    }
                    if pending[1] == b'[' {
                        let final_pos =
                            pending.iter().enumerate().skip(2).find_map(|(idx, &byte)| {
                                (0x40..=0x7e).contains(&byte).then_some(idx)
                            });
                        let Some(end_idx) = final_pos else {
                            if pending.len() < 16 {
                                break;
                            }
                            pending.clear();
                            continue;
                        };
                        let seq = pending[2..=end_idx].to_vec();
                        pending.drain(0..=end_idx);
                        match seq.as_slice() {
                            b"200~" => {
                                self.in_bracketed_paste = true;
                                self.paste_buffer.clear();
                            }
                            b"201~" => {
                                self.in_bracketed_paste = false;
                                changed |= self.flush_bracketed_paste();
                            }
                            b"13;2u" | b"13;3u" | b"13;5u" | b"27;2;13~" | b"27;3;13~"
                            | b"27;5;13~" => {
                                changed |= self.insert_char('\n');
                            }
                            b"A" => changed |= self.vertical(-1),
                            b"B" => changed |= self.vertical(1),
                            b"5~" => changed |= self.page(false),
                            b"6~" => changed |= self.page(true),
                            b"C" => changed |= self.move_right(),
                            b"D" => changed |= self.move_left(),
                            b"H" | b"1~" | b"7~" => changed |= self.move_home(),
                            b"F" | b"4~" | b"8~" => changed |= self.move_end(),
                            b"3~" => changed |= self.delete_forward(),
                            b"1;5D" | b"1;3D" | b"5D" => changed |= self.move_word_left(),
                            b"1;5C" | b"1;3C" | b"5C" => changed |= self.move_word_right(),
                            b"1;2D"
                                if self.chars.is_empty()
                                    && !self.secret_mode
                                    && !self.in_bracketed_paste
                                    && pending.is_empty() =>
                            {
                                return EditorStep::Submit("/queue recall 1".to_owned());
                            }
                            b"1;2D" => changed |= self.move_left(),
                            b"3;5~" => changed |= self.delete_word_left(),
                            _ => {}
                        }
                    } else if pending[1] == b'O' {
                        if pending.len() < 3 {
                            break;
                        }
                        let code = pending[2];
                        pending.drain(0..3);
                        match code {
                            b'A' => changed |= self.vertical(-1),
                            b'B' => changed |= self.vertical(1),
                            b'C' => changed |= self.move_right(),
                            b'D' => changed |= self.move_left(),
                            b'H' => changed |= self.move_home(),
                            b'F' => changed |= self.move_end(),
                            _ => {}
                        }
                    } else {
                        let code = pending[1];
                        pending.drain(0..2);
                        match code {
                            b'\r' | b'\n' => changed |= self.insert_char('\n'),
                            b'b' | b'B' => changed |= self.move_word_left(),
                            b'f' | b'F' => changed |= self.move_word_right(),
                            0x7f | 0x08 => changed |= self.delete_word_left(),
                            _ => {}
                        }
                    }
                }
                0x00..=0x1f => {
                    pending.drain(0..1);
                }
                _ => {
                    let char_len = if b < 0x80 {
                        1
                    } else if (b & 0xe0) == 0xc0 {
                        2
                    } else if (b & 0xf0) == 0xe0 {
                        3
                    } else if (b & 0xf8) == 0xf0 {
                        4
                    } else {
                        1
                    };
                    if pending.len() < char_len {
                        break;
                    }
                    if let Ok(s) = std::str::from_utf8(&pending[..char_len]) {
                        if let Some(ch) = s.chars().next() {
                            if self.in_bracketed_paste {
                                self.paste_buffer.push(ch);
                            } else {
                                changed |= self.insert_char(ch);
                            }
                        }
                    }
                    pending.drain(0..char_len);
                }
            }
        }
        EditorStep::Continue { changed }
    }
}

pub(in crate::shell) fn format_multiline_editor_repaint(
    prompt_str: &str,
    editor: &LineEditor,
    prev_cursor_row: &mut usize,
    cols: usize,
) -> String {
    if let Some((width, prompt_width, cap)) = editor.layout {
        return format_capped_editor(
            prompt_str,
            editor,
            prev_cursor_row,
            width,
            prompt_width,
            cap,
        );
    }
    let wrap_width = cols.saturating_sub(1).max(1);
    let prompt_len = strip_vt_only(prompt_str).chars().count();
    let mut seq = String::new();
    if *prev_cursor_row > 0 {
        seq.push_str(&format!("\x1b[{}A", *prev_cursor_row));
    }
    seq.push_str("\r\x1b[J");
    seq.push_str(prompt_str);
    let mut row = prompt_len / wrap_width;
    let mut col = prompt_len % wrap_width;
    let mut target_row = row;
    let mut target_col = col;
    let visible = editor.visible_chars();
    for (idx, &ch) in visible.iter().enumerate() {
        if idx == editor.cursor() {
            target_row = row;
            target_col = col;
        }
        if ch == '\n' {
            seq.push_str("\r\n");
            row += 1;
            col = 0;
            continue;
        }
        if col == 0
            && (row > 0 || prompt_len > 0)
            && (idx > 0 || prompt_len >= wrap_width)
            && !seq.ends_with("\r\n")
        {
            seq.push_str("\r\n");
        }
        seq.push(ch);
        col += 1;
        if col >= wrap_width {
            seq.push_str("\r\n");
            row += 1;
            col = 0;
        }
    }
    if editor.cursor() >= editor.chars.len() {
        target_row = row;
        target_col = col;
    }
    let end_row = row;
    if end_row > target_row {
        seq.push_str(&format!("\x1b[{}A", end_row - target_row));
    }
    seq.push('\r');
    if target_col > 0 {
        seq.push_str(&format!("\x1b[{target_col}C"));
    }
    *prev_cursor_row = target_row;
    seq
}

fn format_capped_editor(
    prompt: &str,
    editor: &LineEditor,
    prev: &mut usize,
    cols: usize,
    prompt_width: usize,
    cap: usize,
) -> String {
    let width = cols.saturating_sub(prompt_width + 1).max(1);
    let visible = editor.visible_chars();
    let lines = visual_lines(&visible, width);
    let (cursor_row, cursor_col) = cursor_line(&lines, editor.cursor());
    let overflow = lines.len() > cap;
    let content_rows = if overflow {
        cap.saturating_sub(1).max(1)
    } else {
        lines.len().max(1)
    };
    let max_scroll = lines.len().saturating_sub(content_rows);
    let scroll = if cursor_row < content_rows {
        0
    } else {
        cursor_row.saturating_sub(content_rows - 1).min(max_scroll)
    };
    let above = scroll;
    let below = lines.len().saturating_sub(scroll + content_rows);
    let mut sequence = String::new();
    if *prev > 0 {
        sequence.push_str(&format!("\x1b[{}A", *prev));
    }
    sequence.push_str("\r\x1b[J");
    let indicator = usize::from(overflow);
    if overflow {
        let meta = format!(
            "▲ {above} above · lines {}-{} of {} · ▼ {below} below · ↑/↓ · PgUp/PgDn",
            scroll + 1,
            (scroll + content_rows).min(lines.len()),
            lines.len()
        );
        sequence.push_str(
            &meta
                .chars()
                .take(cols.saturating_sub(1))
                .collect::<String>(),
        );
        sequence.push_str("\r\n");
    }
    let gutter = if prompt_width >= 3 {
        format!("{}│ ", " ".repeat(prompt_width.saturating_sub(2)))
    } else {
        " ".repeat(prompt_width)
    };
    for (index, line) in lines.iter().skip(scroll).take(content_rows).enumerate() {
        if index > 0 {
            sequence.push_str("\r\n");
        }
        if scroll + index == 0 {
            sequence.push_str(prompt);
        } else {
            sequence.push_str(&gutter);
        }
        sequence.push_str(&line.text);
    }
    let end = indicator + content_rows.saturating_sub(1);
    let cursor_screen = indicator + cursor_row.saturating_sub(scroll);
    if end > cursor_screen {
        sequence.push_str(&format!("\x1b[{}A", end - cursor_screen));
    }
    sequence.push('\r');
    let cursor_column = (prompt_width + cursor_col).min(cols.saturating_sub(1));
    if cursor_column > 0 {
        sequence.push_str(&format!("\x1b[{cursor_column}C"));
    }
    *prev = cursor_screen;
    sequence
}

pub(super) fn repaint_editor_line(
    stdout: &mut std::io::Stdout,
    prompt_str: &str,
    editor: &LineEditor,
    prev_cursor_row: &mut usize,
    cols: usize,
) -> Result<(), Error> {
    if editor.secret_mode {
        return Ok(());
    }
    let seq = format_multiline_editor_repaint(prompt_str, editor, prev_cursor_row, cols);
    stdout
        .write_all(seq.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| Error::new("Error", e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_secret_values_are_masked_before_repaint() {
        let mut editor = LineEditor::new(Vec::new(), false).with_layout(80, 24, "roster> ");
        for ch in "/auth token PROOF hidden-value".chars() {
            editor.insert_char(ch);
        }
        let mut previous = 0;
        let output = format_multiline_editor_repaint("roster> ", &editor, &mut previous, 80);
        assert!(output.contains("/auth token PROOF"));
        assert!(!output.contains("hidden-value"));
        assert!(output.contains("************"));
        let spaced = " /vault   set  PROOF  hidden-value";
        let mut editor = LineEditor::new(Vec::new(), false);
        for ch in spaced.chars() {
            editor.insert_char(ch);
        }
        assert!(
            !editor
                .visible_chars()
                .iter()
                .collect::<String>()
                .contains("hidden-value")
        );
    }

    #[test]
    fn editor_caps_visible_rows_and_navigates_explicit_lines_before_history() {
        let mut editor =
            LineEditor::new(vec!["history".to_owned()], false).with_layout(80, 24, "roster> ");
        let mut pending = Vec::new();
        for index in 1..=12 {
            let _ = editor.feed_bytes(&mut pending, format!("Requirement {index}").as_bytes());
            if index < 12 {
                let _ = editor.feed_bytes(&mut pending, b"\x1b[13;2u");
            }
        }
        let mut previous = 0;
        let painted = format_multiline_editor_repaint("roster> ", &editor, &mut previous, 80);
        assert!(painted.contains("▲ 8 above"));
        assert!(painted.contains("lines 9-12 of 12"));
        assert!(painted.contains("Requirement 12"));
        assert!(!painted.contains("Requirement 1\r\n"));
        let _ = editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(editor.text().lines().last(), Some("Requirement 12"));
        assert!(editor.cursor() < editor.text().chars().count());
        let _ = editor.feed_bytes(&mut pending, b"\x1b[5~");
        assert!(editor.cursor() < editor.text().find("Requirement 8").unwrap_or(0));
    }

    #[test]
    fn line_editor_supports_arrow_navigation_midline_edits_history_and_tab_completion()
    -> Result<(), Error> {
        let history = vec!["/status".to_owned(), "/fleet list".to_owned()];
        let mut editor = LineEditor::new(history, false);
        let mut pending = Vec::new();

        let step = editor.feed_bytes(&mut pending, b"hello world");
        assert_eq!(step, EditorStep::Continue { changed: true });
        assert_eq!(editor.text(), "hello world");
        assert_eq!(editor.cursor(), 11);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[D\x1b[D\x1b[D\x1b[D\x1b[D");
        assert_eq!(editor.cursor(), 6);
        let _ = editor.feed_bytes(&mut pending, b"brave ");
        assert_eq!(editor.text(), "hello brave world");
        assert_eq!(editor.cursor(), 12);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[H");
        assert_eq!(editor.cursor(), 0);
        let _ = editor.feed_bytes(&mut pending, b"\x1b[3~H");
        assert_eq!(editor.text(), "Hello brave world");
        assert_eq!(editor.cursor(), 1);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[F");
        assert_eq!(editor.cursor(), 17);
        let _ = editor.feed_bytes(&mut pending, b"\x1b[1;5D");
        assert_eq!(editor.cursor(), 12);
        let _ = editor.feed_bytes(&mut pending, b"\x17");
        assert_eq!(editor.text(), "Hello world");
        assert_eq!(editor.cursor(), 6);

        let _ = editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(editor.text(), "/fleet list");
        let _ = editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(editor.text(), "/status");
        let _ = editor.feed_bytes(&mut pending, b"\x1b[B");
        assert_eq!(editor.text(), "/fleet list");
        let _ = editor.feed_bytes(&mut pending, b"\x1b[B");
        assert_eq!(editor.text(), "Hello world");

        let cancel = editor.feed_bytes(&mut pending, b"\x03");
        assert_eq!(cancel, EditorStep::CancelLine);
        assert_eq!(editor.text(), "");
        assert_eq!(editor.cursor(), 0);

        let _ = editor.feed_bytes(&mut pending, b"/chek\x7fckp\t");
        assert_eq!(editor.text(), "/checkpoints ");

        let submit = editor.feed_bytes(&mut pending, b"\r");
        assert_eq!(submit, EditorStep::Submit("/checkpoints ".to_owned()));

        let long_cmd = "What dev drives and repositories are on this windows PC, make me a nice markdown file with the list and state of them and place it in the current C:\\Users\\harrr directory.";
        let mut ml_editor = LineEditor::new(vec![long_cmd.to_owned()], false);
        let mut prev_row = 0_usize;
        let _ = ml_editor.feed_bytes(&mut pending, b"\x1b[A");
        assert_eq!(ml_editor.text(), long_cmd);
        let painted_up = format_multiline_editor_repaint("roster> ", &ml_editor, &mut prev_row, 80);
        assert!(painted_up.contains("\r\n"));
        assert_eq!(prev_row, 2);
        let _ = ml_editor.feed_bytes(&mut pending, b"\x1b[B");
        assert_eq!(ml_editor.text(), "");
        let painted_down =
            format_multiline_editor_repaint("roster> ", &ml_editor, &mut prev_row, 80);
        assert!(painted_down.starts_with("\x1b[2A\r\x1b[J"));
        assert_eq!(prev_row, 0);
        Ok(())
    }

    #[test]
    fn shift_left_recalls_only_an_empty_editor_and_queue_drafts_prefill_safely() -> Result<(), Error>
    {
        let mut editor = LineEditor::new(Vec::new(), false);
        let mut pending = Vec::new();
        assert_eq!(
            editor.feed_bytes(&mut pending, b"\x1b[1;2D"),
            EditorStep::Submit("/queue recall 1".to_owned())
        );
        editor.set_queue_draft("Queued Ask\nSecond line")?;
        assert_eq!(editor.text(), "Queued Ask\nSecond line");
        assert_eq!(editor.cursor(), "Queued Ask\nSecond line".chars().count());
        let _ = editor.feed_bytes(&mut pending, b"\x1b[1;2D");
        assert_eq!(editor.text(), "Queued Ask\nSecond line");
        assert_eq!(
            editor.cursor(),
            "Queued Ask\nSecond line".chars().count() - 1
        );
        let mut secret = LineEditor::new(Vec::new(), true);
        assert!(secret.set_queue_draft("not allowed").is_err());
        assert_eq!(
            secret.feed_bytes(&mut pending, b"\x1b[1;2D"),
            EditorStep::Continue { changed: false }
        );
        let mut multiline = LineEditor::new(Vec::new(), false);
        let _ = multiline.feed_bytes(&mut pending, b"first\nsecond");
        assert_eq!(multiline.text(), "first\nsecond");
        assert_eq!(
            multiline.feed_bytes(&mut pending, b"\r"),
            EditorStep::Submit("first\nsecond".to_owned())
        );
        Ok(())
    }
}
