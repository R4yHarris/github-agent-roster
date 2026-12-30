mod checks;
mod completion;
mod context;
mod edit;
mod input;
mod response;
mod routing;
mod schema;
mod tools;
mod translation;
mod turn;

use super::{ShellSession, session::Verbosity};
use crate::shell::observer::ShellLiveObserver;

#[cfg(test)]
pub(super) use context::NLP_ORCHESTRATOR_SYSTEM_PROMPT;
#[cfg(test)]
pub(in crate::shell) use tools::ToolActivity;
pub(super) use translation::{
    collect_workspace_file_map, is_direct_file_creation_request, model_read_only_command,
};

pub use context::{
    NlpComplexity, canonical_tool_call_signature, classify_nlp_complexity, compact_nlp_messages,
    estimate_messages_tokens, extract_referenced_project_number,
    extract_requested_deliverable_files,
};
pub use edit::{apply_surgical_file_edit, check_written_file_syntax, is_protected_agent_edit_path};
pub use schema::nlp_agent_tool_definitions;
pub use translation::{NaturalLanguageTranslation, parse_natural_language_translation_json};

impl ShellSession {
    pub(super) fn agent_progress(&mut self, message: &str) {
        if self.live_output && self.verbosity != Verbosity::Quiet {
            let mut observer = ShellLiveObserver::new(
                &mut self.display,
                &mut self.last_measured_seat,
                &mut self.last_finish_reason,
                &self.ask_queue,
                self.statusbar,
                self.debug.enabled(),
                self.color,
                self.live_output,
                &mut self.tray_visible,
                &mut self.bar_lines,
                self.last_issue,
            );
            observer.verbosity = self.verbosity;
            observer.busy_display = self
                .live_reader
                .as_ref()
                .map(|reader| reader.display.clone());
            observer.write_live(&format!("  -> {message}\n"), false, None);
        }
    }

    pub(super) fn agent_phase(&mut self, step: usize, phase: &str) -> Result<(), crate::Error> {
        self.report_activity(Some(step), phase)
    }

    fn report_activity(&mut self, step: Option<usize>, phase: &str) -> Result<(), crate::Error> {
        use crate::json::Value;

        let phase = self.redact_text(&crate::shell::strip_vt_only(phase))?;
        let phase = crate::shell::diagnosis::single_line(&phase, 512);
        let update = |display: &mut Value| {
            if let Some(step) = step {
                crate::domain::put(display, "agentStep", Value::Number(step as f64))?;
            }
            crate::domain::put(display, "agentPhase", Value::string(&phase))
        };
        update(&mut self.display)?;
        if let Some(reader) = &self.live_reader {
            let mut display = reader
                .display
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            update(&mut display)?;
        }
        if let Some(step) = step {
            self.agent_progress(&format!("Step {step}: {phase}"));
        } else {
            self.agent_progress(&phase);
        }
        Ok(())
    }
}
