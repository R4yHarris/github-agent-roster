use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use crate::board::{
    BoardColumn, DecompositionPlan, SubTask, critical_path_scores, topological_waves,
    validate_decomposition_plan,
};
use crate::json::Value;
use crate::shell::{FleetBenchmarkEntry, ShellSession};
use crate::text::Text;
use crate::{Error, config, domain, fleet, paths};

#[derive(Debug, Clone)]
pub struct DispatchOptions {
    pub plan_path: Option<PathBuf>,
    pub issues: Vec<u64>,
    pub max_parallel: usize,
    pub max_retries: usize,
    pub board_state_path: Option<PathBuf>,
    pub publish: bool,
    pub dry_run: bool,
    pub json: bool,
    pub base: Option<String>,
    pub no_fetch: bool,
    pub skip_review: bool,
    pub integrate_origin: bool,
    pub bench: bool,
}

impl Default for DispatchOptions {
    fn default() -> Self {
        Self {
            plan_path: None,
            issues: Vec::new(),
            max_parallel: 4,
            max_retries: 1,
            board_state_path: None,
            publish: false,
            dry_run: false,
            json: false,
            base: None,
            no_fetch: false,
            skip_review: false,
            integrate_origin: false,
            bench: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveProfile {
    pub id: String,
    pub model: String,
    pub base_url: String,
    pub api_key_env: Option<String>,
    pub hardware: String,
    pub context_max: u64,
    pub concurrency: usize,
    pub is_local: bool,
    pub is_lan: bool,
    pub tok_per_sec_x10: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutcome {
    pub id: String,
    pub title: String,
    pub wave: usize,
    pub profile_id: String,
    pub model: String,
    pub hardware: String,
    pub status: String,
    pub exit_code: i32,
    pub reviewer: String,
    pub started_offset_ms: u64,
    pub finished_offset_ms: u64,
    pub duration_ms: u64,
    pub worktree: Option<String>,
    pub pr_url: Option<String>,
    pub ai_run: Option<String>,
    pub error: Option<String>,
    pub attempts: u8,
    pub failover_used: bool,
    pub board_column: BoardColumn,
    pub board_transitions: Vec<String>,
}

impl TaskOutcome {
    pub fn to_value(&self) -> Value {
        Value::object(vec![
            ("id", Value::string(&self.id)),
            ("title", Value::string(&self.title)),
            ("wave", Value::Number(self.wave as f64)),
            ("profile_id", Value::string(&self.profile_id)),
            ("model", Value::string(&self.model)),
            ("hardware", Value::string(&self.hardware)),
            ("status", Value::string(&self.status)),
            ("exit_code", Value::Number(f64::from(self.exit_code))),
            ("reviewer", Value::string(&self.reviewer)),
            (
                "started_offset_ms",
                Value::Number(self.started_offset_ms as f64),
            ),
            (
                "finished_offset_ms",
                Value::Number(self.finished_offset_ms as f64),
            ),
            ("duration_ms", Value::Number(self.duration_ms as f64)),
            (
                "worktree",
                self.worktree.as_deref().map_or(Value::Null, Value::string),
            ),
            (
                "pr_url",
                self.pr_url.as_deref().map_or(Value::Null, Value::string),
            ),
            (
                "ai_run",
                self.ai_run.as_deref().map_or(Value::Null, Value::string),
            ),
            (
                "error",
                self.error.as_deref().map_or(Value::Null, Value::string),
            ),
            ("attempts", Value::Number(f64::from(self.attempts))),
            ("failover_used", Value::Boolean(self.failover_used)),
            ("board_column", Value::string(self.board_column.as_str())),
            (
                "board_transitions",
                Value::Array(
                    self.board_transitions
                        .iter()
                        .map(|s| Value::string(s))
                        .collect(),
                ),
            ),
        ])
    }
}

#[derive(Debug, Clone)]
pub struct DispatchReport {
    pub epic_title: String,
    pub total: usize,
    pub verified: usize,
    pub failed: usize,
    pub blocked: usize,
    pub sequential_ms: u64,
    pub wall_clock_ms: u64,
    pub healthy_profiles: Vec<String>,
    pub excluded_down_profiles: Vec<String>,
    pub outcomes: Vec<TaskOutcome>,
}

impl DispatchReport {
    pub fn speedup(&self) -> f64 {
        if self.wall_clock_ms == 0 {
            1.0
        } else {
            self.sequential_ms as f64 / self.wall_clock_ms as f64
        }
    }

    pub fn local_zero_cost_count(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| {
                let hw = o.hardware.to_ascii_lowercase();
                let pid = o.profile_id.to_ascii_lowercase();
                hw.contains("rtx")
                    || hw.contains("spark")
                    || hw.contains("local")
                    || hw.contains("lan")
                    || pid.contains("3090")
                    || pid.contains("spark")
            })
            .count()
    }

    pub fn to_value(&self) -> Value {
        let local_zero = self.local_zero_cost_count();
        Value::object(vec![
            ("epic_title", Value::string(&self.epic_title)),
            ("total", Value::Number(self.total as f64)),
            ("verified", Value::Number(self.verified as f64)),
            ("failed", Value::Number(self.failed as f64)),
            ("blocked", Value::Number(self.blocked as f64)),
            ("local_zero_cost_tasks", Value::Number(local_zero as f64)),
            ("sequential_ms", Value::Number(self.sequential_ms as f64)),
            ("wall_clock_ms", Value::Number(self.wall_clock_ms as f64)),
            (
                "speedup",
                Value::Number((self.speedup() * 100.0).round() / 100.0),
            ),
            (
                "healthy_profiles",
                Value::Array(
                    self.healthy_profiles
                        .iter()
                        .map(|s| Value::string(s))
                        .collect(),
                ),
            ),
            (
                "excluded_down_profiles",
                Value::Array(
                    self.excluded_down_profiles
                        .iter()
                        .map(|s| Value::string(s))
                        .collect(),
                ),
            ),
            (
                "outcomes",
                Value::Array(self.outcomes.iter().map(TaskOutcome::to_value).collect()),
            ),
        ])
    }

    pub fn format_text(&self) -> String {
        let mut out = format!(
            "=== Roster 1-to-N Fleet Dispatch: {} ===\n",
            self.epic_title
        );
        out.push_str(&format!(
            "Healthy profiles ({}): {}\n",
            self.healthy_profiles.len(),
            if self.healthy_profiles.is_empty() {
                "none".to_owned()
            } else {
                self.healthy_profiles.join(", ")
            }
        ));
        if !self.excluded_down_profiles.is_empty() {
            out.push_str(&format!(
                "Auto-excluded DOWN profiles: {}\n",
                self.excluded_down_profiles.join(", ")
            ));
        }
        out.push('\n');
        for o in &self.outcomes {
            let fo = if o.failover_used { " [FAILOVER]" } else { "" };
            let pr = o
                .pr_url
                .as_deref()
                .map(|u| format!(" pr={u}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  W{} {:<16} [{} | {} | {}] -> {:<14} board={:<11} rev={:<11} {:>5.1}s{}{}\n",
                o.wave,
                o.id,
                o.profile_id,
                o.model,
                o.hardware,
                o.status,
                o.board_column.as_str(),
                o.reviewer,
                o.duration_ms as f64 / 1000.0,
                fo,
                pr
            ));
        }
        let local_zero = self.local_zero_cost_count();
        let local_pct = if self.total == 0 {
            0.0
        } else {
            (local_zero as f64 * 100.0) / self.total as f64
        };
        out.push_str(&format!(
            "\nSummary: {}/{} verified, {} failed, {} blocked | $0 local/LAN offload: {}/{} ({:.0}%) | seq={:.1}s -> wall={:.1}s ({:.2}x 1-to-N speedup)\n",
            self.verified,
            self.total,
            self.failed,
            self.blocked,
            local_zero,
            self.total,
            local_pct,
            self.sequential_ms as f64 / 1000.0,
            self.wall_clock_ms as f64 / 1000.0,
            self.speedup()
        ));
        out
    }
}

pub fn append_autonomy_ledger(repo_root: &Path, entry: &Value) -> Result<PathBuf, Error> {
    let dir = repo_root.join(".roster");
    crate::state::files::create_private_directories(&dir)?;
    let path = dir.join("autonomy-ledger.jsonl");
    let mut existing = fs::read_to_string(&path).unwrap_or_default();
    existing.push_str(&entry.json());
    existing.push('\n');
    let _ = crate::state::files::atomic_write_file(&path, &Text::from(existing.as_str()))?;
    Ok(path)
}

pub fn select_profiles_for_task(
    healthy: &[LiveProfile],
    difficulty: u8,
    file_count: usize,
) -> Vec<LiveProfile> {
    let needs_large_ctx = difficulty >= 4 || file_count >= 5;
    let min_ctx = if needs_large_ctx { 200_000 } else { 32_768 };
    let mut ranked: Vec<(u8, u64, LiveProfile)> = healthy
        .iter()
        .cloned()
        .map(|p| {
            let meets_ctx = p.context_max >= min_ctx;
            let low_coding_model = p.model.to_ascii_lowercase().contains("nemotron");
            let tier: u8 = if low_coding_model {
                6
            } else if needs_large_ctx {
                if meets_ctx && p.is_lan {
                    0
                } else if meets_ctx && !p.is_local {
                    1
                } else if meets_ctx {
                    2
                } else {
                    4
                }
            } else if meets_ctx && p.is_local {
                0
            } else if meets_ctx && p.is_lan {
                1
            } else if meets_ctx {
                2
            } else {
                4
            };
            (tier, u64::MAX.saturating_sub(p.tok_per_sec_x10), p)
        })
        .collect();
    ranked.sort_by_key(|(tier, inv_tps, p)| (*tier, *inv_tps, p.id.clone()));
    ranked.into_iter().map(|(_, _, p)| p).collect()
}

pub fn verify_publish_preconditions(
    worktree: &Path,
    environment: &Value,
    skip_review: bool,
) -> Result<PathBuf, Error> {
    if !skip_review {
        let review_path = worktree.join("REVIEW.md");
        let review_txt = fs::read_to_string(&review_path).map_err(|_| {
            Error::new(
                "PublishGateError",
                "Publication refused: REVIEW.md is missing; passing review is required",
            )
            .coded("ROSTER_REVIEW_REQUIRED")
        })?;
        if !review_txt.contains("Verdict: pass") {
            return Err(Error::new(
                "PublishGateError",
                "Publication refused: REVIEW.md does not record 'Verdict: pass'",
            )
            .coded("ROSTER_REVIEW_REQUIRED"));
        }
    }
    let app_id = config::environment_value(environment, "GITHUB_APP_ID")?
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.trim().is_empty());
    let key_path = config::environment_value(environment, "GITHUB_APP_PRIVATE_KEY_PATH")?
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.trim().is_empty());
    match (app_id, key_path) {
        (Some(_), None) => {
            return Err(Error::new(
                "AuthError",
                "GITHUB_APP_ID is set without GITHUB_APP_PRIVATE_KEY_PATH; refusing human git fallback",
            )
            .coded("ROSTER_APP_AUTH_INCOMPLETE"));
        }
        (None, _) => {
            return Err(Error::new(
                "AuthError",
                "GITHUB_APP_ID and GITHUB_APP_PRIVATE_KEY_PATH are required for App-authenticated PR publication",
            )
            .coded("ROSTER_APP_AUTH_INCOMPLETE"));
        }
        (Some(_), Some(kp)) if !Path::new(&kp).is_file() => {
            return Err(Error::new(
                "AuthError",
                format!("GITHUB_APP_PRIVATE_KEY_PATH does not exist: {kp}"),
            )
            .coded("ROSTER_APP_AUTH_INCOMPLETE"));
        }
        (Some(_), Some(_)) => {}
    }
    let contracts_dir = paths::resolve_contracts_path(worktree, worktree, None)?;
    let script = contracts_dir.join("scripts").join("agent-pr.mjs");
    if !script.is_file() {
        return Err(Error::new(
            "Error",
            format!("Contracts publisher script missing at {}", script.display()),
        ));
    }
    Ok(script)
}

pub async fn publish_verified_worktree(
    worktree: &Path,
    subject: &str,
    model: &str,
    environment: &Value,
    skip_review: bool,
) -> Result<String, Error> {
    let script = verify_publish_preconditions(worktree, environment, skip_review)?;
    let out = tokio::process::Command::new("node")
        .arg(&script)
        .arg("--message")
        .arg(subject)
        .arg("--model")
        .arg(model)
        .current_dir(worktree)
        .output()
        .await
        .map_err(|e| Error::new("Error", format!("Failed to invoke agent-pr.mjs: {e}")))?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if !out.status.success() {
        return Err(Error::new(
            "PublishError",
            format!("agent-pr.mjs failed: {}", combined.trim()),
        ));
    }
    let pr_url = combined
        .split_whitespace()
        .find(|tok| tok.starts_with("https://github.com/") && tok.contains("/pull/"))
        .map(str::to_owned)
        .unwrap_or_else(|| "published".to_owned());
    Ok(pr_url)
}

fn load_benchmarks_for_root(
    root: &Path,
    environment: Option<&Value>,
) -> BTreeMap<String, FleetBenchmarkEntry> {
    let repo_path = root.join(".roster").join("fleet-benchmarks.json");
    let path = if repo_path.is_file() {
        repo_path
    } else if let Ok(Some(machine)) = config::machine_config_root(environment) {
        machine.join(".roster").join("fleet-benchmarks.json")
    } else {
        repo_path
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    let Ok(val) = crate::json::parse(&Text::from(raw.as_str())) else {
        return BTreeMap::new();
    };
    let Some(items) = domain::items(&val) else {
        return BTreeMap::new();
    };
    let mut map = BTreeMap::new();
    for item in items {
        let Some(id) = item
            .get("profile_id")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        else {
            continue;
        };
        let model = item
            .get("model")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let status = item
            .get("status")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "UP".to_owned());
        let tps = item
            .get("tok_per_sec")
            .and_then(Value::as_number)
            .unwrap_or(0.0);
        let lat = domain::safe_integer(item.get("latency_ms")).unwrap_or(0);
        let ctok = domain::safe_integer(item.get("completion_tokens")).unwrap_or(0);
        map.insert(
            id.clone(),
            FleetBenchmarkEntry {
                profile_id: id,
                model,
                latency_ms: lat,
                completion_tokens: ctok,
                tok_per_sec: tps,
                status,
            },
        );
    }
    map
}

pub async fn probe_live_fleet(
    root: &Path,
    installation: &Path,
    environment: &Value,
) -> Result<(Vec<LiveProfile>, Vec<String>), Error> {
    let fl = fleet::load_with_env(root, Some(installation), Some(environment))?;
    let benchmarks = load_benchmarks_for_root(root, Some(environment));
    let mut healthy = Vec::new();
    let mut excluded = Vec::new();
    for p in fl.profiles() {
        let v = p.as_value();
        let id = v
            .get("id")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let model = v
            .get("model")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let base_url = v
            .get("base_url")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_default();
        let api_key_env = v
            .get("api_key_env")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.trim().is_empty());
        let hardware = v
            .get("hardware")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "unspecified".to_owned());
        let context_max = domain::safe_integer(v.get("context_max")).unwrap_or(65_536);
        let concurrency = domain::safe_integer(v.get("concurrency"))
            .unwrap_or(1)
            .clamp(1, 8) as usize;
        let status = ShellSession::probe_endpoint_models(&base_url).await;
        if !status.starts_with("UP") {
            excluded.push(format!("{id} ({status})"));
            continue;
        }
        let is_local = base_url.contains("127.0.0.1") || base_url.contains("localhost");
        let is_lan = base_url.contains("192.168.") || base_url.contains("10.");
        let tps = benchmarks
            .get(&id)
            .filter(|b| b.tok_per_sec > 0.1)
            .map_or(if context_max >= 200_000 { 50.0 } else { 40.0 }, |b| {
                b.tok_per_sec
            });
        healthy.push(LiveProfile {
            id,
            model,
            base_url,
            api_key_env,
            hardware,
            context_max,
            concurrency,
            is_local,
            is_lan,
            tok_per_sec_x10: (tps * 10.0).round() as u64,
        });
    }
    Ok((healthy, excluded))
}

fn write_dispatch_ask_file(
    root: &Path,
    task: &SubTask,
    epic_issue: Option<u64>,
) -> Result<PathBuf, Error> {
    let roster_dir = root.join(".roster");
    crate::state::files::create_private_directories(&roster_dir)?;
    let asks_dir = roster_dir.join("asks");
    crate::state::files::create_private_directories(&asks_dir)?;
    let path = asks_dir.join(format!("dispatch-{}.md", task.id));
    let mut body = format!("# {}\n\n{}\n\n", task.title, task.ask);
    if let Some(epic) = epic_issue {
        body.push_str(&format!("Parent #{epic} remains open.\n\n"));
    }
    if !task.files_allowed.is_empty() {
        body.push_str("## Files allowed\n\n");
        for f in &task.files_allowed {
            body.push_str(&format!("- `{f}`\n"));
        }
        body.push('\n');
    }
    if !task.acceptance_checks.is_empty() {
        body.push_str("## Acceptance checks\n\n");
        for (i, chk) in task.acceptance_checks.iter().enumerate() {
            body.push_str(&format!("{}. {chk}\n", i + 1));
        }
        body.push('\n');
    }
    fs::write(&path, body).map_err(|e| {
        Error::new(
            "Error",
            format!("Cannot write dispatch ask {}: {e}", path.display()),
        )
    })?;
    Ok(path)
}

fn parse_stdout_field(output: &str, prefix: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.trim()
            .strip_prefix(prefix)
            .map(|rest| rest.trim().to_owned())
            .filter(|s| !s.is_empty())
    })
}

async fn integrate_verified_worktree_into_origin(
    repo_root: &Path,
    worktree: &Path,
    task_id: &str,
) -> Result<(), Error> {
    let diff = tokio::process::Command::new("git")
        .args([
            "-C",
            &worktree.display().to_string(),
            "status",
            "--porcelain",
        ])
        .output()
        .await
        .map_err(|e| Error::new("Error", format!("git status failed: {e}")))?;
    if String::from_utf8_lossy(&diff.stdout).trim().is_empty() {
        return Ok(());
    }
    let stage = tokio::process::Command::new("git")
        .args(["-C", &worktree.display().to_string(), "add", "-A"])
        .output()
        .await
        .map_err(|e| Error::new("Error", format!("git add failed: {e}")))?;
    if !stage.status.success() {
        return Err(Error::new("Error", "git add in verified worktree failed"));
    }
    for artifact in [
        "RECIPE.yml",
        "TASK.md",
        "ESTIMATE.md",
        "CONTEXT.md",
        "RESULT.md",
        "REVIEW.md",
    ] {
        let _ = tokio::process::Command::new("git")
            .args([
                "-C",
                &worktree.display().to_string(),
                "reset",
                "HEAD",
                "--",
                artifact,
            ])
            .output()
            .await;
    }
    let _ = tokio::process::Command::new("git")
        .args([
            "-C",
            &worktree.display().to_string(),
            "reset",
            "HEAD",
            "--",
            ".roster",
        ])
        .output()
        .await;
    let msg = format!("feat({task_id}): verified multi-agent wave delivery");
    let commit = tokio::process::Command::new("git")
        .args([
            "-C",
            &worktree.display().to_string(),
            "-c",
            "user.name=roster-sandbox-bot",
            "-c",
            "user.email=roster-sandbox@example.invalid",
            "commit",
            "-m",
            &msg,
        ])
        .output()
        .await
        .map_err(|e| Error::new("Error", format!("git commit failed: {e}")))?;
    if !commit.status.success() {
        return Ok(());
    }
    let sha_out = tokio::process::Command::new("git")
        .args(["-C", &worktree.display().to_string(), "rev-parse", "HEAD"])
        .output()
        .await
        .map_err(|e| Error::new("Error", format!("git rev-parse failed: {e}")))?;
    let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();
    let cp = tokio::process::Command::new("git")
        .args(["-C", &repo_root.display().to_string(), "cherry-pick", &sha])
        .output()
        .await
        .map_err(|e| Error::new("Error", format!("git cherry-pick failed: {e}")))?;
    if !cp.status.success() {
        let _ = tokio::process::Command::new("git")
            .args([
                "-C",
                &repo_root.display().to_string(),
                "cherry-pick",
                "--abort",
            ])
            .output()
            .await;
        return Err(Error::new(
            "Error",
            format!(
                "Failed to integrate verified task {task_id} into local repo: {}",
                String::from_utf8_lossy(&cp.stderr).trim()
            ),
        ));
    }
    let _ = tokio::process::Command::new("git")
        .args([
            "-C",
            &repo_root.display().to_string(),
            "push",
            "origin",
            "HEAD",
        ])
        .output()
        .await;
    Ok(())
}

pub fn reclaim_stale_prepare_lock(repo_root: &Path) -> bool {
    let lock_path = repo_root
        .join(".git")
        .join("roster-local")
        .join("prepare.lock");
    let Ok(meta) = fs::symlink_metadata(&lock_path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&lock_path) else {
        return false;
    };
    let Ok(val) = crate::json::parse(&Text::from(raw.as_str())) else {
        return false;
    };
    let Some(pid) = domain::safe_integer(val.get("pid")).filter(|p| *p > 0) else {
        return false;
    };
    match crate::state::locks::probe_pid(pid) {
        Ok(crate::state::locks::Liveness::Dead) => fs::remove_file(&lock_path).is_ok(),
        _ => false,
    }
}

pub async fn run_dispatch(
    repo_root: &Path,
    installation: &Path,
    environment: &Value,
    plan: &DecompositionPlan,
    options: &DispatchOptions,
) -> Result<DispatchReport, Error> {
    validate_decomposition_plan(plan)?;
    let _ = reclaim_stale_prepare_lock(repo_root);
    let waves = topological_waves(plan)?;
    let wave_of: BTreeMap<String, usize> = waves
        .iter()
        .enumerate()
        .flat_map(|(w, ids)| ids.iter().map(move |id| (id.clone(), w + 1)))
        .collect();
    let cp_scores = critical_path_scores(plan);
    let (healthy, excluded_down) = probe_live_fleet(repo_root, installation, environment).await?;
    if healthy.is_empty() && !options.dry_run {
        return Err(Error::new(
            "FleetUnavailable",
            format!(
                "No healthy fleet endpoints available (excluded: {})",
                excluded_down.join(", ")
            ),
        ));
    }
    let healthy_names: Vec<String> = healthy.iter().map(|p| p.id.clone()).collect();
    let semaphores: Arc<BTreeMap<String, Arc<Semaphore>>> = Arc::new(
        healthy
            .iter()
            .map(|p| (p.id.clone(), Arc::new(Semaphore::new(p.concurrency))))
            .collect(),
    );
    let global_sem = Arc::new(Semaphore::new(options.max_parallel.clamp(1, 16)));
    let integration_lock = Arc::new(tokio::sync::Mutex::new(()));
    let task_map: BTreeMap<String, SubTask> = plan
        .tasks
        .iter()
        .map(|t| (t.id.clone(), t.clone()))
        .collect();
    let exe = std::env::current_exe().map_err(|e| {
        Error::new(
            "Error",
            format!("Cannot resolve current roster binary: {e}"),
        )
    })?;

    let wall_start = Instant::now();
    let mut outcomes = Vec::new();
    let mut verified_ids = BTreeSet::new();
    let mut failed_ids = BTreeSet::new();
    let mut pending: BTreeSet<String> = plan.tasks.iter().map(|t| t.id.clone()).collect();
    let mut join_set = tokio::task::JoinSet::new();
    let mut launch_seq = 0_u64;

    loop {
        let mut progressed = true;
        while progressed {
            progressed = false;
            let blocked_now: Vec<(String, String)> = pending
                .iter()
                .filter_map(|id| {
                    let task = task_map.get(id)?;
                    let bad = task
                        .depends_on
                        .iter()
                        .find(|dep| failed_ids.contains(*dep))?;
                    Some((id.clone(), bad.clone()))
                })
                .collect();
            for (id, dep) in blocked_now {
                pending.remove(&id);
                failed_ids.insert(id.clone());
                progressed = true;
                if let Some(task) = task_map.get(&id) {
                    outcomes.push(TaskOutcome {
                        id: task.id.clone(),
                        title: task.title.clone(),
                        wave: wave_of.get(&id).copied().unwrap_or(1),
                        profile_id: "-".to_owned(),
                        model: "-".to_owned(),
                        hardware: "-".to_owned(),
                        status: "blocked_by_dep".to_owned(),
                        exit_code: -1,
                        reviewer: "skipped".to_owned(),
                        started_offset_ms: 0,
                        finished_offset_ms: 0,
                        duration_ms: 0,
                        worktree: None,
                        pr_url: None,
                        ai_run: None,
                        error: Some(format!(
                            "Blocked because prerequisite '{dep}' did not verify"
                        )),
                        attempts: 0,
                        failover_used: false,
                        board_column: BoardColumn::Blocked,
                        board_transitions: vec![format!(
                            "0.0s: Blocked (prerequisite '{dep}' failed)"
                        )],
                    });
                }
            }
        }

        let mut ready_now: Vec<String> = pending
            .iter()
            .filter(|id| {
                task_map
                    .get(*id)
                    .is_some_and(|t| t.depends_on.iter().all(|dep| verified_ids.contains(dep)))
            })
            .cloned()
            .collect();
        ready_now.sort_by(|a, b| {
            let sa = cp_scores.get(a).copied().unwrap_or(0);
            let sb = cp_scores.get(b).copied().unwrap_or(0);
            sb.cmp(&sa).then_with(|| a.cmp(b))
        });

        for task_id in ready_now {
            pending.remove(&task_id);
            let task = task_map
                .get(&task_id)
                .cloned()
                .ok_or_else(|| Error::type_error("Missing task in DAG"))?;
            let wave_num = wave_of.get(&task_id).copied().unwrap_or(1);
            let candidates =
                select_profiles_for_task(&healthy, task.difficulty, task.files_allowed.len());
            if options.dry_run {
                let picked = candidates.first().cloned().unwrap_or(LiveProfile {
                    id: "none".to_owned(),
                    model: "-".to_owned(),
                    base_url: String::new(),
                    api_key_env: None,
                    hardware: "-".to_owned(),
                    context_max: 0,
                    concurrency: 1,
                    is_local: false,
                    is_lan: false,
                    tok_per_sec_x10: 0,
                });
                verified_ids.insert(task.id.clone());
                outcomes.push(TaskOutcome {
                    id: task.id,
                    title: task.title,
                    wave: wave_num,
                    profile_id: picked.id,
                    model: picked.model,
                    hardware: picked.hardware,
                    status: "dry_run".to_owned(),
                    exit_code: 0,
                    reviewer: "dry_run".to_owned(),
                    started_offset_ms: 0,
                    finished_offset_ms: 0,
                    duration_ms: 0,
                    worktree: None,
                    pr_url: None,
                    ai_run: None,
                    error: None,
                    attempts: 0,
                    failover_used: false,
                    board_column: BoardColumn::Ready,
                    board_transitions: vec!["0.0s: Ready (dry-run)".to_owned()],
                });
                continue;
            }

            let slot_offset = (launch_seq % 4) as usize;
            launch_seq += 1;

            let repo_root = repo_root.to_path_buf();
            let exe = exe.clone();
            let sems = Arc::clone(&semaphores);
            let gsem = Arc::clone(&global_sem);
            let ilock = Arc::clone(&integration_lock);
            let env_val = environment.clone();
            let opts = options.clone();
            let epic_issue = plan.epic_issue;

            join_set.spawn(async move {
                if slot_offset > 0 {
                    tokio::time::sleep(Duration::from_millis((slot_offset as u64) * 1200)).await;
                }
                let _global_permit = gsem
                    .acquire()
                    .await
                    .map_err(|_| Error::new("Error", "Global dispatcher semaphore closed"))?;
                let ask_path = write_dispatch_ask_file(&repo_root, &task, epic_issue)?;
                let mut failover_used = false;
                let mut last_outcome: Option<TaskOutcome> = None;
                let mut tried_profiles = BTreeSet::new();
                let mut transitions = Vec::new();
                if !task.depends_on.is_empty() {
                    transitions.push("0.0s: Blocked".to_owned());
                }
                transitions.push(format!(
                    "{:.1}s: Ready (unblocked)",
                    wall_start.elapsed().as_secs_f64()
                ));
                let max_attempts = opts.max_retries.min(3) + 1;
                let mut attempts_run = 0_u8;

                for attempt_idx in 0..max_attempts {
                    if attempt_idx > 0 {
                        failover_used = true;
                    }
                    let mut picked: Option<(LiveProfile, tokio::sync::OwnedSemaphorePermit)> = None;
                    for cand in &candidates {
                        if tried_profiles.contains(&cand.id) {
                            continue;
                        }
                        if let Some(psem) = sems.get(&cand.id)
                            && let Ok(permit) = Arc::clone(psem).try_acquire_owned()
                        {
                            picked = Some((cand.clone(), permit));
                            break;
                        }
                    }
                    if picked.is_none() {
                        for cand in &candidates {
                            if tried_profiles.contains(&cand.id) {
                                continue;
                            }
                            if let Some(psem) = sems.get(&cand.id) {
                                let permit = Arc::clone(psem)
                                    .acquire_owned()
                                    .await
                                    .map_err(|_| Error::new("Error", "Profile semaphore closed"))?;
                                picked = Some((cand.clone(), permit));
                                break;
                            }
                        }
                    }
                    if picked.is_none()
                        && let Some(cand) = candidates.first()
                        && let Some(psem) = sems.get(&cand.id)
                    {
                        let permit = Arc::clone(psem)
                            .acquire_owned()
                            .await
                            .map_err(|_| Error::new("Error", "Profile semaphore closed"))?;
                        picked = Some((cand.clone(), permit));
                    }
                    let Some((prof, _prof_permit)) = picked else {
                        break;
                    };
                    attempts_run = attempts_run.saturating_add(1);
                    tried_profiles.insert(prof.id.clone());
                    let started_offset_ms = wall_start.elapsed().as_millis() as u64;
                    transitions.push(format!(
                        "{:.1}s: In Progress (attempt {} on {} [{}])",
                        started_offset_ms as f64 / 1000.0,
                        attempts_run,
                        prof.id,
                        prof.model
                    ));
                    let started = Instant::now();
                    let mut exit_code = 1_i32;
                    let mut combined = String::new();
                    for prep_try in 0..6 {
                        let _ = reclaim_stale_prepare_lock(&repo_root);
                        let mut cmd = tokio::process::Command::new(&exe);
                        cmd.current_dir(&repo_root);
                        if let Some(issue_num) = task.issue_number {
                            cmd.args([
                                "run",
                                "--issue",
                                &issue_num.to_string(),
                                "--runtime",
                                "builtin",
                            ]);
                        } else {
                            cmd.args([
                                "run",
                                "--ask-file",
                                &ask_path.display().to_string(),
                                "--runtime",
                                "builtin",
                            ]);
                        }
                        if let Some(ref b) = opts.base {
                            cmd.args(["--base", b]);
                        }
                        if opts.no_fetch {
                            cmd.arg("--no-fetch");
                        }
                        if opts.skip_review {
                            cmd.arg("--skip-review");
                        }
                        cmd.env("ROSTER_LLM_BASE_URL", &prof.base_url);
                        cmd.env("ROSTER_LLM_MODEL", &prof.model);
                        cmd.env("ROSTER_LLM_CONTEXT_MAX", prof.context_max.to_string());
                        if let Some(ref ake) = prof.api_key_env {
                            cmd.env("ROSTER_LLM_API_KEY_ENV", ake);
                        } else {
                            cmd.env_remove("ROSTER_LLM_API_KEY_ENV");
                        }
                        let res =
                            tokio::time::timeout(Duration::from_secs(660), cmd.output()).await;
                        let (rc, out_txt) = match res {
                            Ok(Ok(out)) => (
                                out.status.code().unwrap_or(1),
                                format!(
                                    "{}\n{}",
                                    String::from_utf8_lossy(&out.stdout),
                                    String::from_utf8_lossy(&out.stderr)
                                ),
                            ),
                            Ok(Err(e)) => (1, format!("Failed to spawn roster worker: {e}")),
                            Err(_) => (124, "Worker timed out after 660s".to_owned()),
                        };
                        exit_code = rc;
                        combined = out_txt;
                        if rc != 0 && combined.contains("lock \"prepare\" is held") && prep_try < 5
                        {
                            tokio::time::sleep(Duration::from_millis(750 * (prep_try as u64 + 1)))
                                .await;
                            continue;
                        }
                        break;
                    }
                    let duration_ms = started.elapsed().as_millis() as u64;
                    let finished_offset_ms = wall_start.elapsed().as_millis() as u64;
                    let worktree = parse_stdout_field(&combined, "Worktree:");
                    let mut reviewer = "unavailable".to_owned();
                    let mut ai_run = None;
                    if let Some(ref wt) = worktree {
                        let rev_p = Path::new(wt).join("REVIEW.md");
                        if let Ok(rt) = fs::read_to_string(&rev_p) {
                            if let Some(v) = parse_stdout_field(&rt, "Verdict:") {
                                reviewer = v;
                            }
                        }
                        let res_p = Path::new(wt).join("RESULT.md");
                        if let Ok(rst) = fs::read_to_string(&res_p) {
                            ai_run = parse_stdout_field(&rst, "AI-Run:");
                        }
                    }
                    let verified = exit_code == 0 && (reviewer == "pass" || opts.skip_review);
                    let mut pr_url = None;
                    let mut err_msg = if verified {
                        None
                    } else {
                        combined
                            .lines()
                            .rev()
                            .find(|l| !l.trim().is_empty())
                            .map(|l| l.trim().chars().take(240).collect::<String>())
                    };
                    if verified
                        && opts.integrate_origin
                        && let Some(ref wt) = worktree
                    {
                        let _guard = ilock.lock().await;
                        if let Err(e) = integrate_verified_worktree_into_origin(
                            &repo_root,
                            Path::new(wt),
                            &task.id,
                        )
                        .await
                        {
                            err_msg = Some(e.message);
                        }
                    }
                    if verified
                        && opts.publish
                        && let Some(ref wt) = worktree
                    {
                        match publish_verified_worktree(
                            Path::new(wt),
                            &format!("feat({}): {}", task.id, task.title),
                            &prof.model,
                            &env_val,
                            opts.skip_review,
                        )
                        .await
                        {
                            Ok(url) => pr_url = Some(url),
                            Err(e) => err_msg = Some(e.message),
                        }
                    }
                    let final_col = if verified {
                        if opts.publish || opts.integrate_origin {
                            BoardColumn::InReview
                        } else {
                            BoardColumn::Done
                        }
                    } else {
                        BoardColumn::InProgress
                    };
                    transitions.push(format!(
                        "{:.1}s: {} ({})",
                        finished_offset_ms as f64 / 1000.0,
                        final_col.as_str(),
                        if verified {
                            "verified".to_owned()
                        } else {
                            format!("attempt {attempts_run} failed, reviewer={reviewer}")
                        }
                    ));
                    let outcome = TaskOutcome {
                        id: task.id.clone(),
                        title: task.title.clone(),
                        wave: wave_num,
                        profile_id: prof.id.clone(),
                        model: prof.model.clone(),
                        hardware: prof.hardware.clone(),
                        status: if verified {
                            "verified".to_owned()
                        } else {
                            "failed".to_owned()
                        },
                        exit_code,
                        reviewer,
                        started_offset_ms,
                        finished_offset_ms,
                        duration_ms,
                        worktree,
                        pr_url,
                        ai_run,
                        error: err_msg,
                        attempts: attempts_run,
                        failover_used,
                        board_column: final_col,
                        board_transitions: transitions.clone(),
                    };
                    last_outcome = Some(outcome.clone());
                    if verified {
                        break;
                    }
                }
                last_outcome.ok_or_else(|| Error::new("Error", "No candidate fleet profile ran"))
            });
        }
        if join_set.is_empty() {
            if pending.is_empty() {
                break;
            }
            if options.dry_run {
                continue;
            }
            break;
        }
        if let Some(joined) = join_set.join_next().await {
            let outcome =
                joined.map_err(|e| Error::new("Error", format!("Worker task panicked: {e}")))??;
            if outcome.status == "verified" {
                verified_ids.insert(outcome.id.clone());
            } else {
                failed_ids.insert(outcome.id.clone());
            }
            outcomes.push(outcome);
        }
    }

    outcomes.sort_by_key(|o| (o.wave, o.started_offset_ms, o.id.clone()));
    let sequential_ms: u64 = outcomes.iter().map(|o| o.duration_ms).sum();
    let wall_clock_ms = wall_start.elapsed().as_millis() as u64;
    let verified = outcomes.iter().filter(|o| o.status == "verified").count();
    let blocked = outcomes
        .iter()
        .filter(|o| o.status == "blocked_by_dep")
        .count();
    let failed = outcomes.iter().filter(|o| o.status == "failed").count();

    let report = DispatchReport {
        epic_title: plan.epic_title.clone(),
        total: plan.tasks.len(),
        verified,
        failed,
        blocked,
        sequential_ms,
        wall_clock_ms,
        healthy_profiles: healthy_names,
        excluded_down_profiles: excluded_down,
        outcomes,
    };
    if let Some(ref board_path) = options.board_state_path {
        if let Some(parent) = board_path.parent() {
            let _ = crate::state::files::create_private_directories(parent);
        }
        let _ = crate::state::files::atomic_write_file(
            board_path,
            &Text::from(format!("{}\n", report.to_value().pretty()).as_str()),
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profiles() -> Vec<LiveProfile> {
        vec![
            LiveProfile {
                id: "rtx-3090-qwen4".to_owned(),
                model: "qwen4-35b-a3b".to_owned(),
                base_url: "http://127.0.0.1:8080/v1".to_owned(),
                api_key_env: None,
                hardware: "rtx-3090-24gb".to_owned(),
                context_max: 65_536,
                concurrency: 1,
                is_local: true,
                is_lan: false,
                tok_per_sec_x10: 417,
            },
            LiveProfile {
                id: "openrouter-dsv41".to_owned(),
                model: "deepseek/deepseek-v4.1-flash-1017".to_owned(),
                base_url: "https://openrouter.ai/api/v1".to_owned(),
                api_key_env: Some("OPENROUTER_API_KEY".to_owned()),
                hardware: "openrouter-zdr".to_owned(),
                context_max: 1_048_576,
                concurrency: 2,
                is_local: false,
                is_lan: false,
                tok_per_sec_x10: 526,
            },
            LiveProfile {
                id: "openrouter-nemotron".to_owned(),
                model: "nvidia/nemotron-3.5-lightning".to_owned(),
                base_url: "https://openrouter.ai/api/v1".to_owned(),
                api_key_env: Some("OPENROUTER_API_KEY".to_owned()),
                hardware: "openrouter-zdr".to_owned(),
                context_max: 1_048_576,
                concurrency: 2,
                is_local: false,
                is_lan: false,
                tok_per_sec_x10: 805,
            },
        ]
    }

    #[test]
    fn routes_compact_tasks_to_local_gpu_and_hard_tasks_to_high_context_proven_tier() {
        let profiles = sample_profiles();
        let compact = select_profiles_for_task(&profiles, 2, 2);
        assert_eq!(compact[0].id, "rtx-3090-qwen4");
        assert_eq!(compact[1].id, "openrouter-dsv41");

        let hard = select_profiles_for_task(&profiles, 5, 7);
        assert_eq!(hard[0].id, "openrouter-dsv41");
        assert_eq!(hard[2].id, "openrouter-nemotron");
    }

    #[test]
    fn publish_preconditions_refuse_missing_review_and_incomplete_app_auth() -> Result<(), Error> {
        let dir = std::env::temp_dir().join(format!("roster-pub-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| Error::new("Error", e.to_string()))?;

        let env_incomplete = Value::object(vec![("GITHUB_APP_ID", Value::string("12345"))]);
        let err_rev = verify_publish_preconditions(&dir, &env_incomplete, false);
        assert!(err_rev.is_err());

        fs::write(dir.join("REVIEW.md"), "# Review\n\nVerdict: pass\n")
            .map_err(|e| Error::new("Error", e.to_string()))?;
        let err_auth = verify_publish_preconditions(&dir, &env_incomplete, false);
        assert!(err_auth.is_err());
        if let Err(e) = err_auth {
            assert_eq!(e.code, Some("ROSTER_APP_AUTH_INCOMPLETE"));
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
