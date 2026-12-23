use crate::json::Value;
use crate::shell::clean_display;
use crate::text::{Text, trim};
use crate::{Error, MAX_SAFE_INTEGER, config, domain, paths, settings};
use std::fs;
use std::io::Write;
use std::path::Path;

pub fn check_app_identity(cwd: &Path, env: Option<&Value>) -> Result<Value, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let present = |key: &str| -> Option<String> {
        env_val
            .get(key)
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !trim(&Text::from(s.as_str()).0).is_empty())
    };
    let app_id = present("GITHUB_APP_ID");
    let key_path = present("GITHUB_APP_PRIVATE_KEY_PATH");
    let env_present = app_id.is_some() && key_path.is_some();
    let mut key_file_exists = false;
    let mut key_warning: Option<&'static str> = None;
    if let Some(key_path) = key_path {
        let resolved = paths::resolve(cwd, Path::new(&key_path))?;
        match fs::metadata(&resolved) {
            Ok(entry) => {
                key_file_exists = entry.is_file();
                if !key_file_exists {
                    key_warning = Some("App private-key path is not a regular file.");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                key_warning = Some("App private-key file is missing.");
            }
            Err(_) => {
                key_warning = Some(
                    "App private-key file could not be checked; inspect local file permissions.",
                );
            }
        }
    }
    let mut result = Value::object(vec![
        ("envPresent", Value::Boolean(env_present)),
        ("keyFileExists", Value::Boolean(key_file_exists)),
    ]);
    if let Some(warning) = key_warning {
        domain::put(&mut result, "keyWarning", Value::string(warning))?;
    }
    Ok(result)
}

pub fn format_app_identity(result: &Value) -> Result<String, Error> {
    let Some(Value::Boolean(env_present)) = result.get("envPresent") else {
        return Err(Error::type_error(
            "Expected App environment and key-file presence checks",
        ));
    };
    let Some(Value::Boolean(_)) = result.get("keyFileExists") else {
        return Err(Error::type_error(
            "Expected App environment and key-file presence checks",
        ));
    };
    let mut text = if *env_present {
        "App env present\n".to_owned()
    } else {
        "App env missing\nWindows User environment (restart the shell after setx):\n  setx GITHUB_APP_ID \"<app-id>\"\n  setx GITHUB_APP_PRIVATE_KEY_PATH \"<absolute-path-to-existing-pem>\"\nUnix shell environment:\n  export GITHUB_APP_ID=\"<app-id>\"\n  export GITHUB_APP_PRIVATE_KEY_PATH=\"<absolute-path-to-existing-pem>\"\n".to_owned()
    };
    if let Some(warning) = result
        .get("keyWarning")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.is_empty())
    {
        text.push_str(&format!("WARNING: {warning}\n"));
    }
    text.push_str(
        "One GitHub App is used for all worktrees; environment settings do not grant policy.\n",
    );
    Ok(text)
}

#[derive(Debug, Clone)]
pub struct OnboardConfigOptions<'a> {
    pub base_url: &'a str,
    pub model: &'a str,
    pub context_max: u64,
    pub publish: bool,
    pub internet: Option<bool>,
    pub run_test: bool,
    pub reviewer: bool,
    pub turns: u64,
    pub budget: u64,
}

pub fn render_onboard_config(
    base: &Value,
    options: &OnboardConfigOptions<'_>,
) -> Result<Text, Error> {
    let mut cfg = base.clone();
    let _ = domain::remove(&mut cfg, "reviewer");
    let vllm_key_env = cfg
        .get("profiles")
        .and_then(|p| p.get("vllm-local"))
        .and_then(|v| v.get("api_key_env"))
        .cloned()
        .unwrap_or_else(|| Value::string("ROSTER_API_KEY"));
    let mut llm = cfg
        .get("llm")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut llm, "profile", Value::string("vllm-local"))?;
    domain::put(&mut llm, "base_url", Value::string(options.base_url))?;
    domain::put(&mut llm, "model", Value::string(options.model))?;
    domain::put(
        &mut llm,
        "context_max",
        Value::Number(options.context_max as f64),
    )?;
    domain::put(&mut llm, "api_key_env", vllm_key_env)?;
    domain::put(&mut llm, "api_key_optional", Value::Boolean(true))?;
    domain::put(&mut llm, "provider", Value::string("vllm"))?;
    domain::put(&mut cfg, "llm", llm)?;

    let mut seat = cfg
        .get("seat")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(
        &mut seat,
        "turn_budget",
        Value::Number(options.turns as f64),
    )?;
    domain::put(
        &mut seat,
        "context_chars",
        Value::Number(options.budget as f64),
    )?;
    domain::put(&mut cfg, "seat", seat)?;

    let mut publish = cfg
        .get("publish")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut publish, "enabled", Value::Boolean(options.publish))?;
    domain::put(&mut cfg, "publish", publish)?;

    let mut tools = cfg
        .get("tools")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    if let Some(internet) = options.internet {
        domain::put(&mut tools, "internet", Value::Boolean(internet))?;
    }
    domain::put(&mut tools, "run_test", Value::Boolean(options.run_test))?;
    domain::put(&mut cfg, "tools", tools)?;

    let mut review = cfg
        .get("review")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut review, "required", Value::Boolean(options.reviewer))?;
    domain::put(&mut cfg, "review", review)?;

    let mut loop_cfg = cfg
        .get("loop")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(&mut loop_cfg, "turns", Value::Number(options.turns as f64))?;
    domain::put(&mut cfg, "loop", loop_cfg)?;

    let mut context_cfg = cfg
        .get("context")
        .cloned()
        .unwrap_or_else(|| Value::object(Vec::new()));
    domain::put(
        &mut context_cfg,
        "budget",
        Value::Number(options.budget as f64),
    )?;
    domain::put(&mut cfg, "context", context_cfg)?;

    config::format(&cfg)
}

struct Wizard {
    input: std::io::Stdin,
    output: std::io::Stdout,
}

struct Endpoint {
    base_url: String,
    model: String,
    context_max: u64,
    probed: bool,
    found: Vec<(String, Vec<Value>)>,
}

impl Wizard {
    fn write(&mut self, text: &str) -> Result<(), Error> {
        self.output
            .write_all(text.as_bytes())
            .and_then(|()| self.output.flush())
            .map_err(|e| Error::new("Error", e.to_string()))
    }

    fn ask(&mut self, prompt: &str, fallback: &str) -> Result<String, Error> {
        self.write(prompt)?;
        let mut line = String::new();
        let n = self
            .input
            .read_line(&mut line)
            .map_err(|e| Error::new("Error", e.to_string()))?;
        if n == 0 {
            return Err(Error::new(
                "Error",
                "Onboarding ended before all questions were answered",
            ));
        }
        let trimmed = line.trim();
        Ok(if trimmed.is_empty() {
            fallback.to_owned()
        } else {
            trimmed.to_owned()
        })
    }

    fn confirm(&mut self, prompt: &str, default_yes: bool) -> Result<bool, Error> {
        let def_str = if default_yes { "yes" } else { "no" };
        loop {
            let ans = self
                .ask(&format!("{prompt}? [{def_str}] "), def_str)?
                .to_lowercase();
            if matches!(ans.as_str(), "yes" | "y") {
                return Ok(true);
            }
            if matches!(ans.as_str(), "no" | "n") {
                return Ok(false);
            }
            self.write("Please answer yes or no.\n")?;
        }
    }

    fn number(&mut self, prompt: &str, fallback: u64, min: u64, max: u64) -> Result<u64, Error> {
        loop {
            let raw = self.ask(&format!("{prompt} [{fallback}]: "), &fallback.to_string())?;
            if let Ok(n) = raw.parse::<u64>() {
                if n >= min && n <= max {
                    return Ok(n);
                }
            }
            self.write(&format!("Enter an integer from {min} to {max}.\n"))?;
        }
    }

    fn choose_model(&mut self, probed: Option<&[Value]>) -> Result<(String, Option<u64>), Error> {
        let (model, reported_ctx) = if let Some(details) = probed {
            self.write("Available models:\n")?;
            for (idx, m) in details.iter().enumerate() {
                let id = clean_display(m.get("id"), "-");
                self.write(&format!("  {}. {id}\n", idx + 1))?;
            }
            loop {
                let choice = self.ask("Select a model [1]: ", "1")?;
                if let Ok(idx) = choice.parse::<usize>() {
                    if idx >= 1 && idx <= details.len() {
                        let entry = &details[idx - 1];
                        let id = clean_display(entry.get("id"), "");
                        let ctx = domain::safe_integer(entry.get("context_max"));
                        break (id, ctx);
                    }
                }
                self.write("Enter a listed model number.\n")?;
            }
        } else {
            self.write("Model probe failed: unavailable\n")?;
            let id = loop {
                let raw = self.ask("Model ID [required]: ", "")?;
                if let Ok(valid) = crate::run::resolve_publish_model(
                    None,
                    Some(&Value::object(vec![("AI_MODEL", Value::string(&raw))])),
                    None,
                    false,
                ) {
                    if valid != "builtin-stub" {
                        break valid;
                    }
                }
                self.write(
                    "Enter the actual single-line served model ID, not unknown or a secret.\n",
                )?;
            };
            (id, None)
        };

        Ok((model, reported_ctx))
    }

    async fn choose_endpoint(
        &mut self,
        base: &Value,
        environment: &Value,
        discover_all: bool,
    ) -> Result<Endpoint, Error> {
        let api_key_env = base
            .get("profiles")
            .and_then(|p| p.get("vllm-local"))
            .and_then(|v| v.get("api_key_env"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .unwrap_or_else(|| "ROSTER_API_KEY".to_owned());

        self.write(
            "\n2. LLM endpoint\nWSL talking to a Windows-hosted server may need the Windows host IP, not localhost.\n",
        )?;
        self.write(if discover_all {
            "Scanning local and ROSTER_DISCOVER_HOSTS endpoints (unauthenticated metadata probes only).\n"
        } else {
            "Scanning loopback endpoints (unauthenticated metadata probes only).\n"
        })?;

        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let candidates = if discover_all {
            crate::fleet::discovery_candidates(Some(environment), &[])
        } else {
            crate::fleet::local_candidates()
        };
        let mut found = Vec::new();
        let mut failures = 0_usize;
        for candidate in candidates {
            match crate::fleet::probe_model_details(
                &candidate,
                &mut transport,
                Some(environment),
                Some(&api_key_env),
                false,
                Some(2_000),
            )
            .await
            {
                Ok(models) => found.push((candidate, models)),
                Err(_) => failures += 1,
            }
        }
        if failures > 0 {
            self.write(&format!(
                "{failures} discovery probe(s) failed or timed out.\n"
            ))?;
        }
        if found.is_empty() {
            self.write("No OpenAI-compatible server answered. Enter a base URL manually.\n")?;
        }
        for (idx, (url_str, models)) in found.iter().enumerate() {
            let model_list = models
                .iter()
                .filter_map(|m| {
                    let id = m.get("id")?.as_string()?.to_utf8().ok()?;
                    let ctx = domain::safe_integer(m.get("context_max"))
                        .map_or_else(|| "ctx=unreported".to_owned(), |c| format!("ctx={c}"));
                    Some(format!("{id} {ctx}"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            self.write(&format!("  {}. {url_str} models={model_list}\n", idx + 1))?;
        }

        let default_url = found
            .first()
            .map(|(u, _)| u.clone())
            .or_else(|| {
                base.get("llm")
                    .and_then(|l| l.get("base_url"))
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "http://127.0.0.1:8000/v1".to_owned());

        let base_url = loop {
            let raw = self.ask(&format!("vLLM base URL [{default_url}]: "), &default_url)?;
            match crate::fleet::normalize_base_url(&Value::string(&raw)) {
                Ok(norm) => break norm.to_utf8()?,
                Err(_) => {
                    self.write(
                        "Enter an HTTP(S) base URL without credentials, a query, or a fragment; not a full /models or /chat/completions endpoint.\n",
                    )?;
                }
            }
        };

        let probed = crate::fleet::probe_model_details(
            &base_url,
            &mut transport,
            Some(environment),
            Some(&api_key_env),
            true,
            Some(5_000),
        )
        .await
        .ok();

        let (model, reported_ctx) = self.choose_model(probed.as_deref())?;
        let default_ctx = base
            .get("llm")
            .and_then(|l| l.get("context_max"))
            .and_then(|v| domain::safe_integer(Some(v)))
            .unwrap_or(32_768);
        let context_max = match reported_ctx {
            Some(c) => {
                self.write(&format!("Using context_max={c} reported by /v1/models.\n"))?;
                c
            }
            None => self.number(
                "Model context tokens (0 = unknown)",
                default_ctx,
                0,
                MAX_SAFE_INTEGER,
            )?,
        };

        Ok(Endpoint {
            base_url,
            model,
            context_max,
            probed: probed.is_some(),
            found,
        })
    }
}

impl Endpoint {
    fn render_fleet(&self, fleet_val: &crate::fleet::Fleet) -> Result<Text, Error> {
        let default_prof = Value::object(vec![
            ("id", Value::string("default")),
            ("base_url", Value::string(&self.base_url)),
            ("model", Value::string(&self.model)),
            ("provider", Value::string("vllm")),
            ("context_max", Value::Number(self.context_max as f64)),
            ("concurrency", Value::Number(1.0)),
            ("hardware", Value::string("unspecified")),
            (
                "notes",
                Value::string("Default endpoint selected during onboarding."),
            ),
        ]);
        let mut seeded_profiles = vec![default_prof];
        for p in fleet_val.profiles() {
            if !domain::is_text(p.as_value().get("id"), "default") {
                seeded_profiles.push(p.as_value().clone());
            }
        }
        let discovered_endpoints = self
            .found
            .iter()
            .map(|(url_str, models)| {
                Value::object(vec![
                    ("baseUrl", Value::string(url_str)),
                    ("models", Value::Array(models.clone())),
                ])
            })
            .collect::<Vec<_>>();
        let merged_fleet = crate::fleet::merge_discovered_profiles(
            &Value::object(vec![("profiles", Value::Array(seeded_profiles))]),
            &discovered_endpoints,
        )?;

        crate::fleet::format(&merged_fleet.as_value())
    }
}

pub async fn run_onboard(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    discover_all: bool,
) -> Result<u8, Error> {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };

    let mut wizard = Wizard {
        input: std::io::stdin(),
        output: std::io::stdout(),
    };
    wizard.write(&format!(
        "Roster onboarding\n\n1. Platform\nOS: {platform}\n"
    ))?;
    let project_root = config::resolve_config_root_with_env(installation, cwd, Some(environment))?;
    let config_path = project_root.join(".roster").join("config.yml");
    let fleet_path = project_root.join(".roster").join("fleet.yml");
    paths::ensure_local_path(&config_path, &project_root)?;
    let previous = settings::read_private_file(&project_root, settings::Name::Config)?;
    let base_source = match &previous {
        Some(src) => src.clone(),
        None => settings::read_config_file(&project_root.join("roster.config.example.yml"))
            .or_else(|_| {
                settings::read_config_file(&installation.join("roster.config.example.yml"))
            })
            .unwrap_or_else(|_| Text::from(include_str!("../roster.config.example.yml"))),
    };
    let base = config::parse(&base_source)?.as_value().clone();
    let previous_fleet = settings::read_private_file(&project_root, settings::Name::Fleet)?;
    let fleet_val = match &previous_fleet {
        Some(src) => crate::fleet::parse(src)?,
        None => {
            crate::fleet::validate(&Value::object(vec![("profiles", Value::Array(Vec::new()))]))?
        }
    };
    if previous.is_some()
        && !wizard.confirm(
            "Replace onboarding settings in the existing private config",
            false,
        )?
    {
        wizard.write("Kept existing private config unchanged.\n")?;
        return Ok(0);
    }

    let endpoint = wizard
        .choose_endpoint(&base, environment, discover_all)
        .await?;
    let Endpoint {
        base_url,
        model,
        context_max,
        probed,
        ..
    } = &endpoint;
    let context_max = *context_max;
    if !wizard.confirm(
        "Add more endpoints later with /fleet add in the shell. Continue",
        true,
    )? {
        wizard.write("Private config and fleet were not changed.\n")?;
        return Ok(0);
    }

    wizard.write(
        "\n3. Permissions (local preferences, not GitHub policy grants)\nThese flags do not grant contracts policy.\n",
    )?;
    let publish = wizard.confirm("Allow publish through GitHub App", true)?;
    let reviewer = wizard.confirm("Require reviewer before publish", true)?;
    let run_test = wizard.confirm("Allow run_test", true)?;
    let advanced = wizard.confirm("Show advanced settings", false)?;
    let mut internet = None;
    let mut turns = base
        .get("loop")
        .and_then(|l| l.get("turns"))
        .and_then(|v| domain::safe_integer(Some(v)))
        .unwrap_or(12);
    let mut budget = base
        .get("context")
        .and_then(|c| c.get("budget"))
        .and_then(|v| domain::safe_integer(Some(v)))
        .unwrap_or(8_000);
    if advanced {
        wizard.write("\nAdvanced\n")?;
        internet = Some(wizard.confirm(
            "Internet search and research outside the worktree (stored only)",
            true,
        )?);
        turns = wizard.number("Max tool turns", turns, 1, 64)?;
        budget = wizard.number("Context char budget", budget, 1, MAX_SAFE_INTEGER)?;
    }

    let next_cfg = render_onboard_config(
        &base,
        &OnboardConfigOptions {
            base_url,
            model,
            context_max,
            publish,
            internet,
            run_test,
            reviewer,
            turns,
            budget,
        },
    )?;

    let seeded_fleet = endpoint.render_fleet(&fleet_val)?;
    if publish {
        let app_status = check_app_identity(cwd, Some(environment))?;
        let app_text = format_app_identity(&app_status)?;
        wizard.write(&format!("\nApp identity (environment only)\n{app_text}"))?;
    }
    let probe = if *probed {
        "succeeded"
    } else {
        "failed; model supplied manually"
    };
    let context = if context_max == 0 {
        "unknown".to_owned()
    } else {
        context_max.to_string()
    };
    let internet = internet.map_or_else(|| "not set".to_owned(), |b| b.to_string());
    wizard.write(&format!(
        "\n4. Review\nConfig: {}\nFleet: {} (default profile; other profiles kept)\n\
         Discovered models with reported context limits are added; unreported limits require /fleet add --context.\n\
         Endpoint: {base_url}\nModel: {model}\nModels probe: {probe}\nModel context tokens: {context}\n\
         Publish enabled: {publish}\nrun_test allowed: {run_test}\nReviewer required: {reviewer}\n\
         Internet preference: {internet} (stored only; no live internet tool)\n\
         Max tool turns: {turns}\nContext char budget: {budget}\n\
         GitHub App publication still requires GITHUB_APP_ID, a private key, and human-owned policy.\n",
        config_path.display(),
        fleet_path.display(),
    ))?;
    if !wizard.confirm("Confirm write .roster/config.yml", true)? {
        wizard.write("Private config was not changed.\n")?;
        return Ok(0);
    }
    let source = crate::cancel::CancellationSource::default();
    if project_root.join(".git").exists() || project_root.join(".gitignore").exists() {
        settings::ensure_private_files_ignored(
            &project_root,
            &[settings::Name::Config, settings::Name::Fleet],
            Some(&source.token()),
        )
        .await?;
    }
    settings::write_private_documents(
        &project_root,
        &[
            settings::Document {
                name: settings::Name::Fleet,
                source: seeded_fleet,
                expected_source: Some(previous_fleet),
            },
            settings::Document {
                name: settings::Name::Config,
                source: next_cfg,
                expected_source: Some(previous),
            },
        ],
    )?;
    wizard.write(&format!(
        "\nSaved private config: {}\nSaved fleet: {}\n\n5. Doctor\n",
        config_path.display(),
        fleet_path.display()
    ))?;
    let checked = crate::local_cli::doctor(installation, cwd, environment, &source.token()).await?;
    wizard.write(&checked.output)?;
    if !checked.ok {
        wizard.write(
            "Doctor found missing prerequisites; config is saved, not a grant to publish.\n",
        )?;
        return Ok(1);
    }
    Ok(0)
}
