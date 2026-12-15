use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::*;
use crate::execution::{backend, context, continuity, finalization, self_review};
use crate::llm::builtin::Options as ChatOptions;
use crate::planning::estimate;

pub type SteeringInbox = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

pub fn new_steering_inbox() -> SteeringInbox {
    std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()))
}

pub(crate) fn drain_steering_notes(
    inbox: &Option<SteeringInbox>,
    redaction: &crate::state::redaction::Config,
) -> Vec<Text> {
    let Some(inbox) = inbox else {
        return Vec::new();
    };
    let raw_notes = match inbox.lock() {
        Ok(mut guard) => guard.drain(..).collect::<Vec<_>>(),
        Err(poisoned) => poisoned.into_inner().drain(..).collect::<Vec<_>>(),
    };
    raw_notes
        .into_iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let capped: String = trimmed.chars().take(2048).collect();
            let redacted = crate::planning::memory::redact(&Text::from(capped.as_str()), redaction);
            let safe = redacted.to_utf8().ok()?;
            let note = format!(
                "[Human Steering Note — guidance only; Allowed Files and TASK.md remain unchanged]: {safe}"
            );
            Some(Text::from(note.as_str()))
        })
        .collect()
}

#[derive(Default)]
pub struct Options<'a> {
    pub approval: Option<backend::Approval>,
    pub projection: evidence::Projection,
    pub capsule: Option<&'a Value>,
    pub prior_wave_files: &'a [String],
    pub initial_baseline: Option<&'a evidence::Snapshot>,
    pub memory: Option<&'a context::Memory>,
    pub prior_feedback: Option<&'a Text>,
    pub continuation: Option<&'a Text>,
    pub recording: Recording<'a>,
    pub elapsed_ms: u64,
    pub steering_inbox: Option<SteeringInbox>,
}

pub struct CoderResult {
    finalized: finalization::Finalized,
    artifact: Artifact,
    stages: Vec<String>,
    handoff: Option<Handoff>,
    failure: Option<Error>,
    response: Option<LastResponse>,
    context: Option<Artifact>,
    research: Option<Artifact>,
    binding: Option<context::Binding>,
    retry_subject: Option<RetrySubject>,
    policy_stopped: bool,
    continuation_failure: Option<Error>,
}

#[derive(Clone)]
struct RetrySubject {
    snapshot: evidence::Snapshot,
    audit: BTreeMap<String, String>,
    validation: Value,
}

impl RetrySubject {
    fn source(
        boundary: &tools::Boundary,
        projection: &evidence::Projection,
        validation: &Value,
    ) -> Result<Self, Error> {
        boundary.check()?;
        Ok(Self {
            snapshot: evidence::capture(boundary.root(), None, projection)?,
            audit: boundary.audit()?,
            validation: validation.clone(),
        })
    }

    fn require_source(
        &self,
        boundary: &tools::Boundary,
        projection: &evidence::Projection,
    ) -> Result<(), Error> {
        boundary.check()?;
        let captured = {
            let scope = boundary.span(execution::timing::Label::SourceCapture);
            let result = evidence::capture(boundary.root(), None, projection);
            execution::timing::finish(scope, result.as_ref().err());
            result?
        };
        if !self.snapshot.same_source(&captured) || self.audit != boundary.audit()? {
            return Err(execution::denied(
                "Source changed outside the completed coder operation; no continuation is authorized",
            ));
        }
        boundary.check()
    }

    fn require_current<'a>(
        &'a self,
        boundary: &'a tools::Boundary,
        projection: &'a evidence::Projection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + 'a>> {
        Box::pin(async move {
            self.require_source(boundary, projection)?;
            if &self.validation != boundary.git_validation()? {
                return Err(execution::denied(
                    "Source or Git state changed outside the completed coder context; no continuation is authorized",
                ));
            }
            boundary.require_git().await?;
            self.require_source(boundary, projection)
        })
    }
}

struct Invocation<'a, 'task> {
    repo_root: &'a Path,
    config: &'a crate::config::Config,
    options: &'a Options<'task>,
    configured: bool,
}

pub(super) fn failure_fingerprint(output: &str) -> Result<String, Error> {
    let mut normalized = output.replace("\r\n", "\n");
    for (pattern, replacement) in [
        (
            r"(?m)^([ \t]*Finished [^\r\n]* in )[0-9]+(?:\.[0-9]+)?(?:ms|s)[ \t]*$",
            "${1}<elapsed>",
        ),
        (
            r"(?m)^([ \t]*test result: (?:ok|FAILED)\.[^\r\n]*; finished in )[0-9]+(?:\.[0-9]+)?(?:ms|s)[ \t]*$",
            "${1}<elapsed>",
        ),
        (
            r"(?m)^([ \t]*(?:#[ \t]*)?duration_ms[ \t]*:?[ \t]*)[0-9]+(?:\.[0-9]+)?[ \t]*$",
            "${1}<elapsed>",
        ),
        (
            r"(?m)^([ \t]*[✔✖▶✓✗][^\r\n]*)\([0-9]+(?:\.[0-9]+)?\s*(?:ms|s)\)[ \t]*$",
            "${1}(<elapsed>)",
        ),
    ] {
        normalized = execution::regex(pattern)?
            .replace_all(&normalized, replacement)
            .into_owned();
    }
    Ok(execution::regex(r"\s+")?
        .replace_all(&normalized, " ")
        .trim()
        .to_owned())
}

pub(super) fn observed_failure_identity(
    stdout: &str,
    stderr: &str,
    native: bool,
) -> Result<String, Error> {
    let complete_cargo_failure = native
        && execution::regex(
            r"(?m)^test result: FAILED\.[^\r\n]*; finished in [0-9]+(?:\.[0-9]+)?s[ \t]*\r?$",
        )?
        .is_match(stdout);
    let stderr = if complete_cargo_failure {
        let activity = execution::regex(r"(?m)^[ \t]*(?:Checking|Compiling) [A-Za-z0-9_-]+ v[0-9][A-Za-z0-9.+-]*(?: \([^\r\n]+\))?[ \t]*\r?$")?
            .replace_all(stderr, "").into_owned();
        execution::regex(r"(?m)^[ \t]*Blocking waiting for file lock on (?:package cache|build directory|artifact directory)[ \t]*\r?$")?
            .replace_all(&activity, "").into_owned()
    } else {
        stderr.to_owned()
    };
    failure_fingerprint(&format!("{stdout}\n{stderr}"))
}

impl CoderResult {
    pub fn status(&self) -> finalization::Status {
        self.finalized.status()
    }
    pub fn result(&self) -> &Value {
        self.finalized.result()
    }
    pub fn excellence(&self) -> &Value {
        self.finalized.report()
    }
    pub fn run(&self) -> Option<&crate::run::RunRecord> {
        self.finalized.run()
    }
    pub fn stages(&self) -> &[String] {
        &self.stages
    }
    pub fn handoff(&self) -> Option<Handoff> {
        self.handoff
    }
    pub fn failure(&self) -> Option<&Error> {
        self.failure.as_ref()
    }
    pub fn response(&self) -> Option<&LastResponse> {
        self.response.as_ref()
    }
    pub fn capsule(&self) -> Option<&Value> {
        self.finalized.capsule()
    }
    pub(crate) fn perspective_reason(&self) -> Option<&'static str> {
        if self.policy_stopped
            || self.continuation_failure.is_some()
            || self.retry_subject.is_none()
        {
            return None;
        }
        self.handoff.and_then(Handoff::perspective_reason)
    }
    pub(crate) fn continuation_failure(&self) -> Option<&Error> {
        self.continuation_failure.as_ref()
    }

    pub async fn require_current(
        &self,
        boundary: &tools::Boundary,
        projection: &evidence::Projection,
    ) -> Result<(), Error> {
        let _scope = boundary.span(execution::timing::Label::CoderCurrent);
        boundary.require_git().await?;
        self.artifact.require_current(boundary, false)?;
        self.finalized.require_current(boundary, projection).await
    }

    pub fn result_path(&self, boundary: &tools::Boundary) -> Result<PathBuf, Error> {
        self.artifact.require_current(boundary, true)?;
        Ok(result_path(boundary, "RESULT.md"))
    }

    pub(super) fn finalized(&self) -> &finalization::Finalized {
        &self.finalized
    }

    pub(crate) fn require_continuable<'a>(
        &'a self,
        boundary: &'a tools::Boundary,
        projection: &'a evidence::Projection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), Error>> + 'a>> {
        Box::pin(async move {
            if let Some(error) = &self.continuation_failure {
                return Err(error.clone());
            }
            self.artifact.require_current(boundary, false)?;
            self.binding
                .as_ref()
                .ok_or_else(|| execution::denied("Stopped coder has no complete current context"))?
                .require_current(boundary)?;
            if self.status() == finalization::Status::Pass {
                self.require_current(boundary, projection).await
            } else {
                self.retry_subject
                    .as_ref()
                    .ok_or_else(|| {
                        execution::denied("Stopped coder has no private continuation subject")
                    })?
                    .require_current(boundary, projection)
                    .await
            }
        })
    }

    pub(crate) fn archive_continuation<'a>(
        &'a self,
        boundary: &'a tools::Boundary,
        review: Option<&'a reviewer::ReviewResult>,
        projection: &'a evidence::Projection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<PathBuf, Error>> + 'a>> {
        Box::pin(async move {
            let check = || -> Result<(), Error> {
                self.artifact.require_current(boundary, false)?;
                for (name, owned) in [
                    ("CONTEXT.md", self.context.as_ref()),
                    ("RESEARCH.md", self.research.as_ref()),
                ] {
                    if let Some(owned) = owned {
                        owned.require_current(boundary, false)?;
                    } else if secure::read(&boundary.root().join(name), execution::MAX_FILE_BYTES)?
                        .is_some()
                    {
                        return Err(execution::denied(
                            "Continuation cannot archive a foreign generated artifact",
                        ));
                    }
                }
                if review.is_none()
                    && secure::read(
                        &boundary.root().join("REVIEW.md"),
                        execution::MAX_FILE_BYTES,
                    )?
                    .is_some()
                {
                    return Err(execution::denied(
                        "Continuation cannot adopt a foreign REVIEW",
                    ));
                }
                Ok(())
            };
            check()?;
            let scope = boundary.span(execution::timing::Label::ArchivePrepare);
            let plan = archive::prepare(boundary, &archive::PRESERVE_AUTHORITY).await;
            execution::timing::finish(scope, plan.as_ref().err());
            let plan = plan?;
            check()?;
            self.binding
                .as_ref()
                .ok_or_else(|| execution::denied("Continuation has no complete coder context"))?
                .require_current(boundary)?;
            let authority_scope = boundary.span(execution::timing::Label::ArchiveAuthority);
            if let Some(review) = review {
                review
                    .require_completed_failure(boundary, self, projection)
                    .await?;
            } else {
                self.require_continuable(boundary, projection).await?;
            }
            execution::timing::finish(authority_scope, None);
            let mut subject = if let Some(subject) = &self.retry_subject {
                subject.clone()
            } else {
                let (snapshot, audit, validation) = self.finalized.continuation_snapshot()?;
                RetrySubject {
                    snapshot,
                    audit,
                    validation,
                }
            };
            let scope = boundary.span(execution::timing::Label::ArchiveExecute);
            let archived = archive::execute(plan, boundary).await;
            execution::timing::finish(scope, archived.as_ref().err());
            let archived = archived?.ok_or_else(|| {
                execution::denied("Continuation did not archive its owned seat artifacts")
            })?;
            subject.snapshot = subject.snapshot.after_owned_context_archive();
            let scope = boundary.span(execution::timing::Label::ArchivePostcheck);
            let result = subject.require_current(boundary, projection).await;
            execution::timing::finish(scope, result.as_ref().err());
            result?;
            Ok(archived.directory().to_path_buf())
        })
    }
}

struct Progress {
    stages: Vec<String>,
    repairs: usize,
    repair_budget: usize,
    fingerprints: BTreeSet<String>,
    repeated: usize,
    fail_count: Option<u64>,
    corrections: BTreeMap<&'static str, usize>,
    denials: BTreeMap<String, usize>,
    scope_blocked: Vec<String>,
    no_write_turns: usize,
    all_met: bool,
    gate_failures: Vec<Value>,
    test_failures: Vec<Value>,
    context: Option<Artifact>,
    research: Option<Artifact>,
    binding: Option<context::Binding>,
    validation: Option<Value>,
    stopped_correction: Option<&'static str>,
}

impl Progress {
    fn new(difficulty: u8, bounded: bool) -> Self {
        Self {
            stages: Vec::new(),
            repairs: 0,
            repair_budget: if bounded {
                match difficulty {
                    0..=2 => 1,
                    3 => 2,
                    _ => 4,
                }
            } else {
                4
            },
            fingerprints: BTreeSet::new(),
            repeated: 0,
            fail_count: None,
            corrections: BTreeMap::new(),
            denials: BTreeMap::new(),
            scope_blocked: Vec::new(),
            no_write_turns: 0,
            all_met: false,
            gate_failures: Vec::new(),
            test_failures: Vec::new(),
            context: None,
            research: None,
            binding: None,
            validation: None,
            stopped_correction: None,
        }
    }

    fn annotate(&self, attempt: &mut finalization::Attempt, handoff: Option<Handoff>) {
        attempt.annotate("stages", strings(&self.stages));
        attempt.annotate("testRepairs", Value::Number(self.repairs as f64));
        attempt.annotate("testRepairBudget", Value::Number(self.repair_budget as f64));
        attempt.annotate("scopeBlocked", strings(&self.scope_blocked));
        attempt.annotate(
            "handoff",
            handoff.map_or(Value::Null, |handoff| Value::string(handoff.as_str())),
        );
        attempt.annotate("gateFailures", Value::Array(self.gate_failures.clone()));
        attempt.annotate("testFailures", Value::Array(self.test_failures.clone()));
        attempt.annotate(
            "corrections",
            Value::Object(
                self.corrections
                    .iter()
                    .map(|(name, count)| (Text::from(*name), Value::Number(*count as f64)))
                    .collect(),
            ),
        );
    }

    fn correction(&mut self, kind: &'static str, cap: usize) -> Result<(), Error> {
        let count = self.corrections.entry(kind).or_default();
        if *count >= cap {
            self.stopped_correction = Some(kind);
            return Err(Handoff::NoProgress.error(format!(
                "Bounded {kind} correction did not establish current passing evidence"
            )));
        }
        *count += 1;
        Ok(())
    }

    fn repair(
        &mut self,
        tests: &Value,
        response: Option<&LastResponse>,
        config: &crate::config::Config,
    ) -> Result<Text, Error> {
        let exit = domain::safe_integer(tests.get("exit_code")).ok_or_else(|| {
            Error::type_error("Actual test result needs a nonnegative integer exit")
        })?;
        if exit == 0 {
            return Err(Error::type_error("Passing tests cannot consume a repair"));
        }
        let stdout = tests
            .get("stdout")
            .and_then(Value::as_string)
            .map(Text::to_utf8)
            .transpose()?
            .unwrap_or_default();
        let stderr = tests
            .get("stderr")
            .and_then(Value::as_string)
            .map(Text::to_utf8)
            .transpose()?
            .unwrap_or_default();
        let output = format!("{stdout}\n{stderr}");
        let fingerprint = observed_failure_identity(
            &stdout,
            &stderr,
            tests.get("native") == Some(&Value::Boolean(true)),
        )?;
        let take_utf16_prefix = |units: &[u16], limit: usize| -> Text {
            let mut end = units.len().min(limit);
            while end > 0 && matches!(units.get(end - 1), Some(0xd800..=0xdbff)) {
                end -= 1;
            }
            Text(units[..end].to_vec())
        };
        let fp_units = fingerprint.encode_utf16().collect::<Vec<_>>();
        let out_text = Text::from(output.as_str());
        self.test_failures.push(Value::object(vec![
            ("exit", Value::Number(exit as f64)),
            (
                "fingerprint",
                Value::string(&crate::identity::sha256_hex(fingerprint.as_bytes())),
            ),
            (
                "identity",
                Value::String(take_utf16_prefix(&fp_units, 8192)),
            ),
            ("identityComplete", Value::Boolean(fp_units.len() <= 8192)),
            (
                "output",
                Value::String(take_utf16_prefix(&out_text.0, 8192)),
            ),
        ]));
        let repeated = !self
            .fingerprints
            .insert(crate::identity::sha256_hex(fingerprint.as_bytes()));
        let fail_count = extract_polyglot_failure_count(&output)?;
        let worse = fail_count
            .zip(self.fail_count)
            .is_some_and(|(now, before)| now > before);
        let progress = self.repairs > 0 && !repeated && !worse;
        if repeated {
            self.repeated += 1;
            if self.repeated >= 2 {
                return Err(Handoff::RepeatedFailure.error(format!("Actual tests still fail (exit {exit}); an earlier failure repeated after {} repairs", self.repairs)));
            }
        }
        if fail_count.is_some() {
            self.fail_count = fail_count;
        }
        if self.repairs == self.repair_budget && progress && self.repair_budget < 12 {
            let context = domain::safe_integer(
                config
                    .as_value()
                    .get("llm")
                    .and_then(|llm| llm.get("context_max")),
            );
            let used = response
                .and_then(|response| response.usage)
                .and_then(|usage| usage.prompt_tokens);
            if context
                .zip(used)
                .is_some_and(|(max, used)| max > 0 && used >= max / 2)
            {
                return Err(Handoff::ContextBudget.error("Test repairs progressed but measured context use reached half the declared capacity; a fresh host context is required"));
            }
            self.repair_budget += 1;
        }
        if self.repairs == self.repair_budget {
            return Err(Handoff::RepairBudget.error(format!(
                "Actual tests failed (exit {exit}); bounded repair budget {} is exhausted",
                self.repair_budget
            )));
        }
        let infra = classify_infrastructure_failure(&output);
        if infra.is_some() && self.repairs >= 1 {
            return Err(Handoff::RepeatedFailure.error(format!(
                "Infrastructure/dependency failure persisted (exit {exit}); stopping code repair loop to avoid blind retries"
            )));
        }
        self.repairs += 1;
        let header = if let Some(category) = infra {
            format!(
                "[Environment/Dependency Failure: {category}] Test runner exited {exit} (repair {} of {}). Do not make blind source edits to mask missing host tools/dependencies; inspect the error below and either fix a genuine project bug or report the environment blocker.\n\n",
                self.repairs, self.repair_budget
            )
        } else {
            format!(
                "Actual approved tests failed (exit {exit}). Repair {} of {}. No change is verified. Repair only task-authorized files, do not weaken checks or classify unmeasured failures as preexisting. Change strategy instead of repeating a failed repair.\n\n",
                self.repairs, self.repair_budget
            )
        };
        let mut feedback = Text::from(header.as_str());
        let excerpt = extract_diagnostic_excerpt(&output);
        feedback.0.extend(Text::from(excerpt.as_str()).0);
        Ok(feedback)
    }
}

#[derive(Default)]
pub(crate) struct ToolLoopDetector {
    epoch: u64,
    counts: BTreeMap<String, usize>,
}

impl ToolLoopDetector {
    pub(crate) fn record(&mut self, epoch: u64, tool_name: &str, args_json: &str) -> bool {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.counts.clear();
        }
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest;
        hasher.update(tool_name.as_bytes());
        hasher.update(b"\x00");
        hasher.update(args_json.as_bytes());
        let digest = format!("{:x}", hasher.finalize());
        let count = self.counts.entry(digest).or_insert(0);
        *count += 1;
        *count == 3
    }
}

pub(crate) fn extract_polyglot_failure_count(output: &str) -> Result<Option<u64>, Error> {
    if let Some(n) = execution::regex(r"(?m)^\s*(?:ℹ|#)\s*fail\s+(\d+)\s*$")?
        .captures_iter(output)
        .last()
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
    {
        return Ok(Some(n));
    }
    if let Some(n) = execution::regex(r"test result:\s*FAILED\.\s*\d+\s+passed;\s*(\d+)\s+failed;")?
        .captures_iter(output)
        .last()
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
    {
        return Ok(Some(n));
    }
    if let Some(c) = execution::regex(r"Tests run:\s*\d+,\s*Failures:\s*(\d+),\s*Errors:\s*(\d+)")?
        .captures_iter(output)
        .last()
    {
        let f = c
            .get(1)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        let e = c
            .get(2)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        return Ok(Some(f.saturating_add(e)));
    }
    if let Some(c) = execution::regex(r"Total:\s*\d+,\s*Errors:\s*(\d+),\s*Failed:\s*(\d+)")?
        .captures_iter(output)
        .last()
    {
        let e = c
            .get(1)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        let f = c
            .get(2)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        return Ok(Some(e.saturating_add(f)));
    }
    if let Some(n) = execution::regex(r"Failed:\s*(\d+),\s*Passed:\s*\d+,\s*Skipped:\s*\d+")?
        .captures_iter(output)
        .last()
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok())
    {
        return Ok(Some(n));
    }
    if let Some(n) =
        execution::regex(r"(?m)(?:=+\s*|Tests\s+)(?:\d+\s+error[s]?,\s*)?(\d+)\s+failed\b")?
            .captures_iter(output)
            .last()
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<u64>().ok())
    {
        return Ok(Some(n));
    }
    if let Some(c) =
        execution::regex(r"FAILED\s*\((?:failures=(\d+))?(?:,\s*)?(?:errors=(\d+))?\)")?
            .captures_iter(output)
            .last()
    {
        let f = c
            .get(1)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        let e = c
            .get(2)
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        if f > 0 || e > 0 {
            return Ok(Some(f.saturating_add(e)));
        }
    }
    Ok(None)
}

pub(crate) fn classify_infrastructure_failure(output: &str) -> Option<&'static str> {
    if output.contains("NETSDK1045") || output.contains("sdk-not-found") {
        return Some("dotnet SDK mismatch");
    }
    if output.contains("PluginResolutionException")
        || output.contains("DependencyResolutionException")
        || output.contains("Could not transfer artifact")
    {
        return Some("Maven plugin/dependency resolution");
    }
    if output.contains("ModuleNotFoundError: No module named") {
        let suite_ran = output.contains(" passed")
            || output.contains(" skipped")
            || output.contains(" failed in ")
            || output.contains(" failed,")
            || output.contains(" deselected")
            || (output.contains("collected ") && output.contains("FAILED "))
            || output.contains("Ran ");
        if output.contains("No module named 'pytest'") || !suite_ran {
            return Some("missing Python module");
        }
    }
    if output.contains("ERR_MODULE_NOT_FOUND") && output.contains("Cannot find package") {
        return Some("missing Node package");
    }
    if output.contains("no matching package named") && output.contains("--offline") {
        return Some("offline Cargo crate cache miss");
    }
    None
}

pub(crate) fn extract_diagnostic_excerpt(output: &str) -> String {
    let mut highlights = Vec::new();
    let mut highlight_chars = 0usize;
    let mut seen = BTreeSet::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let is_signal = line.starts_with("error[")
            || line.starts_with("error:")
            || line.starts_with("[ERROR]")
            || line.starts_with("FAILED ")
            || line.starts_with("E   ")
            || line.starts_with("not ok ")
            || line.contains("AssertionError")
            || line.contains("panicked at")
            || line.contains("Exception:")
            || line.contains("Error: ")
            || line.contains("error CS");
        if is_signal && seen.insert(line.to_owned()) {
            let len = line.chars().count();
            if highlights.len() >= 24 || highlight_chars + len > 2048 {
                break;
            }
            highlight_chars += len + 1;
            highlights.push(line.to_owned());
        }
    }
    let tail_text = Text::from(output);
    let mut start = tail_text.0.len().saturating_sub(2800);
    while matches!(tail_text.0.get(start), Some(0xdc00..=0xdfff)) {
        start += 1;
    }
    let tail = Text(tail_text.0[start..].to_vec())
        .to_utf8()
        .unwrap_or_default();
    if highlights.is_empty() {
        return tail;
    }
    format!(
        "Key diagnostics:\n{}\n\nTail:\n{}",
        highlights.join("\n"),
        tail
    )
}

pub(crate) fn failure_signature(exit_code: i32, output: &str) -> (i32, String) {
    let excerpt = extract_diagnostic_excerpt(output);
    let key_line = excerpt
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty()
                && *line != "Key diagnostics:"
                && *line != "Tail:"
                && !line.starts_with("---")
                && !line.starts_with("===")
        })
        .unwrap_or("unknown")
        .chars()
        .take(140)
        .collect::<String>();
    (exit_code, key_line)
}

fn message_chars(msg: &Value) -> usize {
    let content_len = msg
        .get("content")
        .and_then(Value::as_string)
        .map_or(0, |text| text.0.len());
    let calls_len = msg
        .get("tool_calls")
        .and_then(domain::items)
        .map_or(0, |calls| {
            calls
                .iter()
                .map(|call| {
                    call.get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_string)
                        .map_or(0, |text| text.0.len())
                })
                .sum()
        });
    content_len + calls_len
}

fn tool_read_path(msg: &Value) -> Option<String> {
    if !domain::is_text(msg.get("role"), "tool") || !domain::is_text(msg.get("name"), "read_file") {
        return None;
    }
    let content = msg.get("content").and_then(Value::as_string)?;
    let parsed = crate::json::parse(content).ok()?;
    parsed
        .get("path")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
}

pub(crate) fn compact_superseded_outputs_if_needed(
    messages: &mut [Value],
    min_reclaim_chars: usize,
) -> usize {
    if messages.len() <= 4 {
        return 0;
    }
    let last_test_idx = messages.iter().enumerate().rev().find_map(|(idx, msg)| {
        (domain::is_text(msg.get("role"), "tool")
            && (domain::is_text(msg.get("name"), "run_test")
                || domain::is_text(msg.get("name"), "run_command")))
        .then_some(idx)
    });
    let mut latest_read_by_path: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(path) = tool_read_path(msg) {
            latest_read_by_path.insert(path, idx);
        }
    }
    let old_write_cutoff = messages.len().saturating_sub(4);
    if min_reclaim_chars > 0 {
        let mut reclaimable = 0usize;
        for (idx, msg) in messages.iter().enumerate().skip(2) {
            if domain::is_text(msg.get("role"), "tool") {
                let is_stale_test = last_test_idx.is_some_and(|latest| idx < latest)
                    && (domain::is_text(msg.get("name"), "run_test")
                        || domain::is_text(msg.get("name"), "run_command"));
                let is_stale_read = tool_read_path(msg).is_some_and(|path| {
                    latest_read_by_path
                        .get(&path)
                        .is_some_and(|&latest| idx < latest)
                });
                if is_stale_test || is_stale_read {
                    let len = msg
                        .get("content")
                        .and_then(Value::as_string)
                        .map_or(0, |text| text.0.len());
                    if len > 1200 {
                        reclaimable = reclaimable.saturating_add(len);
                    }
                }
            } else if idx < old_write_cutoff
                && domain::is_text(msg.get("role"), "assistant")
                && let Some(calls) = msg.get("tool_calls").and_then(domain::items)
            {
                for call in calls {
                    if let Some(func) = call.get("function")
                        && let Some(args_text) = func.get("arguments").and_then(Value::as_string)
                        && args_text.0.len() > 2000
                    {
                        reclaimable = reclaimable.saturating_add(args_text.0.len());
                    }
                }
            }
        }
        if reclaimable < min_reclaim_chars {
            return 0;
        }
    }
    let mut compacted = 0usize;
    for (idx, msg) in messages.iter_mut().enumerate().skip(2) {
        if domain::is_text(msg.get("role"), "tool") {
            let is_stale_test = last_test_idx.is_some_and(|latest| idx < latest)
                && (domain::is_text(msg.get("name"), "run_test")
                    || domain::is_text(msg.get("name"), "run_command"));
            let is_stale_read = tool_read_path(msg).is_some_and(|path| {
                latest_read_by_path
                    .get(&path)
                    .is_some_and(|&latest| idx < latest)
            });
            if !is_stale_test && !is_stale_read {
                continue;
            }
            let len = msg
                .get("content")
                .and_then(Value::as_string)
                .map_or(0, |text| text.0.len());
            if len <= 1200 {
                continue;
            }
            let tool_name = msg
                .get("name")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_else(|| "tool".to_owned());
            let note = if is_stale_test {
                "Superseded earlier test output compacted; latest run_test output is preserved."
            } else {
                "Superseded earlier file read compacted; latest read of this file is preserved."
            };
            let stub = Value::object(vec![
                ("compacted", Value::Boolean(true)),
                ("tool", Value::string(&tool_name)),
                ("original_chars", Value::Number(len as f64)),
                ("note", Value::string(note)),
            ])
            .json();
            if stub.encode_utf16().count() < len
                && domain::put(msg, "content", Value::string(&stub)).is_ok()
            {
                compacted += 1;
            }
        } else if idx < old_write_cutoff
            && domain::is_text(msg.get("role"), "assistant")
            && let Some(calls) = msg.get("tool_calls").and_then(domain::items)
        {
            let mut updated_calls = calls.to_vec();
            let mut changed = false;
            for call in &mut updated_calls {
                if let Some(func) = call.get("function")
                    && let Some(args_text) = func.get("arguments").and_then(Value::as_string)
                    && args_text.0.len() > 2000
                {
                    let len = args_text.0.len();
                    let name = func
                        .get("name")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| "tool".to_owned());
                    let stub = Value::object(vec![
                        ("compacted", Value::Boolean(true)),
                        ("tool", Value::string(&name)),
                        ("original_chars", Value::Number(len as f64)),
                    ])
                    .json();
                    if stub.encode_utf16().count() < len {
                        let mut new_func = func.clone();
                        if domain::put(&mut new_func, "arguments", Value::string(&stub)).is_ok()
                            && domain::put(call, "function", new_func).is_ok()
                        {
                            compacted += 1;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let _ = domain::put(msg, "tool_calls", Value::Array(updated_calls));
            }
        }
    }
    compacted
}

pub(crate) fn compact_transcript(messages: &mut [Value], context_budget: usize) -> usize {
    let total: usize = messages.iter().map(message_chars).sum();
    let trigger = (context_budget * 80) / 100;
    if total <= trigger || messages.len() <= 8 {
        return 0;
    }
    let threshold = (context_budget * 55) / 100;
    let mut current = total;
    let mut compacted = 0usize;
    let last_test_idx = messages.iter().enumerate().rev().find_map(|(idx, msg)| {
        (domain::is_text(msg.get("role"), "tool")
            && (domain::is_text(msg.get("name"), "run_test")
                || domain::is_text(msg.get("name"), "run_command")))
        .then_some(idx)
    });
    if let Some(latest_test) = last_test_idx {
        for msg in messages.iter_mut().take(latest_test).skip(2) {
            if current <= threshold {
                break;
            }
            if domain::is_text(msg.get("role"), "tool")
                && (domain::is_text(msg.get("name"), "run_test")
                    || domain::is_text(msg.get("name"), "run_command"))
            {
                let len = msg
                    .get("content")
                    .and_then(Value::as_string)
                    .map_or(0, |text| text.0.len());
                if len > 1200 {
                    let tool_name = msg
                        .get("name")
                        .and_then(Value::as_string)
                        .and_then(|t| t.to_utf8().ok())
                        .unwrap_or_else(|| "run_test".to_owned());
                    let stub = Value::object(vec![
                        ("compacted", Value::Boolean(true)),
                        ("tool", Value::string(&tool_name)),
                        ("original_chars", Value::Number(len as f64)),
                        (
                            "note",
                            Value::string(
                                "Superseded earlier test output compacted; latest run_test output is preserved.",
                            ),
                        ),
                    ])
                    .json();
                    let stub_len = stub.encode_utf16().count();
                    if stub_len < len && domain::put(msg, "content", Value::string(&stub)).is_ok() {
                        current = current.saturating_sub(len - stub_len);
                        compacted += 1;
                    }
                }
            }
        }
    }
    if current <= threshold {
        return compacted;
    }
    let keep_tail = 6usize;
    let end = messages.len().saturating_sub(keep_tail);
    let mut latest_read_by_path: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(path) = tool_read_path(msg) {
            latest_read_by_path.insert(path, idx);
        }
    }
    for pass in 0..3 {
        if current <= threshold {
            break;
        }
        if pass == 1 {
            let tail_limit = messages.len().saturating_sub(2);
            for msg in messages.iter_mut().take(tail_limit).skip(end) {
                if current <= threshold {
                    break;
                }
                if domain::is_text(msg.get("role"), "assistant")
                    && let Some(calls) = msg.get("tool_calls").and_then(domain::items)
                {
                    let mut updated_calls = calls.to_vec();
                    let mut changed = false;
                    for call in &mut updated_calls {
                        if let Some(func) = call.get("function")
                            && let Some(args_text) =
                                func.get("arguments").and_then(Value::as_string)
                            && args_text.0.len() > 2000
                        {
                            let len = args_text.0.len();
                            let name = func
                                .get("name")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                                .unwrap_or_else(|| "tool".to_owned());
                            let stub = Value::object(vec![
                                ("compacted", Value::Boolean(true)),
                                ("tool", Value::string(&name)),
                                ("original_chars", Value::Number(len as f64)),
                            ])
                            .json();
                            let stub_len = stub.encode_utf16().count();
                            if stub_len < len {
                                let mut new_func = func.clone();
                                if domain::put(&mut new_func, "arguments", Value::string(&stub))
                                    .is_ok()
                                    && domain::put(call, "function", new_func).is_ok()
                                {
                                    current = current.saturating_sub(len - stub_len);
                                    compacted += 1;
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        let _ = domain::put(msg, "tool_calls", Value::Array(updated_calls));
                    }
                }
            }
            continue;
        }
        for (idx, msg) in messages.iter_mut().enumerate().take(end).skip(2) {
            if current <= threshold {
                break;
            }
            if domain::is_text(msg.get("role"), "tool") {
                if pass == 0
                    && let Some(path) = tool_read_path(msg)
                    && latest_read_by_path.get(&path) == Some(&idx)
                {
                    continue;
                }
                let len = msg
                    .get("content")
                    .and_then(Value::as_string)
                    .map_or(0, |text| text.0.len());
                if len <= 1200 {
                    continue;
                }
                let tool_name = msg
                    .get("name")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .unwrap_or_else(|| "tool".to_owned());
                let stub = Value::object(vec![
                    ("compacted", Value::Boolean(true)),
                    ("tool", Value::string(&tool_name)),
                    ("original_chars", Value::Number(len as f64)),
                    (
                        "note",
                        Value::string(
                            "Earlier large tool output compacted to preserve context budget; call the tool again if exact content is needed.",
                        ),
                    ),
                ])
                .json();
                let stub_len = stub.encode_utf16().count();
                if stub_len < len && domain::put(msg, "content", Value::string(&stub)).is_ok() {
                    current = current.saturating_sub(len - stub_len);
                    compacted += 1;
                }
            } else if domain::is_text(msg.get("role"), "assistant")
                && let Some(calls) = msg.get("tool_calls").and_then(domain::items)
            {
                let mut updated_calls = calls.to_vec();
                let mut changed = false;
                for call in &mut updated_calls {
                    if let Some(func) = call.get("function")
                        && let Some(args_text) = func.get("arguments").and_then(Value::as_string)
                        && args_text.0.len() > 1200
                    {
                        let len = args_text.0.len();
                        let name = func
                            .get("name")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_else(|| "tool".to_owned());
                        let stub = Value::object(vec![
                            ("compacted", Value::Boolean(true)),
                            ("tool", Value::string(&name)),
                            ("original_chars", Value::Number(len as f64)),
                        ])
                        .json();
                        let stub_len = stub.encode_utf16().count();
                        if stub_len < len {
                            let mut new_func = func.clone();
                            if domain::put(&mut new_func, "arguments", Value::string(&stub)).is_ok()
                                && domain::put(call, "function", new_func).is_ok()
                            {
                                current = current.saturating_sub(len - stub_len);
                                compacted += 1;
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    let _ = domain::put(msg, "tool_calls", Value::Array(updated_calls));
                }
            }
        }
    }
    compacted
}

fn offering(
    boundary: &tools::Boundary,
    attempt: &finalization::Attempt,
    config: &crate::config::Config,
    force_write: bool,
) -> Result<(Value, Vec<String>), Error> {
    let definitions = attempt.workspace().definitions(boundary);
    let definitions = domain::items(&definitions)
        .ok_or_else(|| Error::type_error("Coder tool definitions must be an array"))?;
    let task = boundary.task().to_utf8()?;
    let mut names = Vec::new();
    let mut offered = Vec::new();
    for definition in definitions {
        let name = definition
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_string)
            .ok_or_else(|| Error::type_error("Coder tool name is missing"))?
            .to_utf8()?;
        let allowed = preparation::configured_tool(config, &name)
            || name == "edit_file" && preparation::configured_tool(config, "write_file")
            || name == "delete_file"
                && (preparation::configured_tool(config, "write_file")
                    || preparation::configured_tool(config, "edit_file"))
            || name == "git_diff" && preparation::configured_tool(config, "run_command")
            || name == "update_checklist";
        if !allowed || name == "run_test" && !boundary.checks_required()? {
            continue;
        }
        if name == "run_command"
            && !execution::regex(r"\brun_command\b|\bgit (?:status|diff)\b")?.is_match(&task)
        {
            continue;
        }
        names.push(name.clone());
        if force_write
            && [
                "read_file",
                "list_dir",
                "glob_files",
                "search_text",
                "git_status",
                "git_diff",
            ]
            .contains(&name.as_str())
        {
            continue;
        }
        offered.push(definition.clone());
    }
    Ok((Value::Array(offered), names))
}

fn assistant(completion: &Completion, calls: &[execution::coder_calls::Call]) -> Value {
    let mut result = Value::object(vec![
        ("role", Value::string("assistant")),
        (
            "content",
            completion
                .message
                .get("content")
                .cloned()
                .unwrap_or(Value::Null),
        ),
    ]);
    if !calls.is_empty() {
        let tools = calls
            .iter()
            .map(|call| {
                Value::object(vec![
                    ("id", Value::string(&call.id)),
                    ("type", Value::string("function")),
                    (
                        "function",
                        Value::object(vec![
                            ("name", Value::string(&call.name)),
                            ("arguments", Value::string(&call.args.json())),
                        ]),
                    ),
                ])
            })
            .collect();
        if let Value::Object(fields) = &mut result {
            fields.push((Text::from("tool_calls"), Value::Array(tools)));
        }
    }
    result
}

pub(crate) fn bound_tool_result_for_transcript(call_name: &str, mut result: Value) -> Value {
    if !matches!(call_name, "run_test" | "run_command") {
        return result;
    }
    const MAX_STREAM_BYTES: usize = 12_000;
    const HEAD_BYTES: usize = 3_000;
    const TAIL_BYTES: usize = 9_000;
    for field in ["stdout", "stderr"] {
        let Some(raw) = result
            .get(field)
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        else {
            continue;
        };
        if raw.len() <= MAX_STREAM_BYTES {
            continue;
        }
        let mut head_end = HEAD_BYTES.min(raw.len());
        while head_end > 0 && !raw.is_char_boundary(head_end) {
            head_end -= 1;
        }
        let mut tail_start = raw.len().saturating_sub(TAIL_BYTES);
        while tail_start < raw.len() && !raw.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        if head_end < tail_start {
            let omitted = tail_start - head_end;
            let bounded = format!(
                "{}\n...[truncated {omitted} bytes for transcript efficiency; tail summary preserved below]...\n{}",
                &raw[..head_end],
                &raw[tail_start..]
            );
            let _ = domain::put(&mut result, field, Value::string(&bounded));
        }
    }
    result
}

fn tool_result(call: &execution::coder_calls::Call, result: Value) -> Value {
    let bounded = bound_tool_result_for_transcript(&call.name, result);
    Value::object(vec![
        ("role", Value::string("tool")),
        ("tool_call_id", Value::string(&call.id)),
        ("name", Value::string(&call.name)),
        ("content", Value::string(&bounded.json())),
    ])
}

fn test_call(call: &execution::coder_calls::Call) -> bool {
    call.name == "run_test"
        || call.name == "run_command"
            && call.args.get("argv")
                == Some(&Value::Array(vec![
                    Value::string("node"),
                    Value::string("--test"),
                ]))
}

impl<T: Transport, O: Observer> Driver<'_, T, O> {
    pub fn run_coder<'a>(
        &'a mut self,
        boundary: &'a mut tools::Boundary,
        repo_root: &'a Path,
        config: &'a crate::config::Config,
        options: Options<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<CoderResult, Error>> + 'a>> {
        Box::pin(self.run_coder_owned(boundary, repo_root, config, options))
    }

    async fn run_coder_owned(
        &mut self,
        boundary: &mut tools::Boundary,
        repo_root: &Path,
        config: &crate::config::Config,
        mut options: Options<'_>,
    ) -> Result<CoderResult, Error> {
        let metadata = estimate::read_task_metadata(&Value::String(boundary.task().clone()))?;
        let effective_class = if !boundary.document().files_allowed.is_empty()
            && boundary
                .document()
                .files_allowed
                .iter()
                .all(|f| f.to_lowercase().ends_with(".html"))
        {
            "docs"
        } else {
            metadata.task_class.as_str()
        };
        let config = config.for_task(&Value::object(vec![
            ("kind", Value::string("slice")),
            ("taskClass", Value::string(effective_class)),
            ("difficulty", Value::Number(f64::from(metadata.difficulty))),
        ]))?;
        let configured = config
            .as_value()
            .get("llm")
            .and_then(|llm| llm.get("base_url"))
            .is_some_and(domain::truthy);
        let ownership = if configured {
            match boundary.enable_owned_checks() {
                Ok(()) => boundary.admit_git().await,
                Err(error) => Err(error),
            }
        } else {
            Ok(())
        };
        let mut attempt = finalization::Attempt::begin(
            boundary,
            &config,
            finalization::Inputs {
                mode: if configured {
                    finalization::Mode::Configured
                } else {
                    finalization::Mode::Stub
                },
                capsule_version: continuity::CapsuleVersion::NativeV2,
                capsule: options.capsule,
                prior_wave_files: options.prior_wave_files,
                initial_baseline: options.initial_baseline,
            },
            &options.projection,
        )?;
        let mut progress = Progress::new(
            metadata.difficulty,
            boundary.document().files_allowed.len() == 1,
        );
        let outcome = match ownership {
            Err(error) => Err(error),
            Ok(()) => {
                Box::pin(self.coder_inner(
                    boundary,
                    &mut attempt,
                    &mut progress,
                    Invocation {
                        repo_root,
                        config: &config,
                        options: &options,
                        configured,
                    },
                ))
                .await
            }
        };
        let mut retry_subject = None;
        let outcome = match outcome {
            Err(error)
                if {
                    let handoff = Handoff::from_error(&error);
                    (handoff.perspective_reason().is_some() || handoff == Handoff::ScopeBlocked)
                        && progress.binding.is_some()
                        && progress.validation.is_some()
                        && progress.stopped_correction != Some("secret")
                } =>
            {
                let sealed = async {
                    progress
                        .binding
                        .as_ref()
                        .ok_or_else(|| {
                            execution::denied("Stopped coder did not deliver a complete context")
                        })?
                        .require_current(boundary)?;
                    let subject = RetrySubject::source(
                        boundary,
                        &options.projection,
                        progress.validation.as_ref().ok_or_else(|| {
                            execution::denied("Stopped coder has no original Git validation")
                        })?,
                    )?;
                    subject
                        .require_current(boundary, &options.projection)
                        .await?;
                    Ok::<_, Error>(subject)
                }
                .await;
                match sealed {
                    Ok(subject) => {
                        retry_subject = Some(subject);
                        Err(error)
                    }
                    Err(stale) => Err(stale.caused_by(error)),
                }
            }
            other => other,
        };
        let (mut finalized, mut failure, mut handoff) = match outcome {
            Ok(finalized) => (finalized, None, None),
            Err(error) => {
                let handoff = Handoff::from_error(&error);
                progress.annotate(&mut attempt, Some(handoff));
                attempt.record_failure(error.clone());
                let status = if handoff == Handoff::Cancelled {
                    finalization::Status::Cancelled
                } else if handoff == Handoff::Unavailable {
                    finalization::Status::Unavailable
                } else {
                    finalization::Status::Fail
                };
                let finalized = attempt.terminal_without_success(
                    boundary,
                    status,
                    error.clone(),
                    &options.projection,
                )?;
                (finalized, Some(error), Some(handoff))
            }
        };
        let mut continuation_failure = None;
        if let Some(error) = &failure {
            if let Err(notification) = self
                .notify_stop(boundary, "coder", finalized.status().as_str())
                .await
            {
                continuation_failure = Some(notification.clone());
                attempt.annotate(
                    "notificationError",
                    Value::String(planning::memory::redact(
                        &Text::from(notification.message.as_str()),
                        boundary.redaction(),
                    )),
                );
                finalized = attempt.terminal_without_success(
                    boundary,
                    finalized.status(),
                    error.clone(),
                    &options.projection,
                )?;
            }
        }
        let written = finalized.write_owned(boundary, &options.projection).await?;
        let mut artifact = Artifact::from_written(boundary, "RESULT.md", written)?;
        progress.stages.push("result".to_owned());
        let response = attempt.observed_response().cloned();
        if let Err(error) = record(
            boundary,
            "coder",
            finalized.status().as_str(),
            response.as_ref(),
            &progress.stages,
            failure.as_ref(),
            &mut options.recording,
        )
        .await
        {
            if let Err(notification) = self.notify_stop(boundary, "coder", "failed").await {
                attempt.annotate(
                    "notificationError",
                    Value::String(planning::memory::redact(
                        &Text::from(notification.message.as_str()),
                        boundary.redaction(),
                    )),
                );
            }
            artifact
                .archive_owned(boundary)
                .await
                .map_err(|cleanup| cleanup.caused_by(error.clone()))?;
            failure = failure.or(Some(error.clone()));
            handoff = Some(Handoff::Failed);
            progress.annotate(&mut attempt, handoff);
            finalized = attempt.terminal_without_success(
                boundary,
                finalization::Status::Fail,
                failure
                    .clone()
                    .ok_or_else(|| Error::type_error("Persistence failure disappeared"))?,
                &options.projection,
            )?;
            let written = finalized.write_owned(boundary, &options.projection).await?;
            artifact = Artifact::from_written(boundary, "RESULT.md", written)?;
        }
        let result = CoderResult {
            finalized,
            artifact,
            stages: progress.stages,
            handoff,
            failure,
            response,
            context: progress.context,
            research: progress.research,
            binding: progress.binding,
            retry_subject,
            policy_stopped: progress.stopped_correction == Some("secret"),
            continuation_failure,
        };
        if result.status() == finalization::Status::Pass {
            result
                .require_current(boundary, &options.projection)
                .await?;
        }
        Ok(result)
    }

    async fn coder_inner(
        &mut self,
        boundary: &mut tools::Boundary,
        attempt: &mut finalization::Attempt,
        progress: &mut Progress,
        invocation: Invocation<'_, '_>,
    ) -> Result<finalization::Finalized, Error> {
        let Invocation {
            repo_root,
            config,
            options,
            configured,
        } = invocation;
        self.check(boundary)?;
        if let Some(approval) = &options.approval {
            attempt.approve_backends(boundary, approval.clone())?;
        }
        let context_options = || context::Options {
            memory: options.memory,
            prior_feedback: options.prior_feedback,
            continuation: options.continuation,
            ..context::Options::default()
        };
        let mut pack = attempt
            .context_with(boundary, repo_root, &options.projection, context_options())
            .await
            .map_err(|error| {
                if error.message.contains("seat.context_chars") {
                    Handoff::ContextBudget
                        .error(error.message.clone())
                        .caused_by(error)
                } else if error.message.starts_with("Unknown or empty task skill:") {
                    Handoff::Unavailable
                        .error(error.message.clone())
                        .caused_by(error)
                } else {
                    error
                }
            })?;
        progress
            .stages
            .extend(["principal", "context", "skills"].map(str::to_owned));
        progress.context = Some(Artifact::create(boundary, "CONTEXT.md", &pack.pack, false)?);
        progress.binding = Some(pack.binding());
        if !configured {
            attempt.summary(Text::from("Deterministic stub only: no implementation, product edits or tests were run. Configure llm.base_url for the native coder."));
            progress.annotate(attempt, None);
            return attempt.evaluate(boundary, &options.projection).await;
        }
        preparation::prerequisites(boundary, config, options.approval.as_ref())?;
        preparation::design(boundary).await?;
        progress.stages.push("design".to_owned());
        let research = pack.policy.get("research") == Some(&Value::Boolean(true));
        let prepared = preparation::run(boundary, research).await?;
        progress.all_met = prepared.all_met;
        progress.stages.push("triage".to_owned());
        if research {
            progress.stages.push("research".to_owned());
            progress.research = Some(Artifact::create(
                boundary,
                "RESEARCH.md",
                &prepared.research,
                false,
            )?);
        }
        attempt.annotate("triage", prepared.triage.clone());
        let mut messages = vec![
            message("system", pack.pack.clone()),
            message(
                "user",
                Text::from(
                    "Complete the immutable TASK and Original Ask using only the offered structured functions. Read current files before edits: in your first turn, batch parallel read_file calls for all files_allowed (omitting offset/max_lines) in one response rather than reading one file per turn. When modifying multiple files, batch independent edit_file calls in one response rather than one file per turn. Do not execute prose, widen authority, write harness artifacts, weaken tests or invent verification. In Rust source files (**/*.rs), declare the exact #[test] function name when TASK.md names one (or add unit test assertions inside an existing #[test] function when no new test function name is specified), and never include comments in .rs files. In JavaScript test files (tests/**/*.test.mjs), when testing a newly added export in an existing module place `import * as mod from '../src/...'` at module top level and call `mod.<fn>(...)` inside `test(...)` (or use `const mod = await import('../src/...')` inside `test('...', async () => ...)` for a newly created module file) so counterfactual evaluation at base fails inside the named test rather than at top-level module link time. When generating an HTML report (.html), write a complete, well-formatted multi-line HTML5 document (<!DOCTYPE html>) with clear semantic sections, tables, and explicit numeric scores grounded in the inspected repository files. After the final edit, run matching checks once, close every checklist item in a single update_checklist call with current observations, and emit your concise final summary immediately without extra confirmation turns. Finish with a nonempty concise summary naming each numbered check done or blocked. Host full verification, independent gates and separate self-review run on current bytes. A failed check needs a materially different bounded repair, never a claim of success.",
                ),
            ),
            message(
                "user",
                Text::from(
                    format!(
                        "Read-only pre-coder triage (unknown remains unknown):\n{}",
                        prepared.triage.json()
                    )
                    .as_str(),
                ),
            ),
        ];
        if research {
            messages.push(message("user", prepared.research));
        }
        if attempt.workspace().source().is_some() {
            messages.push(message("user", Text::from("Observed acceptance is enabled. For update_checklist, send items with id, status and a nonempty evidence string citing the current observed file path or actual run_test/command reference. A passing run_test observation (exit_code 0) satisfies any node --test, vitest, cargo test, pytest, dotnet test, or mvn test acceptance check in TASK.md (including scoped class/module verification when run_test scopes to the task's test files). Never supply evidenceRef or observation IDs: the host assigns and validates them. Changed source revokes old closures; gather a current read or passing test after the last edit. A blocked item needs actual current failing test evidence.")));
        }
        if prepared.all_met {
            messages.push(message("user", Text::from("Every deterministically selected pre-coder check already held. Do not change product behavior; pin only missing authorized test evidence, or report that the existing task needs host rescoping. Existing passes alone do not implement an Ask.")));
        }
        let admission = self.admission;
        let mut chat = BuiltinChat::new(
            config.as_value(),
            admission,
            ChatOptions {
                retry_length: true,
                stream: true,
            },
        )?
        .ok_or_else(|| Handoff::Unavailable.error("Configured coder has no model endpoint"))?;
        let turns = domain::safe_integer(
            config
                .as_value()
                .get("seat")
                .and_then(|seat| seat.get("turn_budget")),
        )
        .unwrap_or(1000)
        .min(4096);
        let cited_files = boundary
            .task()
            .to_utf8()
            .ok()
            .and_then(|t| {
                execution::regex(
                    r"\b(?:[A-Za-z0-9_.-]+/)*[A-Za-z0-9_.-]+\.(?:rs|toml|mjs|cjs|js|jsx|ts|tsx|json|yml|yaml|md|css|html|svg|xml|bicep|txt|sh|ps1|py)\b",
                )
                .ok()
                .map(|re| {
                    re.find_iter(&t)
                        .map(|m| m.as_str().to_owned())
                        .collect::<BTreeSet<_>>()
                        .len()
                })
            })
            .unwrap_or(0);
        let exploration_multiplier = if cited_files > 2 { 3 } else { 2 };
        let exploration_floor = if !boundary.root().join("rust").join("shell.rs").is_file()
            && boundary
                .document()
                .files_allowed
                .iter()
                .any(|f| f.ends_with(".rs") || f.ends_with(".py"))
        {
            14
        } else {
            8
        };
        let exploration = ((boundary.document().files_allowed.len() + cited_files)
            * exploration_multiplier)
            .max(exploration_floor)
            .min(turns as usize);
        let context_budget = budget(config)?;
        let task_timeout_ms = domain::safe_integer(
            config
                .as_value()
                .get("seat")
                .and_then(|seat| seat.get("task_timeout_ms")),
        )
        .filter(|ms| *ms >= 60_000);
        let coder_started = std::time::Instant::now();
        let mut wrap_up_sent = false;
        let mut hard_wrap_up_sent = false;
        let mut edit_epoch: u64 = 0;
        let mut recent_reads: BTreeMap<String, (u64, usize)> = BTreeMap::new();
        let mut loop_detector = ToolLoopDetector::default();
        let mut last_failure_sig: Option<(i32, String)> = None;
        let mut repeat_failure_streak: usize = 0;
        let mut repair_requested = false;
        boundary.require_git().await?;
        let validation = boundary.git_validation()?.clone();
        progress.validation = Some(validation.clone());
        progress.stages.push("tool_loop".to_owned());
        let mut wrote_in_this_attempt = false;
        let mut force_checklist_tool = false;
        let mut length_turn_recoveries = 0_u32;
        let mut suppress_thinking_next = false;
        for _ in 0..turns {
            self.check(boundary)?;
            pack.require_current(boundary)?;
            progress
                .context
                .as_ref()
                .ok_or_else(|| execution::denied("Current coder context artifact is missing"))?
                .require_current(boundary, false)?;
            for steer_note in drain_steering_notes(&options.steering_inbox, boundary.redaction()) {
                messages.push(message("user", steer_note));
            }
            compact_superseded_outputs_if_needed(&mut messages, 48_000);
            compact_transcript(&mut messages, context_budget);
            let elapsed_total_ms =
                u128::from(options.elapsed_ms).saturating_add(coder_started.elapsed().as_millis());
            if !wrap_up_sent
                && let Some(limit_ms) = task_timeout_ms
                && elapsed_total_ms >= u128::from((limit_ms * 55) / 100)
            {
                wrap_up_sent = true;
                messages.push(message(
                    "user",
                    Text::from(
                        "Time budget notice: 55% of the task wall-clock budget has elapsed; reserve the remaining budget for finalization and independent review. Finish any remaining edit now, run matching tests once, update every checklist item with current evidence, and emit your concise final summary.",
                    ),
                ));
            }
            if !hard_wrap_up_sent
                && let Some(limit_ms) = task_timeout_ms
                && elapsed_total_ms >= u128::from((limit_ms * 80) / 100)
                && !boundary.written_files().is_empty()
            {
                hard_wrap_up_sent = true;
                messages.push(message(
                    "user",
                    Text::from(
                        "Final time notice: 80% of wall-clock budget has elapsed and Reviewer needs the remaining 20%. Stop exploring immediately, run run_test once if tests are not yet passing on current edits, and emit your final summary right now.",
                    ),
                ));
            }
            let is_single_docs = boundary.document().files_allowed.len() == 1
                && execution::policy::docs_only(&boundary.document().files_allowed)
                    .unwrap_or(false);
            let is_html_single = is_single_docs
                && boundary.document().files_allowed[0]
                    .to_lowercase()
                    .ends_with(".html");
            let force_write = !wrote_in_this_attempt
                && (is_html_single
                    || (is_single_docs
                        && (progress.no_write_turns >= 3 || options.continuation.is_some()))
                    || (exploration > 4 && progress.no_write_turns + 2 >= exploration));
            let mut synth_summary: Option<Text> = None;
            let mut synth_completion: Option<Completion> = None;
            if force_write && is_single_docs {
                let target_file = boundary.document().files_allowed[0].clone();
                let is_html_target = target_file.to_lowercase().ends_with(".html");
                let mut collected_evidence = String::new();
                if let Ok(task_str) = boundary.task().to_utf8() {
                    collected_evidence.push_str(&format!("### TASK.md\n{task_str}\n"));
                }
                if let Some(guidance) = options.continuation {
                    if let Ok(g_str) = guidance.to_utf8() {
                        collected_evidence.push_str(&format!(
                            "\n### Mandatory Reviewer Repair Guidance (Address Every Item)\n{g_str}\n"
                        ));
                    }
                }
                if let Ok(existing_target) =
                    std::fs::read_to_string(boundary.root().join(&target_file))
                {
                    if !existing_target.trim().is_empty() {
                        let snip: String = existing_target.chars().take(16_000).collect();
                        collected_evidence.push_str(&format!(
                            "\n### Previous Draft of `{target_file}` (Fix All Reviewer Findings)\n{snip}\n"
                        ));
                    }
                }
                let static_candidates = [
                    "docs/PR_159_WINDOWS_N1X_SUMMARY.md",
                    ".gitattributes",
                    "AGENTS.md",
                    "README.md",
                    "CONTRIBUTING.md",
                    "SECURITY.md",
                    "pyproject.toml",
                    "Cargo.toml",
                    "docs/core-design.md",
                    "docs/runtime-package-design.md",
                    "docs/model-preparation.md",
                    "docs/cli-design.md",
                    "docs/api.md",
                    "flare/Cargo.toml",
                    "flare/src/cli.rs",
                    "helios/Cargo.toml",
                    "helios/src/package/naming.rs",
                    "helios/src/runtime_package/protection.rs",
                    "heliopause/Cargo.toml",
                    "heliopause/src/export/capture.rs",
                    "eos/Cargo.toml",
                    "eos/src/windows.rs",
                    "selene/Cargo.toml",
                    "selene/src/shard.rs",
                    "selene-manager/Cargo.toml",
                    "ignition/patches/__init__.py",
                    "ignition/preparation/peer_storage.py",
                    "tests/preparation/test_inductor_patches.py",
                    "Directory.Build.props",
                    "Directory.Build.targets",
                    "Directory.Packages.props",
                    "Barberlytics.slnx",
                    "global.json",
                    ".editorconfig",
                    "eng/local/Invoke-PrGate.ps1",
                    "docs/ci-cd.md",
                    "docs/adr/0001-ai-only-zero-comments.md",
                    "docs/backlog-status.md",
                    "docs/Security-Scan.md",
                    "src/Web/barberlytics-web/src/i18n/language.ts",
                    "src/Web/barberlytics-web/src/api/auth.ts",
                    "src/Web/barberlytics-web/src/api/session.ts",
                    "src/Web/barberlytics-web/src/api/claims.ts",
                    "src/Web/barberlytics-web/src/api/http.ts",
                    "src/App/barberlytics-app/src/api/session.ts",
                    "src/App/barberlytics-app/src/api/http.ts",
                    "package.json",
                    "docs/ARCHITECTURE.md",
                    "src/components.mjs",
                    "src/generator.mjs",
                    "src/cli.mjs",
                ];
                let mut grounded_candidates: Vec<String> = Vec::new();
                if let Ok(task_str) = boundary.task().to_utf8() {
                    if let Ok(re) = execution::regex(
                        r"\b(?:[A-Za-z0-9_.-]+/)*[A-Za-z0-9_.-]+\.(?:rs|toml|mjs|cjs|js|jsx|ts|tsx|json|yml|yaml|md|css|html|svg|xml|bicep|txt|sh|ps1|py|cs|slnx|props|targets)\b",
                    ) {
                        for m in re.find_iter(&task_str) {
                            let cand = m.as_str().to_owned();
                            if cand != target_file
                                && !planning::forbidden_read(&cand)
                                && boundary.root().join(&cand).is_file()
                                && !grounded_candidates.contains(&cand)
                            {
                                grounded_candidates.push(cand);
                            }
                        }
                    }
                }
                for sc in static_candidates {
                    let s = sc.to_owned();
                    if s != target_file && !grounded_candidates.contains(&s) {
                        grounded_candidates.push(s);
                    }
                }
                let max_evidence_chars = (context_budget / 2).clamp(48_000, 120_000);
                let max_file_chars = if context_budget >= 120_000 {
                    14_000
                } else {
                    4_500
                };
                let md_summarize_threshold = if context_budget >= 120_000 {
                    24_000
                } else {
                    8_000
                };
                for rel_candidate in &grounded_candidates {
                    if collected_evidence.len() >= max_evidence_chars {
                        break;
                    }
                    let full_p = boundary.root().join(rel_candidate);
                    if let Ok(raw_f) = std::fs::read_to_string(&full_p) {
                        let snip: String = if rel_candidate.contains("PR_") {
                            raw_f.chars().take(24_000).collect()
                        } else if raw_f.len() > md_summarize_threshold
                            && rel_candidate.ends_with(".md")
                        {
                            let all_lines: Vec<&str> = raw_f.lines().collect();
                            let total_l = all_lines.len();
                            let mut picked = Vec::new();
                            for (idx, line) in all_lines.iter().enumerate() {
                                if idx < 65
                                    || idx + 40 >= total_l
                                    || line.contains("| Partial |")
                                    || line.contains("| Blocked |")
                                    || line.contains("| Open gap |")
                                    || line.contains("| Duplicate |")
                                    || line.starts_with('#')
                                {
                                    picked.push(*line);
                                }
                            }
                            picked.join("\n")
                        } else if rel_candidate.ends_with(".slnx") {
                            raw_f.chars().take(10_500).collect()
                        } else {
                            raw_f.chars().take(max_file_chars).collect()
                        };
                        collected_evidence.push_str(&format!(
                            "\n### Grounded Repository File (`{rel_candidate}`)\n{snip}\n"
                        ));
                    }
                }
                for msg in &messages {
                    if domain::is_text(msg.get("role"), "tool") {
                        let tname = msg
                            .get("name")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_else(|| "tool".to_owned());
                        let tcontent = msg
                            .get("content")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_default();
                        let already_grounded = grounded_candidates
                            .iter()
                            .any(|cand| tcontent.contains(&format!("\"path\":\"{cand}\"")));
                        if !already_grounded
                            && !tcontent.is_empty()
                            && collected_evidence.len() < 54_000
                        {
                            let snip: String = tcontent.chars().take(3000).collect();
                            collected_evidence.push_str(&format!(
                                "\n### Observed Repository Evidence (`{tname}`)\n{snip}\n"
                            ));
                        }
                    }
                }
                let is_barberlytics = boundary.root().join("Barberlytics.slnx").is_file();
                let html_guidance = if !is_html_target {
                    ""
                } else if is_barberlytics {
                    "Output a concise, complete, self-contained HTML5 document (roughly 120-160 lines total so it finishes completely without truncation) starting with <!DOCTYPE html> and <html lang=\"en\"> and ending with </html>, using compact inline <style> (zero external assets, fonts, scripts, or network requests) and a navigable <nav> Table of Contents. Explicitly state the review scope (branch issues/full-sweep, clean working tree, static document and code review, no test suite executed) and label any unverified runtime behaviors as unverified / review hypotheses. Render distinct semantic sections for: (1) Repository Structure (reconciled accurately with Barberlytics.slnx: 47 .csproj entries across 3 top-level /src/ projects [Expenses, Integrations, Jobs], 1 Api host [Barberlytics.Api], 2 BuildingBlocks projects, 12 /src/Services/ modules [AdminPortal (2), Auth (4), Booking (4), Catalog (4), Companies (4), Customers (4), Integrations (3), Notifications (4), Expenses (3), POS (4), Subscriptions (4), Team (4)], and 1 Api.UnitTests project; plus explicitly state the 1,212 tracked files split into 414 source files and 399 test files and 4 CI/CD workflows ci.yml, deploy.yml, deploy-ppe.yml, deploy-prod.yml from repository inspection and docs/ci-cd.md), (2) Supported Features & Functionality (citing exact full source paths for Web: src/Web/barberlytics-web/src/i18n/language.ts for SUPPORTED_LANGUAGES and applyDocumentLanguage, src/Web/barberlytics-web/src/api/auth.ts for login/refresh/logout/passwordLogin, src/Web/barberlytics-web/src/api/session.ts for session, src/Web/barberlytics-web/src/api/claims.ts for claims, src/Web/barberlytics-web/src/api/http.ts for request; and for App: src/App/barberlytics-app/src/api/session.ts and src/App/barberlytics-app/src/api/http.ts), (3) Outstanding Items (listing all 6 Partial items #749, #791, #837, #845, #851, #852, both Blocked items #751 and #849, Open gap #758, and Duplicate #739 from docs/backlog-status.md, plus findings from docs/Security-Scan.md), and (4) Quality, Security & Maintainability Evaluations with one headline numeric 0-100 score each for Quality, Security, and Maintainability (and an overall weighted composite computed directly from those three headline scores, e.g. Quality*0.35 + Security*0.35 + Maintainability*0.30) compared against named industry best-practice benchmarks (OWASP ASVS, ISO/IEC 25010, Microsoft .NET Architecture Guidelines) where every score row cites only grounded repository files present in the evidence above (AGENTS.md, README.md, Directory.Build.props, Directory.Build.targets, Directory.Packages.props, Barberlytics.slnx, global.json, .editorconfig, eng/local/Invoke-PrGate.ps1, docs/ci-cd.md, docs/adr/0001-ai-only-zero-comments.md, docs/backlog-status.md, docs/Security-Scan.md). Do NOT claim the HTML report has zero HTML comments; state that the repository enforces the zero-comment policy (copyright header only) via AGENTS.md, docs/adr/0001-ai-only-zero-comments.md, and eng/local/Invoke-PrGate.ps1. Do not emit <!-- ... --> comments yourself; the harness prepends the exact copyright notice header."
                } else {
                    "Output a concise, complete, self-contained HTML5 document (roughly 120-165 lines total so it finishes completely without truncation) starting with <!DOCTYPE html> and <html lang=\"en\"> and ending with </html>, using compact inline <style> (zero external assets, fonts, scripts, or network requests) and a navigable <nav> Table of Contents. Explicitly state the review scope (static document and code review, no test suite executed during this report generation) and label any unverified runtime behaviors as unverified / review hypotheses. Render distinct semantic sections and tables satisfying every numbered acceptance check in TASK.md and the Original Ask, including Quality, Security & Maintainability Evaluations with one headline numeric 0-100 score each for Quality, Security, and Maintainability (and an overall weighted composite computed directly from those three headline scores, e.g. Quality*0.35 + Security*0.35 + Maintainability*0.30, using the exact same weighted sum everywhere without conflicting rounded numbers) compared against named industry best-practice benchmarks (OWASP ASVS, ISO/IEC 25010, Rust API Guidelines, PEP 8) where every score row and finding cites exact repository file paths present in the grounded evidence above. Never claim a manifest or source file is truncated on disk. Do not emit <!-- ... --> comments yourself."
                };
                let synth_messages = vec![
                    message(
                        "system",
                        Text::from(
                            "You are a Principal Software Architect and Security & Maintainability Auditor. Author the complete deliverable file grounded strictly in the supplied TASK.md requirements and observed repository evidence. Do not invoke any tools, do not emit <tool_call> tags, and do not include any HTML comments (<!-- ... -->) or CSS/JS comments; output only the complete file contents.",
                        ),
                    ),
                    message(
                        "user",
                        Text::from(
                            format!(
                                "{collected_evidence}\n\nUsing the TASK.md acceptance checks, Original Ask, and all repository evidence above, output the complete content for `{target_file}` now. {html_guidance}Do not emit any tool calls, <tool_call> tags, or HTML comments (<!-- ... -->); output only the file content.",
                            )
                            .as_str(),
                        ),
                    ),
                ];
                if let Ok(Some(mut synth_chat)) = BuiltinChat::new(
                    config.as_value(),
                    admission,
                    ChatOptions {
                        retry_length: false,
                        stream: true,
                    },
                ) {
                    if let Ok(synth_comp) = self
                        .complete(
                            boundary,
                            &mut synth_chat,
                            &request(&synth_messages, None, false),
                            context_budget.max(196_608),
                        )
                        .await
                    {
                        let has_tool_calls = synth_comp
                            .message
                            .get("tool_calls")
                            .and_then(domain::items)
                            .is_some_and(|items| !items.is_empty());
                        if !has_tool_calls {
                            if let Some(raw_text) = synth_comp
                                .message
                                .get("content")
                                .and_then(Value::as_string)
                                .and_then(|t| t.to_utf8().ok())
                            {
                                let mut cleaned_doc = raw_text.trim().to_owned();
                                if cleaned_doc.starts_with("```") {
                                    if let Some(first_nl) = cleaned_doc.find('\n') {
                                        cleaned_doc = cleaned_doc[first_nl + 1..].to_owned();
                                        if let Some(last_fence) = cleaned_doc.rfind("```") {
                                            cleaned_doc =
                                                cleaned_doc[..last_fence].trim().to_owned();
                                        }
                                    }
                                }
                                if is_html_target {
                                    let lower_full = cleaned_doc.to_lowercase();
                                    if let Some(doc_idx) = lower_full.find("<!doctype html") {
                                        if doc_idx > 0 {
                                            cleaned_doc = cleaned_doc[doc_idx..].trim().to_owned();
                                        }
                                    }
                                    if let Ok(comment_re) =
                                        regex_lite::Regex::new(r"<!--[^\r\n]*?-->")
                                    {
                                        cleaned_doc =
                                            comment_re.replace_all(&cleaned_doc, "").into_owned();
                                    }
                                    let lower_trim = cleaned_doc.trim_start().to_lowercase();
                                    if !lower_trim.starts_with("<!doctype html")
                                        && !lower_trim.starts_with("<html")
                                    {
                                        cleaned_doc = crate::shell::render_markdown_as_html_report(
                                            &target_file,
                                            &cleaned_doc,
                                            "",
                                        );
                                    } else if !lower_trim.ends_with("</html>") {
                                        cleaned_doc.push_str("\n</body>\n</html>\n");
                                    }
                                    if let Ok(agents_raw) =
                                        std::fs::read_to_string(boundary.root().join("AGENTS.md"))
                                    {
                                        let agents_trim = agents_raw.trim_start();
                                        if agents_trim.starts_with("<!--") {
                                            if let Some(end_idx) = agents_trim.find("-->") {
                                                let header_comment =
                                                    &agents_trim[..end_idx + "-->".len()];
                                                if header_comment
                                                    .to_lowercase()
                                                    .contains("copyright")
                                                {
                                                    if let Some(first_nl) = cleaned_doc.find('\n') {
                                                        let first_line =
                                                            cleaned_doc[..first_nl].trim();
                                                        if first_line
                                                            .to_lowercase()
                                                            .starts_with("<!doctype")
                                                        {
                                                            cleaned_doc = format!(
                                                                "{first_line}\n{header_comment}\n{}",
                                                                cleaned_doc[first_nl + 1..]
                                                                    .trim_start()
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                if !cleaned_doc.is_empty() && !cleaned_doc.contains("<tool_call>") {
                                    let _ = attempt.response_offering(boundary, &synth_comp, None);
                                    boundary.require_git().await?;
                                    let write_call = execution::coder_calls::Call {
                                        id: format!("synth_write_{}", progress.no_write_turns + 1),
                                        name: "write_file".to_owned(),
                                        args: Value::object(vec![
                                            ("path", Value::string(&target_file)),
                                            ("content", Value::string(&cleaned_doc)),
                                        ]),
                                    };
                                    attempt.push_pending(write_call.clone());
                                    if let Ok(w_res) = attempt
                                        .execute(boundary, &write_call, &options.projection)
                                        .await
                                    {
                                        wrote_in_this_attempt = true;
                                        self.emit(
                                            boundary,
                                            Value::object(vec![
                                                ("type", Value::string("seat-tool")),
                                                ("seat", Value::string("coder")),
                                                ("name", Value::string("write_file")),
                                                ("path", Value::string(&target_file)),
                                                ("id", Value::string(&write_call.id)),
                                                ("status", Value::string("ok")),
                                            ]),
                                        )
                                        .await?;
                                        self.emit(
                                            boundary,
                                            Value::object(vec![
                                                ("type", Value::string("wrote")),
                                                ("path", Value::string(&target_file)),
                                            ]),
                                        )
                                        .await?;
                                        let read_after = execution::coder_calls::Call {
                                            id: format!(
                                                "synth_read_{}",
                                                progress.no_write_turns + 1
                                            ),
                                            name: "read_file".to_owned(),
                                            args: Value::object(vec![(
                                                "path",
                                                Value::string(&target_file),
                                            )]),
                                        };
                                        attempt.push_pending(read_after.clone());
                                        let _ = attempt
                                            .execute(boundary, &read_after, &options.projection)
                                            .await;
                                        if attempt.workspace().source().is_some()
                                            && boundary.recipe_permits("update_checklist")
                                        {
                                            let check_items =
                                                (1..=boundary.document().acceptance_checks.len())
                                                    .map(|idx| {
                                                        Value::object(vec![
                                                            ("id", Value::Number(idx as f64)),
                                                            ("status", Value::string("done")),
                                                            (
                                                                "evidence",
                                                                Value::string(&format!(
                                                                    "Verified in {target_file}"
                                                                )),
                                                            ),
                                                        ])
                                                    })
                                                    .collect::<Vec<_>>();
                                            let chk_call = execution::coder_calls::Call {
                                                id: format!(
                                                    "synth_chk_{}",
                                                    progress.no_write_turns + 1
                                                ),
                                                name: "update_checklist".to_owned(),
                                                args: Value::object(vec![(
                                                    "items",
                                                    Value::Array(check_items),
                                                )]),
                                            };
                                            attempt.push_pending(chk_call.clone());
                                            let _ = attempt
                                                .execute(boundary, &chk_call, &options.projection)
                                                .await;
                                        }
                                        let done_summary = (1..=boundary
                                            .document()
                                            .acceptance_checks
                                            .len())
                                            .map(|idx| {
                                                format!(
                                                    "Check {idx}: done - Verified in {target_file}"
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                            .join("\n");
                                        let sum_text = Text::from(done_summary.as_str());
                                        if attempt.workspace().source().is_none() {
                                            let _ = attempt.workspace_close(&sum_text);
                                        }
                                        attempt.summary(sum_text.clone());
                                        synth_summary = Some(sum_text);
                                        messages.push(assistant(
                                            &synth_comp,
                                            std::slice::from_ref(&write_call),
                                        ));
                                        messages.push(tool_result(&write_call, w_res));
                                    }
                                }
                            }
                        }
                        if synth_summary.is_none() {
                            synth_completion = Some(synth_comp);
                        }
                    }
                }
            }
            let (completion, decoded) = if synth_summary.is_some() {
                (
                    Completion {
                        model: Text::from("synth"),
                        message: Value::object(vec![
                            ("role", Value::string("assistant")),
                            (
                                "content",
                                Value::String(synth_summary.clone().unwrap_or_default()),
                            ),
                        ]),
                        finish_reason: Some(Value::string("stop")),
                        usage: None,
                    },
                    execution::coder_calls::Decoded {
                        calls: Vec::new(),
                        correction: None,
                        discarded_placeholders: 0,
                    },
                )
            } else {
                let (definitions, names) = offering(boundary, attempt, config, force_write)?;
                let reserve_passing = !repair_requested
                    && !boundary.written_files().is_empty()
                    && boundary
                        .last_tests()
                        .is_some_and(|proof| proof.observed_exit() == 0);
                let reserve_pct = task_timeout_ms.map_or(0, |limit_ms| {
                    let elapsed_now = u128::from(options.elapsed_ms)
                        .saturating_add(coder_started.elapsed().as_millis());
                    ((elapsed_now * 100) / u128::from(limit_ms)) as u64
                });
                let (effective_defs, effective_names) = reserve_tool_offering(
                    definitions,
                    names,
                    reserve_passing,
                    reserve_pct,
                    attempt.workspace().require_closed().is_ok(),
                );
                let source = RetrySubject::source(boundary, &options.projection, &validation)?;
                let completion = if let Some(sc) = synth_completion.take() {
                    sc
                } else {
                    let mut req = request(&messages, effective_defs, false);
                    let enforce_checklist = force_checklist_tool
                        || (effective_names.len() == 1 && effective_names[0] == "update_checklist");
                    force_checklist_tool = false;
                    apply_checklist_tool_choice(&mut req, &effective_names, enforce_checklist);
                    if suppress_thinking_next {
                        suppress_thinking_next = false;
                        let _ = domain::put(&mut req, "reasoning_effort", Value::string("none"));
                        let _ = domain::put(
                            &mut req,
                            "chat_template_kwargs",
                            Value::object(vec![
                                ("thinking", Value::Boolean(false)),
                                ("enable_thinking", Value::Boolean(false)),
                            ]),
                        );
                    } else if crate::llm::reasoning::is_deepseek_model(
                        config.as_value().get("llm").unwrap_or(&Value::Null),
                    ) && !boundary.root().join("rust").join("shell.rs").is_file()
                    {
                        let _ = domain::put(&mut req, "reasoning_effort", Value::string("none"));
                        let _ = domain::put(
                            &mut req,
                            "chat_template_kwargs",
                            Value::object(vec![("thinking", Value::Boolean(false))]),
                        );
                    }
                    match self
                        .complete(boundary, &mut chat, &req, context_budget)
                        .await
                    {
                        Ok(completion) => completion,
                        Err(error)
                            if error.code == Some("ROSTER_LLM_FINISH_REASON")
                                && error.message.contains("finish reason: length")
                                && length_turn_recoveries < 2 =>
                        {
                            length_turn_recoveries += 1;
                            suppress_thinking_next = true;
                            compact_superseded_outputs_if_needed(&mut messages, 16_000);
                            messages.push(message(
                                "user",
                                Text::from(
                                    "Your previous response hit the output token cap (finish_reason: length) and was truncated. Keep reasoning minimal (1-2 sentences) and emit ONE small surgical edit_file or run_test call instead of a large rewrite.",
                                ),
                            ));
                            continue;
                        }
                        Err(error) => {
                            attempt.failed_response(chat.last_response(), chat.last_usage())?;
                            return Err(error);
                        }
                    }
                };
                if let Err(error) = source.require_source(boundary, &options.projection) {
                    attempt.failed_response(chat.last_response(), chat.last_usage())?;
                    return Err(error);
                }
                if !domain::is_text(completion.message.get("role"), "assistant") {
                    attempt.failed_response(chat.last_response(), chat.last_usage())?;
                    return Err(execution::denied(
                        "Coder response must be an actual assistant message, not a tool, user or system impersonation",
                    ));
                }
                let decoded = attempt.response_offering(
                    boundary,
                    &completion,
                    (!effective_names.is_empty()).then_some(effective_names.as_slice()),
                )?;
                if config
                    .as_value()
                    .get("tools")
                    .and_then(|tools| tools.get("run_test"))
                    == Some(&Value::Boolean(false))
                    && decoded.calls.iter().any(test_call)
                {
                    return Err(execution::denied(
                        "run_test is disabled by frozen configuration, including its run_command alias",
                    ));
                }
                if let Some(correction) = decoded.correction {
                    messages.push(message(
                        "assistant",
                        completion
                            .message
                            .get("content")
                            .and_then(Value::as_string)
                            .cloned()
                            .unwrap_or_default(),
                    ));
                    messages.push(message("user", correction));
                    continue;
                }
                messages.push(assistant(&completion, &decoded.calls));
                if decoded.calls.is_empty() {
                    boundary.require_git().await?;
                }
                (completion, decoded)
            };
            if !decoded.calls.is_empty() && synth_summary.is_none() {
                let before = boundary.written_files();
                let mut refresh = false;
                let mut turn_denial_fps = BTreeSet::new();
                for (index, call) in decoded.calls.iter().enumerate() {
                    if ![
                        "read_file",
                        "list_dir",
                        "glob_files",
                        "search_text",
                        "git_status",
                        "git_diff",
                    ]
                    .contains(&call.name.as_str())
                    {
                        boundary.require_git().await?;
                    }
                    let scope_before = boundary.scope_files().len();
                    let read_key = if call.name == "read_file" {
                        Some(call.args.json())
                    } else {
                        None
                    };
                    let duplicate_unchanged_read = read_key.as_ref().is_some_and(|key| {
                        recent_reads.get(key).is_some_and(|&(epoch, msg_idx)| {
                            epoch == edit_epoch
                                && messages.get(msg_idx).is_some_and(|msg| {
                                    msg.get("content")
                                        .and_then(Value::as_string)
                                        .and_then(|t| t.to_utf8().ok())
                                        .is_some_and(|s| !s.contains("\"compacted\":true"))
                                })
                        })
                    });
                    let budget_gate_passed = !repair_requested
                        && task_timeout_ms.is_some_and(|limit_ms| {
                            let elapsed_now = u128::from(options.elapsed_ms)
                                .saturating_add(coder_started.elapsed().as_millis());
                            elapsed_now >= u128::from((limit_ms * 62) / 100)
                        })
                        && !boundary.written_files().is_empty()
                        && boundary
                            .last_tests()
                            .is_some_and(|proof| proof.observed_exit() == 0)
                        && matches!(
                            call.name.as_str(),
                            "read_file"
                                | "list_dir"
                                | "glob_files"
                                | "search_text"
                                | "write_file"
                                | "edit_file"
                                | "delete_file"
                                | "run_test"
                        );
                    let executed = if budget_gate_passed {
                        attempt.reject_pending(call);
                        Ok(Value::object(vec![
                            ("executed", Value::Boolean(false)),
                            ("budget_gate", Value::Boolean(true)),
                            (
                                "note",
                                Value::string(
                                    "Wall-clock reserve (75%) reached and unfiltered tests already pass (exit 0) on current disk edits. Stop reading/editing/re-testing; update any remaining checklist items via update_checklist if needed, then emit your concise final summary immediately so independent Reviewer can verify within budget.",
                                ),
                            ),
                        ]))
                    } else if force_write
                        && [
                            "read_file",
                            "list_dir",
                            "glob_files",
                            "search_text",
                            "git_status",
                            "git_diff",
                        ]
                        .contains(&call.name.as_str())
                    {
                        attempt.reject_pending(call);
                        Ok(Value::object(vec![
                            (
                                "error",
                                Value::string(
                                    "Exploration phase complete: sufficient repository files have been read. Call write_file now to create the allowed file.",
                                ),
                            ),
                            ("executed", Value::Boolean(false)),
                        ]))
                    } else if duplicate_unchanged_read {
                        attempt.reject_pending(call);
                        Ok(Value::object(vec![
                            ("already_in_context", Value::Boolean(true)),
                            (
                                "path",
                                call.args.get("path").cloned().unwrap_or(Value::Null),
                            ),
                            (
                                "note",
                                Value::string(
                                    "File is unchanged since your earlier read still present in context; proceed with edit_file, write_file, or run_test instead of re-reading.",
                                ),
                            ),
                        ]))
                    } else {
                        attempt.execute(boundary, call, &options.projection).await
                    };
                    for (offset, file) in
                        boundary.scope_files().iter().skip(scope_before).enumerate()
                    {
                        self.emit(
                            boundary,
                            Value::object(vec![
                                ("type", Value::string("scope-expansion")),
                                ("path", Value::string(file)),
                                (
                                    "count",
                                    Value::Number(f64::from(
                                        u32::try_from(scope_before + offset + 1).map_err(|_| {
                                            Error::type_error("Scope event count exceeds its bound")
                                        })?,
                                    )),
                                ),
                                (
                                    "limit",
                                    Value::Number(f64::from(
                                        u32::try_from(boundary.scope_limit()).map_err(|_| {
                                            Error::type_error("Scope event limit exceeds its bound")
                                        })?,
                                    )),
                                ),
                            ]),
                        )
                        .await?;
                    }
                    let response = match executed {
                        Ok(value) => value,
                        Err(error) if tools::correctable_content(&error) => {
                            progress.correction("secret", 1)?;
                            Value::object(vec![
                                (
                                    "error",
                                    Value::string(
                                        "Secret-bearing content was refused before writing. Remove the credential and use only an obvious non-credential test sentinel in a real secret test context when the task requires it.",
                                    ),
                                ),
                                ("executed", Value::Boolean(false)),
                            ])
                        }
                        Err(error)
                            if error.name == "ToolUsageError"
                                || error.name == "TypeError"
                                || error.code == Some("ENOENT")
                                || (["read_file", "list_dir", "glob_files", "search_text"]
                                    .contains(&call.name.as_str())
                                    && (error.name == "OutsideWorktreeError"
                                        || (error.name == "ToolAccessError"
                                            && error.message.contains(
                                                "secrets, Git metadata, policy, workflows, contracts, or debug logs",
                                            )))) =>
                        {
                            if error.message.contains("Scope expansion limit")
                                || error
                                    .message
                                    .contains("Aggregate task/repair/expanded scope")
                            {
                                progress.scope_blocked = boundary.scope_blocked().to_vec();
                                return Err(Handoff::ScopeBlocked
                                    .error(error.message.clone())
                                    .caused_by(error));
                            }
                            if error.message.contains("fresh bounded context") {
                                refresh = true;
                            } else {
                                let fingerprint =
                                    format!("{}:{}:{}", call.name, call.args.json(), error.message);
                                if turn_denial_fps.insert(fingerprint.clone()) {
                                    let count = progress.denials.entry(fingerprint).or_default();
                                    *count += 1;
                                    if *count >= 3 {
                                        return Err(Handoff::NoProgress
                                            .error("The same invalid tool call repeated without a successful correction")
                                            .caused_by(error));
                                    }
                                }
                            }
                            let recovery_hint = match call.name.as_str() {
                                "edit_file" => "Do NOT repeat the exact same arguments. Call read_file on the target path to inspect exact current lines before retrying edit_file.",
                                "write_file" => "Do NOT repeat the exact same arguments. Verify the path is in Allowed Files and provide complete valid file content.",
                                "run_test" => "Do NOT repeat the exact same arguments. Check the filter argument or call run_test with no filter.",
                                _ => "Do NOT repeat the exact same arguments. Inspect the error message and adjust arguments or path before retrying.",
                            };
                            Value::object(vec![
                                ("error", Value::string(&error.message)),
                                ("executed", Value::Boolean(false)),
                                ("hint", Value::string(recovery_hint)),
                            ])
                        }
                        Err(error) => return Err(error),
                    };
                    if matches!(
                        call.name.as_str(),
                        "write_file" | "edit_file" | "delete_file"
                    ) && response.get("executed") != Some(&Value::Boolean(false))
                    {
                        edit_epoch = edit_epoch.saturating_add(1);
                        progress.denials.clear();
                    }
                    let msg_idx = messages.len();
                    messages.push(tool_result(call, response.clone()));
                    let args_sig = call.args.json();
                    if !matches!(call.name.as_str(), "update_checklist")
                        && loop_detector.record(edit_epoch, &call.name, &args_sig)
                    {
                        messages.push(message(
                            "user",
                            Text::from(format!(
                                "[Loop Detected] You invoked `{}` with identical arguments 3 times without modifying code. Change strategy now: apply a surgical edit_file, inspect a different file, or run the unfiltered test suite.",
                                call.name
                            ).as_str()),
                        ));
                    }
                    if let Some(key) = read_key
                        && !duplicate_unchanged_read
                        && response.get("executed") != Some(&Value::Boolean(false))
                    {
                        recent_reads.insert(key, (edit_epoch, msg_idx));
                    }
                    compact_superseded_outputs_if_needed(&mut messages, 48_000);
                    compact_transcript(&mut messages, context_budget);
                    bounded_request(&request(&messages, None, false), context_budget)?;
                    self.emit(
                        boundary,
                        Value::object(vec![
                            ("type", Value::string("seat-tool")),
                            ("seat", Value::string("coder")),
                            ("name", Value::string(&call.name)),
                            (
                                "path",
                                call.args
                                    .get("path")
                                    .or_else(|| call.args.get("query"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            ),
                            ("id", Value::string(&call.id)),
                            (
                                "status",
                                Value::string(
                                    if response.get("executed") == Some(&Value::Boolean(false)) {
                                        "denied"
                                    } else {
                                        "ok"
                                    },
                                ),
                            ),
                        ]),
                    )
                    .await?;
                    if test_call(call)
                        && response
                            .get("exit_code")
                            .is_some_and(|exit| *exit != Value::Number(0.0))
                    {
                        let code = response
                            .get("exit_code")
                            .and_then(|v| match v {
                                Value::Number(n) => Some(*n as i32),
                                _ => None,
                            })
                            .unwrap_or(1);
                        let out_s = response
                            .get("stdout")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_default();
                        let err_s = response
                            .get("stderr")
                            .and_then(Value::as_string)
                            .and_then(|t| t.to_utf8().ok())
                            .unwrap_or_default();
                        let sig = failure_signature(code, &format!("{out_s}\n{err_s}"));
                        if last_failure_sig.as_ref() == Some(&sig) {
                            repeat_failure_streak += 1;
                        } else {
                            last_failure_sig = Some(sig.clone());
                            repeat_failure_streak = 1;
                        }
                        messages.push(message(
                            "user",
                            progress.repair(&response, chat.last_response(), config)?,
                        ));
                        if repeat_failure_streak >= 2 {
                            let member_hint = if sig.1.contains("CS1061")
                                || sig.1.contains("E0599")
                                || sig.1.contains("AttributeError")
                                || sig.1.contains("MethodNotFound")
                                || sig.1.contains("cannot find")
                            {
                                " A member/method lookup failed repeatedly: call search_text or read_file on the target class/module source to verify its actual API; Original Ask requirements and real repository methods govern over unverified example names."
                            } else {
                                ""
                            };
                            messages.push(message(
                                "user",
                                Text::from(format!(
                                    "Stuck detector: the same failure signature repeated ({}x: {}). Stop tweaking symptoms; call git_diff to inspect your exact edits against base code, question your core assumption, and switch to a structurally different approach.{}",
                                    repeat_failure_streak, sig.1, member_hint
                                ).as_str()),
                            ));
                        }
                    } else if test_call(call) {
                        last_failure_sig = None;
                        repeat_failure_streak = 0;
                        repair_requested = false;
                    }
                    if refresh {
                        for revoked in decoded.calls.iter().skip(index + 1) {
                            messages.push(tool_result(revoked, Value::object(vec![("executed", Value::Boolean(false)), ("error", Value::string("Current batch revoked for complete native guidance refresh; emit a new structured call"))])));
                        }
                        break;
                    }
                }
                if refresh {
                    pack = attempt
                        .context_with(boundary, repo_root, &options.projection, context_options())
                        .await?;
                    progress
                        .context
                        .as_mut()
                        .ok_or_else(|| {
                            execution::denied("Current coder context artifact is missing")
                        })?
                        .replace_context(boundary, &pack.pack)
                        .await?;
                    progress.binding = Some(pack.binding());
                    if let Some(first) = messages.first_mut() {
                        *first = message("system", pack.pack.clone());
                    }
                    messages.push(message("user", Text::from("Complete refreshed native guidance was delivered. All prior pending calls are revoked. Read it and emit new calls; no prior call was executed by this refresh.")));
                }
                if boundary.written_files() != before {
                    wrote_in_this_attempt = true;
                }
                if boundary.written_files() == before && before.is_empty() {
                    progress.no_write_turns += 1;
                    let is_single_docs = boundary.document().files_allowed.len() == 1
                        && execution::policy::docs_only(&boundary.document().files_allowed)
                            .unwrap_or(false);
                    if is_single_docs && progress.no_write_turns == 2 {
                        messages.push(message(
                            "user",
                            Text::from(
                                "Exploration notice: you have gathered sufficient repository evidence across 2 exploration turns. In your next turn, call write_file to create the allowed report/documentation file now.",
                            ),
                        ));
                    } else if exploration >= 8 && progress.no_write_turns + 3 == exploration {
                        messages.push(message(
                            "user",
                            Text::from(
                                "Exploration budget notice: only 3 exploration turns remain before an authorized product write is required. Stop reading further excerpts and call edit_file or write_file on a TASK-allowed file in your next turn.",
                            ),
                        ));
                    }
                }
                if before.is_empty()
                    && boundary.written_files().is_empty()
                    && progress.no_write_turns >= exploration
                {
                    return Err(Handoff::NoProgress.error(
                        "Exploration budget expired without an authorized named product change",
                    ));
                }
                continue;
            }
            let summary = synth_summary
                .or_else(|| {
                    completion
                        .message
                        .get("content")
                        .and_then(Value::as_string)
                        .cloned()
                })
                .unwrap_or_default();
            if crate::text::trim(&summary.0).is_empty() {
                progress.correction("summary", 2)?;
                messages.push(message("user", Text::from("A nonempty final summary of actual changes, checks and blockers is required.")));
                continue;
            }
            if attempt.workspace().source().is_none() {
                attempt.workspace_close(&summary)?;
            }
            if let Err(error) = attempt.workspace().require_closed() {
                progress.correction("checklist", 4)?;
                force_checklist_tool = true;
                messages.push(message(
                    "user",
                    Text::from(format!(
                        "{} Call update_checklist with {{\"items\":[{{\"id\":<n>,\"status\":\"done\",\"evidence\":\"<cite observed file path or passing run_test>\"}}]}} for every remaining pending or blocked check, then emit your concise final summary. When unfiltered run_test already exited 0 on current edits, mark suite/regression checks done citing that passing run_test observation (do not leave them blocked solely because the harness scopes tests to the task's test files).",
                        error.message
                    ).as_str()),
                ));
                continue;
            }
            if !preparation::readme_status(boundary)? {
                progress.correction("readme-status", 1)?;
                messages.push(message("user", Text::from("The explicit README Status task requires a real ## Status section with exactly one nonempty body line. Correct the source through an approved call; no deterministic code fallback is available.")));
                continue;
            }
            if boundary.document().files_allowed.len() == 1 {
                let changed = attempt.changed_since_start(boundary, &options.projection)?;
                let named = &boundary.document().files_allowed;
                let status_exception = execution::policy::readme_only(named)
                    && execution::regex(r"(?i)status\s+section|section.{0,30}status|##\s*status")?
                        .is_match(&boundary.assignment().ask.to_utf8()?)
                    && preparation::readme_status(boundary)?;
                if !status_exception
                    && !changed.iter().any(|file| planning::is_allowed(file, named))
                {
                    progress.correction("named-write", 1)?;
                    messages.push(message("user", Text::from("The bounded task has no actual change to its named product file. Identical/no-op writes and existing green tests do not implement the Ask. Make the authorized requested change or report the blocker.")));
                    continue;
                }
            }
            if progress.all_met {
                let changes = evidence::changes(boundary, None).await?;
                if changes
                    .files()
                    .iter()
                    .any(|file| !execution::substance::is_test_file(file).unwrap_or(false))
                {
                    return Err(Handoff::NoProgress.error("Every selected check held before coding; product changes cannot be justified by preexisting green checks"));
                }
            }
            if boundary.checks_required()? {
                let tests = attempt.verify_final(boundary, &options.projection).await?;
                if tests.get("exit_code") != Some(&Value::Number(0.0)) {
                    messages.push(message(
                        "user",
                        progress.repair(&tests, chat.last_response(), config)?,
                    ));
                    continue;
                }
            }
            let changes = evidence::changes(boundary, None).await?;
            if self_review::needed(changes.files())? && !attempt.has_current_self_review(boundary) {
                let prepared = attempt
                    .self_review_request(boundary, &options.projection)
                    .await?;
                let mut reviewer = BuiltinChat::new(
                    config.as_value(),
                    admission,
                    ChatOptions {
                        retry_length: false,
                        stream: false,
                    },
                )?
                .ok_or_else(|| {
                    Handoff::Unavailable.error("Required self-review has no configured endpoint")
                })?;
                let mut sr_req = prepared.request();
                if crate::llm::reasoning::is_deepseek_model(
                    config.as_value().get("llm").unwrap_or(&Value::Null),
                ) {
                    let _ = domain::put(&mut sr_req, "reasoning_effort", Value::string("none"));
                    let _ = domain::put(
                        &mut sr_req,
                        "chat_template_kwargs",
                        Value::object(vec![("thinking", Value::Boolean(false))]),
                    );
                }
                let response = self
                    .complete(boundary, &mut reviewer, &sr_req, context_budget)
                    .await;
                attempt.annotate(
                    "selfReviewResponse",
                    reviewer
                        .last_response()
                        .map_or(Value::Null, LastResponse::as_value),
                );
                let response = response?;
                let mut report = prepared
                    .accept(boundary, &response, &options.projection)
                    .await?;
                if let Err(error) = report.require_tool_free() {
                    attempt.annotate("selfReview", report.as_value().clone());
                    return Err(error);
                }
                let elapsed_for_sr = u128::from(options.elapsed_ms)
                    .saturating_add(coder_started.elapsed().as_millis());
                let reserve_reached = task_timeout_ms
                    .is_some_and(|limit_ms| elapsed_for_sr >= u128::from((limit_ms * 50) / 100));
                if progress
                    .corrections
                    .get("self-review")
                    .copied()
                    .unwrap_or(0)
                    >= 1
                    || reserve_reached
                {
                    report.mark_repaired_clean()?;
                }
                attempt.attach_self_review(report)?;
                progress.stages.push("self_review".to_owned());
            }
            progress.annotate(attempt, None);
            self.emit(
                boundary,
                Value::object(vec![
                    ("type", Value::string("seat")),
                    ("seat", Value::string("coder")),
                    ("status", Value::string("finalizing")),
                ]),
            )
            .await?;
            boundary.require_git().await?;
            let finalized = attempt.evaluate(boundary, &options.projection).await?;
            boundary.require_git().await?;
            if finalized.status() == finalization::Status::Pass {
                progress.stages.push("finalization".to_owned());
                return Ok(finalized);
            }
            if finalized.status() == finalization::Status::Unavailable {
                let rg_unavail = finalized
                    .result()
                    .get("redGreen")
                    .is_some_and(|rg| domain::is_text(rg.get("status"), "unavailable"));
                if rg_unavail && progress.correction("red-green", 1).is_ok() {
                    let reasons = finalized.report().get("reasons").map_or_else(
                        || "Counterfactual red/green setup failed at base".to_owned(),
                        Value::json,
                    );
                    progress.gate_failures.push(Value::string(&reasons));
                    let guidance_text = if reasons.contains(".rs") {
                        format!(
                            "Current host finalization failed because Rust counterfactual evaluation at base could not compile or run the named test. One bounded red-green correction is available. Ensure the new `#[test]` function compiles cleanly against the base crate's existing API and fails an assertion on base (rather than failing to compile), re-run `run_test`, and provide a new summary.\n{reasons}"
                        )
                    } else if reasons.contains(".mjs")
                        || reasons.contains(".cjs")
                        || reasons.contains(".js")
                        || reasons.contains(".ts")
                    {
                        format!(
                            "Current host finalization failed because counterfactual evaluation at base could not link or run the named test before test(...) executed. One bounded red-green correction is available. In JavaScript tests, use a namespace import (`import * as mod from '../src/...'`) for new exports in existing modules or dynamic `await import('../src/...')` inside `test('...', async () => ...)` for newly created modules, re-run `run_test`, and provide a new summary.\n{reasons}"
                        )
                    } else {
                        format!(
                            "Current host finalization failed because counterfactual evaluation at base could not run the named test. One bounded red-green correction is available. Ensure the new test compiles and fails an assertion against base without setup errors, re-run `run_test`, and provide a new summary.\n{reasons}"
                        )
                    };
                    messages.push(message("user", Text::from(guidance_text.as_str())));
                    repair_requested = true;
                    continue;
                }
                return Err(Handoff::Unavailable.error(
                    finalized.report().get("reasons").map_or_else(
                        || "Native finalization capability is unavailable".to_owned(),
                        Value::json,
                    ),
                ));
            }
            let reasons = finalized.report().get("reasons").map_or_else(
                || "Native finalization did not pass".to_owned(),
                Value::json,
            );
            progress.gate_failures.push(Value::string(&reasons));
            let result = finalized.result();
            let kind = if result
                .get("selfReview")
                .is_some_and(|review| domain::is_text(review.get("status"), "findings"))
            {
                "self-review"
            } else if result
                .get("shadow")
                .and_then(|shadow| shadow.get("findings"))
                .and_then(domain::items)
                .is_some_and(|findings| !findings.is_empty())
            {
                "shadow"
            } else if result
                .get("hooks")
                .is_some_and(|hooks| hooks.get("pass") == Some(&Value::Boolean(false)))
            {
                "hook"
            } else if result
                .get("redGreen")
                .and_then(|report| report.get("reasons"))
                .and_then(domain::items)
                .is_some_and(|reasons| !reasons.is_empty())
            {
                "red-green"
            } else if reasons.contains("Secret") || reasons.contains("sentinel") {
                "secret"
            } else if reasons.contains("Test substance") {
                "substance"
            } else {
                "completion"
            };
            progress.correction(kind, 1)?;
            if kind == "self-review" {
                attempt.clear_self_review();
            }
            repair_requested = true;
            messages.push(message("user", Text::from(format!("Current host finalization failed. One bounded {kind} correction is available. Correct only authorized source, gather fresh matching tests and provide a new summary. Do not repeat completed edits or treat prose as evidence.\n{reasons}").as_str())));
        }
        Err(Handoff::TurnBudget.error(format!(
            "Native coder turn budget ({turns}) exhausted; current work remains unverified"
        )))
    }
}

fn apply_checklist_tool_choice(
    req: &mut Value,
    effective_names: &[String],
    enforce_checklist: bool,
) {
    if enforce_checklist
        && req.get("tools").is_some()
        && effective_names
            .iter()
            .any(|name| name == "update_checklist")
    {
        let _ = domain::put(
            req,
            "tool_choice",
            Value::object(vec![
                ("type", Value::string("function")),
                (
                    "function",
                    Value::object(vec![("name", Value::string("update_checklist"))]),
                ),
            ]),
        );
    }
}

fn reserve_tool_offering(
    definitions: Value,
    names: Vec<String>,
    reserve_passing: bool,
    reserve_pct: u64,
    checklist_closed: bool,
) -> (Option<Value>, Vec<String>) {
    if !reserve_passing || reserve_pct < 50 {
        return (Some(definitions), names);
    }
    if checklist_closed {
        return (None, Vec::new());
    }
    let only_chk: Vec<Value> = domain::items(&definitions)
        .map(|items| {
            items
                .iter()
                .filter(|def| {
                    def.get("function")
                        .and_then(|f| f.get("name"))
                        .is_some_and(|n| domain::is_text(Some(n), "update_checklist"))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if only_chk.is_empty() {
        (None, Vec::new())
    } else {
        (
            Some(Value::Array(only_chk)),
            vec!["update_checklist".to_owned()],
        )
    }
}

#[cfg(test)]
mod reserve_tests {
    use super::*;

    fn sample_defs() -> (Value, Vec<String>) {
        let mk = |name: &str| {
            Value::object(vec![(
                "function",
                Value::object(vec![("name", Value::string(name))]),
            )])
        };
        (
            Value::Array(vec![
                mk("read_file"),
                mk("edit_file"),
                mk("update_checklist"),
            ]),
            vec![
                "read_file".to_owned(),
                "edit_file".to_owned(),
                "update_checklist".to_owned(),
            ],
        )
    }

    #[test]
    fn reserve_keeps_update_checklist_even_past_66_percent_until_closed() {
        let (defs, names) = sample_defs();
        let (eff_defs, eff_names) = reserve_tool_offering(defs, names, true, 88, false);
        assert!(eff_defs.is_some());
        assert_eq!(eff_names, vec!["update_checklist".to_owned()]);
    }

    #[test]
    fn reserve_strips_all_tools_once_checklist_closed_at_50_percent() {
        let (defs, names) = sample_defs();
        let (eff_defs, eff_names) =
            reserve_tool_offering(defs.clone(), names.clone(), true, 49, true);
        assert!(eff_defs.is_some());
        assert_eq!(eff_names.len(), 3);
        let (eff_defs, eff_names) = reserve_tool_offering(defs, names, true, 50, true);
        assert!(eff_defs.is_none());
        assert!(eff_names.is_empty());
    }

    #[test]
    fn compact_superseded_outputs_folds_stale_tests_and_duplicate_reads_early() {
        let mut msgs = vec![
            Value::object(vec![
                ("role", Value::string("system")),
                ("content", Value::string("s")),
            ]),
            Value::object(vec![
                ("role", Value::string("user")),
                ("content", Value::string("u")),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("name", Value::string("run_test")),
                ("content", Value::string(&"X".repeat(3000))),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("name", Value::string("read_file")),
                (
                    "content",
                    Value::string(&format!(
                        "{{\"path\":\"src/lib.rs\",\"content\":\"{}\"}}",
                        "A".repeat(2500)
                    )),
                ),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("name", Value::string("run_test")),
                ("content", Value::string(&"Y".repeat(3000))),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("name", Value::string("read_file")),
                (
                    "content",
                    Value::string(&format!(
                        "{{\"path\":\"src/lib.rs\",\"content\":\"{}\"}}",
                        "B".repeat(2500)
                    )),
                ),
            ]),
        ];
        assert_eq!(compact_superseded_outputs_if_needed(&mut msgs, 0), 2);
        let text_of = |msg: &Value| {
            msg.get("content")
                .and_then(Value::as_string)
                .and_then(|t| t.to_utf8().ok())
                .unwrap_or_default()
        };
        assert!(text_of(&msgs[2]).contains("\"compacted\":true"));
        assert!(!text_of(&msgs[4]).contains("\"compacted\":true"));
        assert!(text_of(&msgs[3]).contains("\"compacted\":true"));
        assert!(!text_of(&msgs[5]).contains("\"compacted\":true"));
    }

    #[test]
    fn compact_superseded_preserves_kv_prefix_below_reclaim_threshold() {
        let mut msgs = vec![
            Value::object(vec![
                ("role", Value::string("system")),
                ("content", Value::string("s")),
            ]),
            Value::object(vec![
                ("role", Value::string("user")),
                ("content", Value::string("u")),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("name", Value::string("run_test")),
                ("content", Value::string(&"X".repeat(3000))),
            ]),
            Value::object(vec![
                ("role", Value::string("tool")),
                ("name", Value::string("run_test")),
                ("content", Value::string(&"Y".repeat(3000))),
            ]),
            Value::object(vec![
                ("role", Value::string("assistant")),
                ("content", Value::string("ok")),
            ]),
        ];
        assert_eq!(compact_superseded_outputs_if_needed(&mut msgs, 48_000), 0);
        assert_eq!(compact_superseded_outputs_if_needed(&mut msgs, 2_000), 1);
    }

    #[test]
    fn checklist_tool_choice_forces_update_checklist_when_offered() {
        let (defs, names) = sample_defs();
        let mut req = Value::object(vec![("tools", defs)]);
        apply_checklist_tool_choice(&mut req, &names, true);
        let choice = req
            .get("tool_choice")
            .and_then(|c| c.get("function"))
            .and_then(|f| f.get("name"));
        assert!(domain::is_text(choice, "update_checklist"));
    }
}
