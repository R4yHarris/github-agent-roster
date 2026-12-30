use crate::ask::{self, AskOutcome, DraftOutcome};
use crate::json::Value;
use crate::planning::intake::{self, Kind, Requirements};
use crate::shell::agent::{is_direct_file_creation_request, model_read_only_command};
use crate::shell::delivery::LocalDelivery;
use crate::shell::dispatch::compound_workspace_text;
use crate::shell::observer::ShellLiveObserver;
use crate::shell::permissions::PendingPermission;
use crate::shell::workspace::{
    auto_discover_question_files, matches_inventory, repository_overview, wants_html_report,
};
use crate::shell::{
    NaturalLanguageTranslation, ShellAction, ShellSession, ensure_repo_git_exclude,
    extract_referenced_project_number, local_copy, resolve_inventory_target_path,
};
use crate::state::files;
use crate::{Error, domain, paths};
use std::fs;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AskMode {
    Bare,
    Explicit,
    Plan,
}

pub(super) enum WorkspacePlan {
    File(String),
    Inventory(String),
    Delivery(String),
    Editing,
}

enum AskTranslation {
    Reply(String),
    Task { text: String, banner: String },
    Unchanged,
}

impl ShellSession {
    pub(super) async fn run_question_text(&mut self, text: &str) -> Result<String, Error> {
        let requirements = intake::requirements(&Value::string(text), true)?;
        if matches_inventory(text, &requirements)? {
            return self.execute_workspace_inventory(text, false).await;
        }
        self.answer_question(text, &requirements).await
    }

    async fn answer_question(&mut self, text: &str, reqs: &Requirements) -> Result<String, Error> {
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let token = self.cancellation.token();
        let root = self.ask_target_root(text);
        let effective_text = if !reqs.explicit || reqs.files.is_empty() {
            let discovered = auto_discover_question_files(&root, text);
            if discovered.is_empty() {
                return Err(Error::type_error(
                    "No readable project files here. Open a repository or use /question --files PATH -- TEXT. For CLI help, use roster --help.",
                ));
            }
            let bullets = discovered
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!("{text}\n\n## Files allowed\n{bullets}")
        } else {
            text.to_owned()
        };
        let creds = self.llm_credentials(self.config.get("llm"), None)?;
        let mut q_opts = crate::ask::QuestionOptions {
            cwd: &root,
            config: &self.config,
            env: Some(&self.environment),
            vault: creds.vault_entries.as_ref(),
            transport: &mut transport,
            signal: Some(&token),
        };
        let res = crate::ask::answer_repository_question(&effective_text, &mut q_opts).await?;
        Ok(format!("{}\n", self.redact_text(&res.answer)?))
    }

    pub(super) async fn run_queued_ask(&mut self, text: &str) -> Result<String, Error> {
        if compound_workspace_text(text)
            && let Some(request) = crate::shell::local_tasks::Request::parse(&self.cwd, text)?
        {
            self.note_session_ask(text);
            self.pending_permission_ask = Some(text.to_owned());
            return self.request_permission(PendingPermission::Workspace(request));
        }
        if let Some(request) = local_copy::Request::parse(&self.cwd, text)? {
            self.note_session_ask(text);
            self.pending_permission_ask = Some(text.to_owned());
            return self.request_permission(PendingPermission::Copy(request));
        }
        self.run_ask_text(text).await
    }

    pub(super) async fn run_ask_text(&mut self, text: &str) -> Result<String, Error> {
        self.run_ask_text_mode(text, AskMode::Explicit).await
    }

    pub(super) async fn run_ask_text_mode(
        &mut self,
        text: &str,
        mode: AskMode,
    ) -> Result<String, Error> {
        let revision = self.conversation_revision;
        let result = self.run_ask_text_mode_inner(text, mode).await;
        match &result {
            Ok(output)
                if self.conversation_revision == revision && self.pending_permission.is_none() =>
            {
                self.remember_turn(text, "ask", output, self.active_workspace_name())?;
            }
            Err(error) => {
                self.remember_turn(
                    text,
                    "ask_failed",
                    &format!("Ask failed: {}", error.message),
                    self.active_workspace_name(),
                )?;
            }
            _ => {}
        }
        result
    }

    async fn run_ask_text_mode_inner(
        &mut self,
        text: &str,
        mode: AskMode,
    ) -> Result<String, Error> {
        let mut request = intake::classify_ask(text)?;
        self.note_session_ask(&request.text);
        let cleaned = &request.text;
        let requirements = &request.requirements;
        let inventory = matches_inventory(cleaned, requirements)?;
        if !inventory && request.repository_question()? {
            return self.answer_question(cleaned, requirements).await;
        }
        self.clear_confirmation();
        if mode != AskMode::Plan && inventory {
            return self.execute_workspace_inventory(cleaned, true).await;
        }
        let root = self.ask_target_root(cleaned);

        let has_git = root.join(".git").exists();
        let planning_only = has_git
            && request.kind == Kind::Clarify
            && !wants_html_report(cleaned)
            && !is_direct_file_creation_request(cleaned);
        if mode != AskMode::Plan
            && !requirements.explicit
            && requirements.output_directory.is_none()
            && self.has_configured_endpoint()
            && (!has_git || planning_only || extract_referenced_project_number(cleaned).is_some())
        {
            if planning_only {
                self.remember_explicit_workspace(&root)?;
            }
            if let Some(output) = self.run_agentic_nlp_turn(cleaned, planning_only).await? {
                return Ok(output);
            }
        }
        self.ensure_reachable_fleet_endpoint(&root);
        if has_git {
            ensure_repo_git_exclude(&root)?;
        }
        let mut translation_banner = String::new();
        if mode != AskMode::Plan && (request.kind == Kind::Clarify || !has_git) {
            match self.translate_ask(&root, cleaned, has_git).await? {
                AskTranslation::Reply(reply) => return Ok(reply),
                AskTranslation::Task { text, banner } => {
                    request = intake::classify_ask(&text)?;
                    translation_banner = banner;
                }
                AskTranslation::Unchanged => {}
            }
        }
        if request.kind == Kind::Clarify {
            return self.request_clarification(&root, request.text, mode);
        }
        if mode != AskMode::Plan
            && self.live_output
            && self.has_configured_endpoint()
            && has_git
            && request.kind == Kind::Slice
        {
            let delivery = self.deliver_slice(&root, &request.text).await?;
            return Ok(format!("{translation_banner}{}", delivery.output));
        }
        let mut outcome = self.draft_ask(&root, &request.text).await?;
        let AskOutcome::Draft { draft, command } = &mut outcome else {
            return Ok(ask::format_ask(&outcome));
        };
        let extra_summary = self.record_draft(draft, command)?;
        let plan_summary = format!(
            "{translation_banner}{extra_summary}{}",
            ask::format_ask(&outcome)
        );
        if request.kind != Kind::Slice {
            domain::put(&mut self.display, "state", Value::string("passed"))?;
            return Ok(plan_summary);
        }
        if mode == AskMode::Plan {
            self.workspace_plan = Some(if inventory {
                WorkspacePlan::Inventory(request.text)
            } else if !has_git
                && !request.requirements.explicit
                && request.requirements.files.len() == 1
                && is_direct_file_creation_request(&request.text)
            {
                WorkspacePlan::File(request.text)
            } else {
                WorkspacePlan::Delivery(request.text)
            });
            self.pending_confirm = true;
            domain::put(&mut self.display, "state", Value::string("planning"))?;
            return Ok(format!(
                "{plan_summary}Plan ready. Press Enter to accept and continue, /plan --edit to revise the Ask, or /stop to keep the plan without coding.\n"
            ));
        }
        if self.live_output && self.has_configured_endpoint() && self.last_ask_file.is_some() {
            match self.execute_local_ask_delivery().await {
                Ok(delivery_out) => {
                    return Ok(format!("{plan_summary}\n{delivery_out}"));
                }
                Err(err) => {
                    domain::put(&mut self.display, "state", Value::string("failed"))?;
                    return Err(Error::new(
                        "DeliveryError",
                        format!(
                            "{plan_summary}Local worktree execution failed ({}); resolve the blocker and use /run.\n",
                            err.message
                        ),
                    ));
                }
            }
        }
        domain::put(&mut self.display, "state", Value::string("passed"))?;
        Ok(plan_summary)
    }

    pub(super) fn clear_confirmation(&mut self) {
        self.pending_confirm = false;
        self.workspace_plan = None;
    }

    pub(super) fn editing_plan(&self) -> bool {
        matches!(self.workspace_plan, Some(WorkspacePlan::Editing))
    }

    pub(super) async fn accept_plan(&mut self) -> Result<String, Error> {
        self.pending_confirm = false;
        match self.workspace_plan.take() {
            Some(WorkspacePlan::File(text)) => {
                self.execute_direct_workspace_file_task(&text, None, None)
                    .await
            }
            Some(WorkspacePlan::Inventory(text)) => {
                self.execute_workspace_inventory(&text, true).await
            }
            Some(WorkspacePlan::Delivery(_)) => self.execute_local_ask_delivery().await,
            Some(WorkspacePlan::Editing) | None => {
                Err(Error::type_error("No pending plan. Use /plan TEXT first."))
            }
        }
    }

    async fn translate_ask(
        &mut self,
        root: &Path,
        text: &str,
        has_git: bool,
    ) -> Result<AskTranslation, Error> {
        self.announce_translation(root)?;
        let translated = self.translate_natural_language_with_llm(text, root).await?;
        self.cancellation.token().check()?;
        let reply = match translated {
            Some(NaturalLanguageTranslation::ShellCommand { command, .. }) => {
                if !model_read_only_command(&command) {
                    return Err(Error::type_error(
                        "The model suggested a command that requires direct operator input. Use /help to choose a command.",
                    ));
                }
                let ShellAction::Continue(out) = Box::pin(self.dispatch_line(&command)).await?
                else {
                    return Err(Error::type_error("Expected a read-only command result."));
                };
                format!("Translated natural language -> {command}\n{out}")
            }
            Some(NaturalLanguageTranslation::WorkspaceInventory) => {
                self.execute_workspace_inventory(text, true).await?
            }
            Some(NaturalLanguageTranslation::DirectFileTask {
                target_file,
                summary,
            }) => {
                self.execute_direct_workspace_file_task(text, Some(&target_file), Some(&summary))
                    .await?
            }
            Some(NaturalLanguageTranslation::Question { question, files }) => {
                let bullets = files
                    .iter()
                    .map(|f| format!("- {f}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let scoped = format!("{question}\n\n## Files allowed\n{bullets}");
                self.run_question_text(&scoped).await?
            }
            Some(NaturalLanguageTranslation::DeliveryTask {
                structured_ask,
                outcome,
                files,
                ..
            }) => {
                return Ok(translated_delivery(
                    root,
                    has_git,
                    structured_ask,
                    outcome,
                    files,
                ));
            }
            None if is_direct_file_creation_request(text) => {
                if has_git {
                    return Ok(self.report_task(root, text));
                }
                self.execute_direct_workspace_file_task(text, None, None)
                    .await?
            }
            None => return Ok(AskTranslation::Unchanged),
        };
        Ok(AskTranslation::Reply(reply))
    }

    fn announce_translation(&mut self, root: &Path) -> Result<(), Error> {
        self.begin_phase("planning")?;
        self.agent_phase(
            1,
            &format!(
                "Planning: identifying a bounded outcome, files and checks for {} (no plan file written yet)",
                root.display()
            ),
        )
    }

    fn report_task(&self, root: &Path, cleaned: &str) -> AskTranslation {
        let repo_name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repository");
        let stem = repo_name
            .split('-')
            .next()
            .unwrap_or(repo_name)
            .to_ascii_uppercase();
        let target_rel = if wants_html_report(cleaned) {
            format!("{stem}_REPORT.html")
        } else {
            resolve_inventory_target_path(cleaned, root, &self.environment)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("REPORT.md")
                .to_owned()
        };
        let outcome_line = format!("Generate {target_rel} for {repo_name}");

        let compact_ev = repository_overview(root);
        let banner = format!(
            "Translated natural language -> Task: {outcome_line} [repo: {repo_name}, files: {target_rel}]\n"
        );
        let text = format!(
            "{outcome_line}\n\nOriginal request: {cleaned}\n\nRepository Inspection Summary:\n{}\n\n## Allowed Files\n- `{target_rel}`\n\n## Acceptance checks\n- {target_rel} is created and fulfills the requested repository review and evaluation",
            compact_ev.trim()
        );

        AskTranslation::Task { text, banner }
    }

    pub(super) async fn deliver_slice(
        &mut self,
        root: &Path,
        text: &str,
    ) -> Result<LocalDelivery, Error> {
        self.save_slice(root, text)?;
        self.execute_local_ask_delivery_in_root(root).await
    }

    pub(super) fn save_slice(&mut self, root: &Path, text: &str) -> Result<(), Error> {
        self.cancellation.token().check()?;
        let directory = ask::ask_directory(root, &self.config)?;
        let id = ask::generate_uuid_v4();
        let path = directory.join(format!("{id}.md"));
        paths::ensure_local_path(&path, root)?;
        files::create_private_directories(&directory)?;
        paths::ensure_local_path(&path, root)?;
        ask::write_private_new_file(&path, &format!("{text}\n"))?;
        self.last_ask_file = Some(path);
        self.last_task = Some(format!("ask-{id}"));
        Ok(())
    }

    pub(in crate::shell) fn request_clarification(
        &mut self,
        root: &Path,
        cleaned: String,
        mode: AskMode,
    ) -> Result<String, Error> {
        self.cancellation.token().check()?;
        let api_key_env = self.api_key_env();
        let checkpoint_ask = self.pending_clarification.as_deref().unwrap_or(&cleaned);
        let cp = crate::ask::save_clarification(
            checkpoint_ask,
            &crate::ask::ClarificationOptions {
                repo_root: root,
                env: Some(&self.environment),
                api_key_env: api_key_env.as_deref(),
                id: None,
            },
        )?;
        let cp_id = cp.id.clone();
        let original = cp.original_ask.clone();
        let clarify_out = ask::clarify_outcome(&cleaned, Some(cp))?;
        self.pending_clarification = Some(original);
        domain::put(&mut self.display, "state", Value::string("waiting"))?;
        self.clarification_mode = match mode {
            AskMode::Plan => AskMode::Plan,
            AskMode::Bare | AskMode::Explicit => AskMode::Explicit,
        };
        Ok(format!(
            "{}Checkpoint saved privately: {cp_id}. Reply directly at roster> with clarification details to resume automatically, or use /clarify cancel.\n",
            crate::ask::format_ask(&clarify_out)
        ))
    }

    pub(super) fn clear_clarification(&mut self) -> Result<(), Error> {
        self.pending_clarification = None;
        self.clarification_mode = AskMode::Explicit;
        if domain::is_text(self.display.get("state"), "waiting") {
            domain::put(&mut self.display, "state", Value::string("idle"))?;
        }
        Ok(())
    }

    async fn draft_ask(&mut self, root: &Path, cleaned: &str) -> Result<AskOutcome, Error> {
        self.begin_phase("planning")?;
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let token = self.cancellation.token();
        let creds = self.llm_credentials(self.config.get("llm"), None)?;
        let mut write_opts = crate::ask::WriteAskOptions {
            repo_root: root,
            config: &self.config,
            id: None,
            env: Some(&self.environment),
            vault: creds.vault_entries.as_ref(),
            transport: &mut transport,
            signal: Some(&token),
        };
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

        let result = ask::write_ask_with_observer(cleaned, &mut write_opts, &mut observer).await;
        token.check()?;
        if result.is_err() {
            domain::put(&mut self.display, "state", Value::string("failed"))?;
        }
        result
    }

    fn record_draft(
        &mut self,
        draft: &DraftOutcome,
        command: &mut String,
    ) -> Result<String, Error> {
        self.last_ask_file = Some(draft.ask_path.clone());
        self.last_task = Some(format!("ask-{}", draft.id));
        if command.is_empty() {
            *command = format!(
                "roster run --ask-file {} --runtime builtin --no-fetch",
                crate::ask::quote_for_shell(&draft.ask_path.display().to_string())
            );
        }

        if let Some(usage) = &draft.usage {
            self.record_planner_usage(usage)?;
        }
        if let Some(dir) = draft
            .task_path
            .as_deref()
            .and_then(Path::parent)
            .or_else(|| draft.plan_path.as_deref().and_then(Path::parent))
            .or_else(|| draft.ask_path.parent())
        {
            self.last_worktree = Some(dir.to_path_buf());
        }

        match &draft.task_path {
            Some(path) => task_summary(path),
            None => Ok(String::new()),
        }
    }

    fn record_planner_usage(&mut self, usage: &Value) -> Result<(), Error> {
        let mut meas = vec![
            ("seat", Value::string("planner")),
            (
                "provider",
                self.config
                    .get("llm")
                    .and_then(|l| l.get("provider"))
                    .cloned()
                    .unwrap_or_else(|| Value::string("vllm")),
            ),
            (
                "model",
                self.display.get("model").cloned().unwrap_or(Value::Null),
            ),
            (
                "effort",
                self.display.get("effort").cloned().unwrap_or(Value::Null),
            ),
            (
                "contextMax",
                self.display
                    .get("contextMax")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            (
                "finishReason",
                self.display
                    .get("lastFinishReason")
                    .cloned()
                    .unwrap_or_else(|| Value::string("stop")),
            ),
        ];

        for (key, field, measured) in [
            ("prompt_tokens", "contextUsed", "input"),
            ("completion_tokens", "outputTokens", "output"),
        ] {
            if let Some(count) = domain::safe_integer(usage.get(key)) {
                domain::put(&mut self.display, field, Value::Number(count as f64))?;
                meas.push((measured, Value::Number(count as f64)));
            }
        }
        self.last_measured_seat = Some(Value::object(meas));
        Ok(())
    }
}

fn task_summary(path: &Path) -> Result<String, Error> {
    let source = fs::read_to_string(path)
        .map_err(|e| crate::state::secure::io_error("Read task", path, e))?;
    let doc = crate::planning::task::parse(
        &Value::string(&source),
        &crate::planning::task::Authority::default(),
    )?;
    let title_str = doc.title.to_utf8()?;
    let files_str = doc.files_allowed.join(", ");
    let checks_str = doc
        .acceptance_checks
        .iter()
        .map(|check| check.to_utf8().map(|text| format!("- {text}")))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    Ok(format!(
        "Task summary:\nOutcome: {title_str}\nAllowed files: {files_str}\nChecks:\n{checks_str}\n"
    ))
}

fn translated_delivery(
    root: &Path,
    has_git: bool,
    mut structured_ask: String,
    outcome: String,
    mut files: Vec<String>,
) -> AskTranslation {
    let repo_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    if files == ["REPOSITORY_REPORT.html"] && repo_name != "workspace" {
        let stem = repo_name
            .split('-')
            .next()
            .unwrap_or(repo_name)
            .to_ascii_uppercase();
        let named = format!("{stem}_REPORT.html");
        structured_ask = structured_ask.replace("REPOSITORY_REPORT.html", &named);
        files = vec![named];
    }
    let banner = format!(
        "Translated natural language -> Task: {outcome} [repo: {repo_name}, files: {}]\n",
        files.join(", ")
    );
    let is_report_slice = files.iter().all(|f| {
        let l = f.to_lowercase();
        l.ends_with(".html") || l.contains("report") || l.contains("audit")
    });
    if is_report_slice && has_git {
        let overview = repository_overview(root);
        if !overview.trim().is_empty() {
            structured_ask = structured_ask.replacen(
                "\n\n## Allowed Files\n",
                &format!(
                    "\n\nRepository Inspection Summary:\n{}\n\n## Allowed Files\n",
                    overview.trim()
                ),
                1,
            );
        }
    }
    AskTranslation::Task {
        text: structured_ask,
        banner,
    }
}
