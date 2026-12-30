use crate::cancel::{CancellationSource, CancellationToken};
use crate::delivery::{Outcome, Status};
use crate::json::Value;
use crate::shell::environment::ensure_delivery_tool_env_for_root;
use crate::shell::observer::ShellLiveObserver;
use crate::shell::permissions::validate_output_path;
use crate::shell::session::Verbosity;
use crate::shell::{
    ShellSession, clean_display, ensure_repo_git_exclude, format_tokens,
    is_protected_agent_edit_path,
};
use crate::state::{files, secure};
use crate::{Error, config, domain, paths};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) struct LocalDelivery {
    pub(super) output: String,
    pub(super) status: Status,
    pub(super) worktree: PathBuf,
    pub(super) applied_files: Vec<String>,
}

impl ShellSession {
    pub(super) async fn execute_local_ask_delivery(&mut self) -> Result<String, Error> {
        let root = self.resolve_target_repo_root("");
        Ok(self.execute_local_ask_delivery_in_root(&root).await?.output)
    }

    pub(super) async fn execute_local_ask_delivery_in_root(
        &mut self,
        root: &Path,
    ) -> Result<LocalDelivery, Error> {
        let mut delivery = self.run_in_worktree(root).await?;
        if delivery.status == Status::Verified {
            let cwd = self.cwd.clone();
            delivery.applied_files = sync_verified_results(
                root,
                &delivery.worktree,
                &cwd,
                &self.cancellation.token(),
                |path| self.authorize_write(path),
                |path| {
                    delivery
                        .output
                        .push_str(&format!("Wrote file: {}\n", path.display()))
                },
            )?;
        }
        Ok(delivery)
    }

    pub(super) async fn run_in_worktree(&mut self, root: &Path) -> Result<LocalDelivery, Error> {
        crate::shell::commands::clear_todos(&mut self.display)?;
        if let Some(reader) = &self.live_reader {
            let mut display = reader
                .display
                .lock()
                .map_err(|_| Error::new("Error", "Cannot update live status"))?;
            crate::shell::commands::clear_todos(&mut display)?;
        }
        let Some(ask_file) = self.last_ask_file.clone() else {
            return Err(Error::new(
                "Error",
                "Plan or supply an Ask before running local delivery.",
            ));
        };
        self.cancellation.token().check()?;
        if !root.join(".git").exists() {
            return Err(Error::new(
                "DeliveryError",
                format!(
                    "Execution blocked: no Git repository at {}. Ask saved at {}.",
                    root.display(),
                    ask_file.display()
                ),
            ));
        }
        self.ensure_reachable_fleet_endpoint(root);
        ensure_repo_git_exclude(root)?;
        let env_with_tools = ensure_delivery_tool_env_for_root(&self.environment, Some(root));
        let loaded = self.load_delivery_config(root, &env_with_tools)?;
        let exe = std::env::current_exe()
            .map_err(|_| Error::new("Error", "Cannot resolve the current native CLI image"))?;
        let (host, approval) =
            crate::host::invocation_host(&env_with_tools, &exe).map_err(|e| {
                Error::new(
                    "DeliveryError",
                    format!(
                        "Execution blocked: {}. Check /doctor, then /run.",
                        e.message
                    ),
                )
            })?;
        let start = crate::start::Options::resolve(
            &loaded.config,
            Some("current"),
            Some(crate::start::Sync::Offline),
        )?;
        let credentials = crate::delivery::native_invocation_credentials(&env_with_tools, &loaded)?;
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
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
        let admission = crate::llm::admission::Admission::default();
        let mut driver = crate::delivery::Driver {
            transport: &mut transport,
            observer: &mut observer,
            credentials: &credentials,
            admission: &admission,
        };
        let mut ownership = crate::delivery::Ownership::default();
        let token = self.cancellation.token();
        let result = driver
            .run_local_with_steering(
                crate::delivery::Options {
                    cwd: root,
                    installation: &self.installation,
                    loaded: &loaded,
                    input: crate::delivery::Input::AskFile(ask_file),
                    host,
                    approval,
                    start,
                    fetch: crate::start::FetchPolicy::Deny,
                    skip_review: false,
                },
                Some(std::sync::Arc::clone(&self.steering_inbox)),
                token,
                &mut ownership,
            )
            .await;
        self.cancellation.token().check()?;
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                domain::put(&mut self.display, "state", Value::string("failed"))?;
                return Err(crate::delivery::safe_invocation_error(
                    &err,
                    &loaded,
                    &credentials,
                )?);
            }
        };
        let mut output = outcome.format();
        if self.verbosity == Verbosity::Verbose {
            output.push_str(&format_efficiency(
                &outcome,
                &ownership.timings().snapshot(),
            ));
        }
        self.last_worktree = Some(outcome.worktree.clone());
        self.last_task = Some(outcome.task.clone());
        let passed = outcome.succeeded();
        let status = match outcome.status() {
            Status::Verified if !passed => Status::Unverified,
            status => status,
        };
        let verdict = outcome
            .reviewer_report
            .as_ref()
            .and_then(|r| r.get("verdict"));
        let review = clean_display(verdict, if passed { "-" } else { "fail" });
        domain::put(
            &mut self.display,
            "state",
            Value::string(if passed { "passed" } else { "failed" }),
        )?;
        domain::put(&mut self.display, "review", Value::string(&review))?;
        Ok(LocalDelivery {
            output,
            status,
            worktree: outcome.worktree,
            applied_files: Vec::new(),
        })
    }

    pub(super) fn load_delivery_config(
        &self,
        root: &Path,
        environment: &Value,
    ) -> Result<config::Loaded, Error> {
        let pinned = self.auto_route_mode == "off";
        let session = self.config.get("llm");
        let mut overrides;
        let mut input = environment;
        if pinned
            && self.fleet_profile_id.is_none()
            && let Some(model) = session
                .and_then(|llm| llm.get("model"))
                .filter(|v| domain::truthy(v))
        {
            overrides = environment.clone();
            domain::put(&mut overrides, "ROSTER_LLM_MODEL", model.clone())?;
            input = &overrides;
        }
        let mut loaded = config::load(&self.installation, root, input)?;
        if let Some(id) = &self.fleet_profile_id {
            let catalog =
                crate::fleet::load_with_env(root, Some(&self.installation), Some(environment))?;
            let profile = crate::fleet::get_profile(&catalog, &Value::string(id))?;
            crate::fleet::check_profile_binding(
                loaded.config.as_value(),
                profile.as_value(),
                environment,
            )?;
            loaded.config = loaded.config.with_profile(profile)?;
        }
        let selected = loaded.config.as_value().get("llm");
        if pinned
            && ["model", "base_url", "api_key_env"].iter().any(|key| {
                selected.and_then(|llm| llm.get(key)) != session.and_then(|llm| llm.get(key))
            })
        {
            return Err(Error::type_error(
                "The pinned model source changed. Inspect /provider and /fleet list before selecting a source again.",
            ));
        }
        Ok(loaded)
    }
}

pub fn apply_verified_worktree_to_repo(
    repo_root: &Path,
    worktree: &Path,
    _issue_num: Option<u64>,
    _title_summary: &str,
) -> Result<Vec<String>, Error> {
    if !repo_root.join(".git").exists()
        || repo_root.join("rust").join("shell.rs").is_file()
        || repo_root == worktree
    {
        return Ok(Vec::new());
    }
    sync_verified_results(
        repo_root,
        worktree,
        repo_root,
        &CancellationSource::default().token(),
        |path| {
            validate_output_path(path)?;
            Ok(path.to_path_buf())
        },
        |_| {},
    )
}

fn sync_verified_results(
    root: &Path,
    worktree: &Path,
    cwd: &Path,
    token: &CancellationToken,
    mut authorize: impl FnMut(&Path) -> Result<PathBuf, Error>,
    mut written: impl FnMut(&Path),
) -> Result<Vec<String>, Error> {
    token.check()?;
    let task = worktree.join("TASK.md");
    paths::ensure_local_path(&task, worktree)?;
    let task = secure::read(&task, 1024 * 1024)?
        .ok_or_else(|| Error::type_error("Missing verified TASK.md."))?;
    let text = std::str::from_utf8(&task.bytes)
        .map_err(|_| Error::type_error("Verified TASK.md must be valid UTF-8."))?;
    let allowed = crate::planning::task::files_allowed(&Value::string(text))?;
    let is_roster = root.join("rust").join("shell.rs").is_file();
    let mut applied = Vec::new();
    let mut copy = |src: &Path, dest: &Path| -> Result<(), Error> {
        let dest = authorize(dest)?;
        token.check()?;
        paths::ensure_local_path(src, worktree)?;
        if paths::file_information(src)?.links != 1 {
            return Err(secure::path_error(src, "must be a single-link file"));
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| secure::io_error("Create output directory", parent, e))?;
        }
        token.check()?;
        fs::copy(src, &dest).map_err(|e| secure::io_error("Copy verified result", &dest, e))?;
        written(&dest);
        Ok(())
    };
    for rel in allowed {
        let src = worktree.join(&rel);
        if rel.contains('*') || is_protected_agent_edit_path(&src) {
            continue;
        }
        paths::ensure_local_path(&src, worktree)?;
        if !src.is_file() {
            continue;
        }
        let dest = root.join(&rel);
        if !is_roster {
            paths::ensure_local_path(&dest, root)?;
            copy(&src, &dest)?;
        }
        let report = src
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("html"))
            || rel.to_ascii_uppercase().contains("REPORT");
        if cwd != root && report {
            if let Some(name) = src.file_name() {
                let local = cwd.join(name);
                if local != dest {
                    copy(&src, &local)?;
                }
            }
        }
        if !is_roster {
            applied.push(rel);
        }
    }
    sync_openshell_settings(root, worktree, token)?;
    token.check()?;
    Ok(applied)
}

fn sync_openshell_settings(
    root: &Path,
    worktree: &Path,
    token: &CancellationToken,
) -> Result<(), Error> {
    let settings = Path::new(".roster").join("openshell");
    for name in ["policy.yml", "provider.yml"] {
        let src = worktree.join(&settings).join(name);
        let Some(snapshot) = secure::read(&src, 1024 * 1024)? else {
            continue;
        };
        let dest = root.join(&settings).join(name);
        paths::ensure_local_path(&dest, root)?;
        token.check()?;
        files::create_private_directories(&root.join(&settings))?;
        files::atomic_write_bytes(&dest, &snapshot.bytes, 1024 * 1024)?;
    }
    Ok(())
}

fn format_efficiency(outcome: &Outcome, timings: &Value) -> String {
    let seconds =
        |value: Option<&Value>| value.and_then(Value::as_number).unwrap_or(0.0) / 1_000_000.0;
    let total = seconds(timings.get("elapsed_us"));
    let (mut prep, mut coder, mut reviewer, mut model) = (0.0, 0.0, 0.0, 0.0);
    if let Some(aggregates) = timings.get("aggregates").and_then(domain::items) {
        for aggregate in aggregates {
            let duration = seconds(aggregate.get("total_us"));
            match clean_display(aggregate.get("label"), "").as_str() {
                "delivery.preparation" => prep = duration,
                "seat.coder.await" => coder = duration,
                "seat.reviewer.await" => reviewer = duration,
                "model.await" => model = duration,
                _ => {}
            }
        }
    }
    let planner = (total - prep - coder - reviewer).max(0.0);
    let counts = outcome.orchestration.counts;
    let continuations = counts.rescopes + counts.perspectives + counts.review_repairs;
    let seat_tokens = |record: &Option<crate::run::RunRecord>| {
        let metrics = record.as_ref().map(|r| r.metrics());
        format!(
            "{}/{}",
            format_tokens(metrics.as_ref().and_then(|m| m.context_used)),
            format_tokens(metrics.as_ref().and_then(|m| m.context_out))
        )
    };
    format!(
        "Efficiency: total={total:.1}s (prep={prep:.1}s, planner={planner:.1}s, coder={coder:.1}s, reviewer={reviewer:.1}s, model={model:.1}s) | tokens in/out: planner={} coder={} reviewer={} | continuations={continuations}\n",
        seat_tokens(&outcome.planner_run),
        seat_tokens(&outcome.coder_run),
        seat_tokens(&outcome.reviewer_run)
    )
}
