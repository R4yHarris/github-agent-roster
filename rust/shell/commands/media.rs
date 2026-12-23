use crate::Error;
use crate::shell::{ShellAction, ShellSession, is_protected_agent_edit_path};
use std::path::Path;

impl ShellSession {
    pub(super) fn command_paste(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_paste_command(raw_args)?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_copy(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_copy_command(raw_args)?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) fn command_export(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = self.handle_export_command(raw_args)?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    pub(super) async fn command_voice(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let out = Box::pin(self.handle_voice_command(raw_args)).await?;
        Ok(ShellAction::Continue(self.redact_text(&out)?))
    }

    fn paste_file(&mut self, path: &Path) -> Result<String, Error> {
        let attachment = self.attach_file(path, None)?;
        let badge = crate::attachments::format_attachment_badge(attachment);
        Ok(format!(
            "{badge}\nAttached #{}: {} ({}). Reference it as #{} or by filename in any subsequent prompt.\n",
            attachment.id,
            attachment.name,
            attachment.path.display(),
            attachment.id
        ))
    }

    pub fn handle_paste_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if trimmed == "list" {
            return Ok(crate::attachments::format_attachment_list(
                &self.attachments,
            ));
        }
        if trimmed == "clear" {
            let count = self.attachments.len();
            self.attachments.clear();
            return Ok(format!("Cleared {count} session attachment(s).\n"));
        }
        if let Some(rest) = trimmed.strip_prefix("drop") {
            let idx_str = rest.trim().trim_start_matches('#');
            let idx = idx_str
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| Error::type_error("Use /paste drop N."))?;
            let before = self.attachments.len();
            self.attachments.retain(|a| a.id != idx);
            if self.attachments.len() == before {
                return Err(Error::new(
                    "Error",
                    format!("No session attachment #{idx}."),
                ));
            }
            return Ok(format!("Dropped attachment #{idx}.\n"));
        }
        if !trimmed.is_empty() {
            let multi =
                crate::attachments::detect_file_drops(trimmed, &self.cwd, &self.environment);
            if multi.len() > 1 || (multi.len() == 1 && multi[0].remainder.is_empty()) {
                let mut out = String::new();
                for hit in multi {
                    out.push_str(&self.paste_file(&hit.path)?);
                }
                return Ok(out);
            }
            let resolved = crate::attachments::resolve_attachment_candidate(
                trimmed,
                &self.cwd,
                &self.environment,
            )
            .ok_or_else(|| Error::new("Error", format!("Attachment file not found: {trimmed}")))?;
            return self.paste_file(&resolved);
        }
        let storage_root = self.session_storage_root();
        let att_dir = storage_root.join("attachments");
        let pastes_dir = storage_root.join("pastes");
        let next_id = self.next_attachment_id()?;
        match crate::attachments::capture_clipboard(&att_dir, &pastes_dir, next_id)? {
            crate::attachments::ClipboardCapture::Files(paths) => {
                let mut out = String::new();
                for path in paths {
                    let att = self.attach_file(&path, None)?;
                    let badge = crate::attachments::format_attachment_badge(att);
                    out.push_str(&format!(
                        "{badge}\nAttached #{} from clipboard: {} ({}).\n",
                        att.id,
                        att.name,
                        att.path.display()
                    ));
                }
                Ok(out)
            }
            crate::attachments::ClipboardCapture::Image(path)
            | crate::attachments::ClipboardCapture::File(path) => {
                let att = self.attach_file(&path, None)?;
                let badge = crate::attachments::format_attachment_badge(att);
                Ok(format!(
                    "{badge}\nAttached #{next_id} from clipboard: {} ({}). Reference it as #{next_id} or by filename in any subsequent prompt.\n",
                    att.name,
                    att.path.display()
                ))
            }
            crate::attachments::ClipboardCapture::Text {
                path,
                content,
                lines,
            } => {
                if let Some(cand) = crate::attachments::resolve_attachment_candidate(
                    content.trim(),
                    &self.cwd,
                    &self.environment,
                ) {
                    let att = self.attach_file(&cand, None)?;
                    let badge = crate::attachments::format_attachment_badge(att);
                    return Ok(format!(
                        "{badge}\nAttached #{next_id} from clipboard path: {} ({}).\n",
                        att.name,
                        att.path.display()
                    ));
                }
                self.attach_file(&path, None)?;
                self.paste_counter += 1;
                let token = format!(
                    "[Pasted text #{}: {lines} lines -> {}]",
                    self.paste_counter,
                    path.display()
                );
                Ok(format!(
                    "{token}\nAttached clipboard text as #{next_id} ({lines} lines).\n"
                ))
            }
            crate::attachments::ClipboardCapture::Empty => {
                Ok("Clipboard is empty or contains no supported image/text.\n".to_owned())
            }
        }
    }

    pub fn handle_copy_command(&self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if self.conversation_turns.is_empty() {
            return Err(Error::new(
                "Error",
                "No assistant responses in this session to copy.",
            ));
        }
        let payload = if trimmed.is_empty() {
            self.conversation_turns
                .last()
                .map(|t| t.assistant.clone())
                .unwrap_or_default()
        } else if trimmed == "code" {
            self.conversation_turns
                .iter()
                .rev()
                .find_map(|t| crate::attachments::extract_last_fenced_code_block(&t.assistant))
                .ok_or_else(|| {
                    Error::new("Error", "No fenced code block found in session history.")
                })?
        } else if let Ok(idx) = trimmed.parse::<usize>() {
            if idx == 0 || idx > self.conversation_turns.len() {
                return Err(Error::new(
                    "Error",
                    format!(
                        "Turn index {idx} out of range (1..={}).",
                        self.conversation_turns.len()
                    ),
                ));
            }
            self.conversation_turns[idx - 1].assistant.clone()
        } else {
            return Err(Error::type_error("Use /copy [code|N]."));
        };
        let redacted = self.redact_text(&payload)?;
        let copied_native = crate::attachments::write_clipboard_text(&redacted);
        let bytes = redacted.len();
        if copied_native {
            Ok(format!("Copied {bytes} bytes to clipboard.\n"))
        } else {
            let osc = crate::attachments::format_osc52_sequence(
                &redacted,
                std::env::var_os("TMUX").is_some(),
            );
            Ok(format!(
                "{osc}Copied {bytes} bytes via OSC 52 clipboard sequence.\n"
            ))
        }
    }

    pub fn handle_export_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        let target_path = if trimmed.is_empty() {
            self.cwd.join("ROSTER_SESSION_EXPORT.md")
        } else {
            let p = Path::new(trimmed);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.cwd.join(p)
            }
        };
        if crate::attachments::resolve_attachment_candidate(trimmed, &self.cwd, &self.environment)
            .is_some_and(|p| is_protected_agent_edit_path(&p))
            || is_protected_agent_edit_path(&target_path)
        {
            return Err(Error::type_error(
                "Refusing to export session transcript over a protected file.",
            ));
        }
        let mut md = String::from("# Roster Session Transcript\n\n");
        md.push_str(&format!(
            "- **Working Directory**: `{}`\n",
            self.cwd.display()
        ));
        md.push_str(&format!(
            "- **Auto-Route Mode**: `{}`\n",
            self.auto_route_mode
        ));
        if let Some(ref route) = self.last_route_summary {
            md.push_str(&format!("- **Last Route**: `{route}`\n"));
        }
        if !self.attachments.is_empty() {
            md.push_str("\n## Session Attachments\n\n");
            for att in &self.attachments {
                md.push_str(&format!(
                    "- **#{}** (`{}`): `{}` ({} B)\n",
                    att.id,
                    att.kind.as_str(),
                    att.path.display(),
                    att.size_bytes
                ));
            }
        }
        md.push_str("\n## Conversation Turns\n\n");
        for (idx, turn) in self.conversation_turns.iter().enumerate() {
            md.push_str(&format!(
                "### Turn {}\n\n**User**:\n{}\n\n",
                idx + 1,
                turn.user
            ));
            if !turn.tool_summary.is_empty() {
                md.push_str(&format!("**Tools**: `{}`\n\n", turn.tool_summary));
            }
            md.push_str(&format!("**Assistant**:\n{}\n\n---\n\n", turn.assistant));
        }
        self.write_text_output(&target_path, &md)?;
        Ok(format!(
            "Exported session transcript ({} turn(s), {} attachment(s)) to {}.\n",
            self.conversation_turns.len(),
            self.attachments.len(),
            target_path.display()
        ))
    }

    pub async fn handle_voice_command(&mut self, raw_args: &str) -> Result<String, Error> {
        let trimmed = raw_args.trim();
        if trimmed == "status" {
            return Ok(
                "Voice-to-text status: ready (supports live microphone capture `/voice [SECONDS]`, WAV/audio file transcription `/voice file <PATH>`, and direct dispatch `/voice ask ...`).\n"
                    .to_owned(),
            );
        }
        let (dispatch_ask, inner_args) = if let Some(rest) = trimmed.strip_prefix("ask") {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };
        let transcript = if let Some(file_arg) = inner_args.strip_prefix("file") {
            let f_trimmed = file_arg.trim();
            if f_trimmed.is_empty() {
                return Err(Error::type_error("Use /voice file <PATH>."));
            }
            let resolved = crate::attachments::resolve_attachment_candidate(
                f_trimmed,
                &self.cwd,
                &self.environment,
            )
            .ok_or_else(|| Error::new("Error", format!("Audio file not found: {f_trimmed}")))?;
            crate::attachments::transcribe_audio_file(&resolved)?
        } else {
            let secs = if inner_args.is_empty() {
                6_u64
            } else {
                inner_args
                    .parse::<u64>()
                    .ok()
                    .filter(|&s| (1..=60).contains(&s))
                    .ok_or_else(|| {
                        Error::type_error(
                            "Use /voice [SECONDS|file PATH|ask [SECONDS|file PATH]|status].",
                        )
                    })?
            };
            let voice_dir = self.session_storage_root().join("voice");
            crate::attachments::capture_and_transcribe_voice(&voice_dir, secs)?
        };
        if dispatch_ask {
            let act = Box::pin(self.dispatch_line(&transcript)).await?;
            return match act {
                ShellAction::Continue(out) => {
                    Ok(format!("Voice transcript -> {transcript}\n{out}"))
                }
                _ => Ok(format!("Voice transcript -> {transcript}\n")),
            };
        }
        Ok(format!("Voice transcript: {transcript}\n"))
    }
}
