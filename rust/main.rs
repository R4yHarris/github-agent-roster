use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use github_agent_roster::text::Text;
use github_agent_roster::{
    Error, arguments, ask, cancel, catalog, config, delivery, diagnostics, evaluation, execution,
    host, json, learning, llm, local_cli, metrics, paths, recipe, start, status,
};

const MAX_INPUT_BYTES: u64 = 4 * 1024 * 1024;
fn read_input() -> Result<Text, Error> {
    let mut bytes = Vec::new();
    io::stdin()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Error::new("Error", format!("Cannot read native input: {error}")))?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err(Error::type_error("Native input exceeds 4 MiB"));
    }
    String::from_utf8(bytes)
        .map(|source| Text::from(source.as_str()))
        .map_err(|_| Error::type_error("Native input must be UTF-8"))
}

struct Output {
    stdout: String,
    success: bool,
    diagnostic: Option<Error>,
}

impl Output {
    fn success(stdout: String) -> Self {
        Self {
            stdout,
            success: true,
            diagnostic: None,
        }
    }
}

fn environment() -> Result<json::Value, Error> {
    Ok(json::Value::Object(
        env::vars_os()
            .map(|(key, value)| {
                Ok((
                    Text::from(
                        key.into_string()
                            .map_err(|_| {
                                Error::type_error("Invocation environment names must be Unicode")
                            })?
                            .as_str(),
                    ),
                    json::Value::string(
                        value
                            .into_string()
                            .map_err(|_| {
                                Error::type_error("Invocation environment values must be Unicode")
                            })?
                            .as_str(),
                    ),
                ))
            })
            .collect::<Result<Vec<_>, Error>>()?,
    ))
}

async fn native(
    command: local_cli::Command,
    cwd: &Path,
    installation: &Path,
    environment: &json::Value,
) -> Result<Output, Error> {
    let source = cancel::CancellationSource::default();
    let token = source.token();
    let mut operation = Box::pin(async {
        match command {
            local_cli::Command::Stats(flags) => {
                let evidence = metrics::load(cwd, environment, &flags.metrics, &token).await?;
                let output = if flags.metrics.delivery {
                    let groups = evidence.delivery_groups()?;
                    if flags.json {
                        learning::bounded_output(format!(
                            "{}\n",
                            json::Value::Array(groups).pretty()
                        ))?
                    } else {
                        learning::format_delivery_metrics(&groups)?
                    }
                } else {
                    let groups = evidence.groups()?;
                    if flags.json {
                        learning::bounded_output(format!(
                            "{}\n",
                            json::Value::Array(groups).pretty()
                        ))?
                    } else {
                        let mut table = learning::format_metrics(&groups)?;
                        let proposals = metrics::list_failure_proposals(cwd)?;
                        table.push_str(&learning::format_failure_proposals(&proposals)?);
                        learning::bounded_output(table)?
                    }
                };
                tokio::task::yield_now().await;
                token.check()?;
                Ok(Output::success(output))
            }
            local_cli::Command::Recommend(flags) => {
                let evidence =
                    metrics::load(cwd, environment, &metrics::Options::default(), &token).await?;
                let recommendation =
                    evidence.recommendation(&flags.task_class, flags.difficulty)?;
                let defaults_only = config::environment_value(
                    environment,
                    "ROSTER_ANALYTICS_CONFIG_DEFAULTS_ONLY",
                )?;
                if defaults_only.is_some_and(|value| value != &Text::from("true")) {
                    return Err(Error::type_error(
                        "ROSTER_ANALYTICS_CONFIG_DEFAULTS_ONLY must be true when set",
                    ));
                }
                let configured = if recommendation.is_some() || defaults_only.is_some() {
                    config::defaults()?
                } else {
                    config::load(installation, cwd, environment)
                        .map_err(|cause| {
                            let mut safe = Error::new(
                                cause.name,
                                "Configuration diagnostics were omitted; existing bytes were preserved.",
                            );
                            safe.code = cause.code;
                            Error::new(
                                "LearningError",
                                "Could not load recommendation defaults; verify checked configuration files and permissions",
                            )
                            .coded("ROSTER_ANALYTICS_CONFIG")
                            .caused_by(safe)
                        })?
                        .config
                };
                let output = if flags.json {
                    if let Some(recommendation) = recommendation {
                        learning::bounded_output(format!("{}\n", recommendation.pretty()))?
                    } else {
                        let default = learning::format_recommendation(
                            None,
                            &flags.task_class,
                            configured.as_value(),
                            environment,
                        )?;
                        learning::bounded_output(format!(
                            "{}\n",
                            json::Value::object(vec![
                                ("recommendation", json::Value::Null),
                                (
                                    "message",
                                    json::Value::string(default.trim_end_matches('\n'))
                                ),
                            ])
                            .pretty()
                        ))?
                    }
                } else {
                    learning::format_recommendation(
                        recommendation.as_ref(),
                        &flags.task_class,
                        configured.as_value(),
                        environment,
                    )?
                };
                let safe = github_agent_roster::state::redaction::diagnostic(
                    &Text::from(output.as_str()),
                    &github_agent_roster::state::redaction::Config {
                        environment: environment.clone(),
                        ..Default::default()
                    },
                );
                tokio::task::yield_now().await;
                token.check()?;
                Ok(Output::success(safe.to_utf8()?))
            }
            local_cli::Command::Eval(decision) => {
                let recorded = evaluation::record(cwd, environment, &decision, &token).await?;
                Ok(Output::success(recorded.format()))
            }
            local_cli::Command::Status(options) => {
                let observed = if options.offline {
                    status::observe(cwd, environment, &options, &token).await?
                } else {
                    let mut transport =
                        llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                    status::read(
                        &mut transport,
                        installation,
                        cwd,
                        environment,
                        &options,
                        &token,
                    )
                    .await?
                };
                Ok(Output::success(observed.format(options.json)?))
            }
            local_cli::Command::Question(words) => {
                let text = ask::repository_question_text(&words)?;
                let loaded = config::load(installation, cwd, environment)?;
                let credentials = delivery::native_invocation_credentials(environment, &loaded)?;
                let mut transport =
                    llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                let mut options = ask::QuestionOptions {
                    cwd,
                    config: loaded.config.as_value(),
                    env: Some(environment),
                    vault: credentials.vault_entries.as_ref(),
                    transport: &mut transport,
                    signal: Some(&token),
                };
                let result = Box::pin(ask::answer_repository_question(&text, &mut options)).await?;
                Ok(Output::success(format!("{}\n", result.answer)))
            }
            local_cli::Command::Ask(action) => {
                let loaded = config::load(installation, cwd, environment)?;
                let credentials = delivery::native_invocation_credentials(environment, &loaded)?;
                let project_root = paths::resolve_project_root(cwd)?;
                let api_key_env = loaded
                    .config
                    .as_value()
                    .get("llm")
                    .and_then(|llm| llm.get("api_key_env"))
                    .and_then(json::Value::as_string)
                    .map(Text::to_utf8)
                    .transpose()?;
                let checkpoint_options = ask::ClarificationOptions {
                    repo_root: &project_root,
                    env: Some(environment),
                    api_key_env: api_key_env.as_deref(),
                    id: None,
                };
                match action {
                    local_cli::AskCommand::Pending => {
                        let record = ask::read_clarification(&checkpoint_options)?;
                        Ok(Output::success(ask::format_clarification_checkpoint(
                            record.as_ref(),
                            false,
                        )?))
                    }
                    local_cli::AskCommand::Cancel => {
                        let cancelled = ask::cancel_clarification(&checkpoint_options)?;
                        Ok(Output::success(if cancelled {
                            "Clarification cancelled. No new execution or publication started.\n"
                                .to_owned()
                        } else {
                            "No pending clarification.\n".to_owned()
                        }))
                    }
                    local_cli::AskCommand::Resume(answer) => {
                        let resumed =
                            ask::resume_clarification(answer.as_deref(), &checkpoint_options)?;
                        let mut transport =
                            llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                        let mut submit_options = ask::SubmitAskOptions {
                            cwd,
                            repo_root: &project_root,
                            checkpoint_root: &project_root,
                            config: loaded.config.as_value(),
                            env: Some(environment),
                            id: None,
                            vault: credentials.vault_entries.as_ref(),
                            transport: &mut transport,
                            signal: Some(&token),
                            run_command: None,
                        };
                        let result =
                            Box::pin(ask::submit_ask(&resumed.ask, &mut submit_options)).await?;
                        ask::cancel_clarification(&ask::ClarificationOptions {
                            id: Some(&resumed.record.id),
                            ..checkpoint_options
                        })?;
                        Ok(Output::success(ask::format_ask(&result)))
                    }
                    local_cli::AskCommand::Submit(text) => {
                        let mut transport =
                            llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                        let mut submit_options = ask::SubmitAskOptions {
                            cwd,
                            repo_root: installation,
                            checkpoint_root: &project_root,
                            config: loaded.config.as_value(),
                            env: Some(environment),
                            id: None,
                            vault: credentials.vault_entries.as_ref(),
                            transport: &mut transport,
                            signal: Some(&token),
                            run_command: None,
                        };
                        let result = Box::pin(ask::submit_ask(&text, &mut submit_options)).await?;
                        Ok(Output::success(ask::format_ask(&result)))
                    }
                }
            }
            local_cli::Command::Clean(options) => {
                use std::io::IsTerminal;
                let output = Box::pin(github_agent_roster::state::clean::run_cli(
                    &options,
                    cwd,
                    environment,
                    io::stdout().is_terminal(),
                    Some(&token),
                ))
                .await?;
                Ok(Output::success(output))
            }
            local_cli::Command::Doctor => {
                let result = local_cli::doctor(installation, cwd, environment, &token).await?;
                Ok(Output {
                    stdout: result.output,
                    success: result.ok,
                    diagnostic: None,
                })
            }
            local_cli::Command::Run(flags) => {
                if matches!(flags.input, delivery::Input::GitHubIssue(_)) {
                    github_agent_roster::github::validate_app_configuration(environment)?;
                }
                let loaded = config::load(installation, cwd, environment)?;
                if flags.runtime == "openshell" {
                    github_agent_roster::openshell::require_openshell_runtime_enabled(
                        loaded.config.as_value(),
                    )?;
                }
                if flags.skip_review && config::is_review_required(loaded.config.as_value())? {
                    return Err(Error::type_error(
                        "--skip-review requires private review.required: false; required review was not bypassed",
                    ));
                }
                let (host, approval) = host::invocation_host(
                    environment,
                    &env::current_exe().map_err(|_| {
                        Error::new("Error", "Cannot resolve the current native CLI image")
                    })?,
                )?;
                let start =
                    start::Options::resolve(&loaded.config, flags.base.as_deref(), flags.sync)?;
                let fetch = match config::environment_value(environment, "ROSTER_ALLOW_FETCH")? {
                    None => start::FetchPolicy::Deny,
                    Some(value) if value == &Text::from("true") => start::FetchPolicy::Http,
                    Some(value) if value == &Text::from("false") => start::FetchPolicy::Deny,
                    Some(_) => {
                        return Err(Error::type_error(
                            "ROSTER_ALLOW_FETCH must be true or false when set",
                        ));
                    }
                };
                let credentials = delivery::native_invocation_credentials(environment, &loaded)?;
                let timeout = cancel::validate_task_timeout(
                    loaded
                        .config
                        .as_value()
                        .get("seat")
                        .and_then(|value| value.get("task_timeout_ms"))
                        .and_then(json::Value::as_number),
                )?;
                let mut transport =
                    llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
                let mut observer = llm::control::NoObserver;
                let admission = llm::admission::Admission::default();
                let mut driver = delivery::Driver {
                    transport: &mut transport,
                    observer: &mut observer,
                    credentials: &credentials,
                    admission: &admission,
                };
                let mut ownership = delivery::Ownership::default();
                let result = execution::controls::with_task_deadline(&token, timeout, |token| {
                    let driver = &mut driver;
                    let ownership = &mut ownership;
                    let loaded = &loaded;
                    Box::pin(async move {
                        let input = match flags.input {
                            delivery::Input::GitHubIssue(number) => {
                                Box::pin(delivery::resolve_issue(
                                    driver.transport,
                                    installation,
                                    cwd,
                                    environment,
                                    &host,
                                    number,
                                    &token,
                                ))
                                .await?
                            }
                            input => input,
                        };
                        Box::pin(driver.run_local(
                            delivery::Options {
                                cwd,
                                installation,
                                loaded,
                                input,
                                host,
                                approval,
                                start,
                                fetch,
                                skip_review: flags.skip_review,
                            },
                            token,
                            ownership,
                        ))
                        .await
                    })
                })
                .await
                .map_err(|error| {
                    delivery::safe_invocation_error(&error, &loaded, &credentials).unwrap_or_else(
                        |_| {
                            Error::new(
                                "Error",
                                "Delivery failed; diagnostic details were omitted to protect credentials.",
                            )
                        },
                    )
                })?;
                let diagnostic = result
                    .failure
                    .as_ref()
                    .map(|error| delivery::safe_invocation_error(error, &loaded, &credentials))
                    .transpose()?;
                Ok(Output {
                    stdout: result.format(),
                    success: result.succeeded(),
                    diagnostic,
                })
            }
            _ => Err(Error::type_error("Invalid asynchronous native command")),
        }
    });
    tokio::select! {
        biased;
        signal = tokio::signal::ctrl_c() => {
            source.cancel(cancel::Reason::Cancelled)?;
            let result = operation.await;
            if signal.is_err() {
                let mut unavailable = Error::new("SignalUnavailable", "Ctrl+C notification could not be installed; owned work was cancelled and awaited")
                    .coded("ROSTER_SIGNAL_UNAVAILABLE");
                if let Err(error) = result {
                    if matches!(error.code, Some("ROSTER_TASK_TIMEOUT" | "ROSTER_PROCESS_CLEANUP")) {
                        return Err(error);
                    }
                    if let Some(position) = error.message.find("\nWorktree: ") {
                        unavailable.message.push_str(error.message.get(position..).ok_or_else(|| Error::type_error("Invalid cancellation location"))?);
                    }
                    return Err(unavailable.caused_by(error));
                }
                return Err(unavailable);
            }
            match result {
                Err(error) if matches!(error.code, Some("ROSTER_CANCELLED" | "ROSTER_TASK_TIMEOUT" | "ROSTER_PROCESS_CLEANUP")) => Err(error),
                Err(error) => Err(cancel::Reason::Cancelled.error().caused_by(error)),
                Ok(_) => Err(cancel::Reason::Cancelled.error()),
            }
        }
        result = &mut operation => result,
    }
}

fn run(args: &[String]) -> Result<Output, Error> {
    use std::io::IsTerminal;
    let started = std::time::Instant::now();
    let mut debug_flag = false;
    let mut cli_verbosity: Option<String> = None;
    let mut idx = 0_usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--debug" => {
                debug_flag = true;
                idx += 1;
            }
            "--quiet" | "-q" => {
                cli_verbosity = Some("quiet".to_owned());
                idx += 1;
            }
            "--verbose" | "-v" => {
                cli_verbosity = Some("verbose".to_owned());
                idx += 1;
            }
            "--verbosity" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err(Error::type_error(
                        "Use --verbosity <quiet|normal|verbose|trace>.",
                    ));
                };
                if !matches!(val.as_str(), "quiet" | "normal" | "verbose" | "trace") {
                    return Err(Error::type_error(
                        "Invalid --verbosity level; choose quiet, normal, verbose, or trace.",
                    ));
                }
                cli_verbosity = Some(val.clone());
                idx += 2;
            }
            _ => break,
        }
    }
    let effective_args = &args[idx..];
    let with_verbosity = |mut env_val: json::Value| -> json::Value {
        if let Some(ref level) = cli_verbosity
            && let json::Value::Object(ref mut members) = env_val
        {
            members.retain(|(k, _)| k.to_utf8().ok().as_deref() != Some("ROSTER_VERBOSITY"));
            members.push((
                github_agent_roster::text::Text::from("ROSTER_VERBOSITY"),
                json::Value::string(level),
            ));
        }
        env_val
    };
    let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    if (is_tty && effective_args.is_empty()) || effective_args == ["shell"] {
        let environment = with_verbosity(environment()?);
        let installation = config::default_installation_root(&environment)?;
        let cwd = env::current_dir()
            .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| {
                Error::new(
                    "RuntimeUnavailable",
                    "Cannot initialize the native invocation runtime",
                )
            })?;
        let code = runtime.block_on(github_agent_roster::shell::start_repl(
            &cwd,
            &installation,
            &environment,
            debug_flag,
        ))?;
        return Ok(Output {
            stdout: String::new(),
            success: code == 0,
            diagnostic: None,
        });
    }
    if is_tty && (effective_args == ["onboard"] || effective_args == ["onboard", "--discover"]) {
        let environment = environment()?;
        let installation = config::default_installation_root(&environment)?;
        let cwd = env::current_dir()
            .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| {
                Error::new(
                    "RuntimeUnavailable",
                    "Cannot initialize the native invocation runtime",
                )
            })?;
        let code = runtime.block_on(github_agent_roster::shell::run_onboard(
            &cwd,
            &installation,
            &environment,
            effective_args.len() == 2,
        ))?;
        return Ok(Output {
            stdout: String::new(),
            success: code == 0,
            diagnostic: None,
        });
    }
    let command = local_cli::parse(effective_args)?;
    let value = match command {
        local_cli::Command::Help => return Ok(Output::success(local_cli::HELP.to_owned())),
        local_cli::Command::SubcommandHelp(text) => return Ok(Output::success(text)),
        local_cli::Command::Version => {
            return Ok(Output::success(format!(
                "roster {}\n",
                env!("CARGO_PKG_VERSION")
            )));
        }
        local_cli::Command::Init => {
            return local_cli::initialize(
                &env::current_dir()
                    .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?,
            )
            .map(Output::success);
        }
        local_cli::Command::Update { check_only } => {
            let environment = environment()?;
            let installation = config::default_installation_root(&environment)?;
            let out = github_agent_roster::shell::run_self_update(
                &installation,
                &environment,
                check_only,
            )?;
            return Ok(Output::success(out));
        }
        local_cli::Command::FleetList => {
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            return local_cli::list_fleet(&cwd, &environment()?).map(Output::success);
        }
        local_cli::Command::Insight(flags) => {
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            let environment = with_verbosity(environment()?);
            let installation = config::default_installation_root(&environment)?;
            let mut session = github_agent_roster::shell::ShellSession::new(
                &cwd,
                &installation,
                &environment,
                debug_flag,
            )?;
            let cmd = if flags.is_empty() {
                "/insight".to_owned()
            } else {
                format!("/insight {}", flags.join(" "))
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| {
                    Error::new(
                        "RuntimeUnavailable",
                        "Cannot initialize the native invocation runtime",
                    )
                })?;
            let out = match runtime.block_on(session.dispatch_line(&cmd))? {
                github_agent_roster::shell::ShellAction::Continue(text) => text,
                _ => String::new(),
            };
            return Ok(Output::success(out));
        }
        local_cli::Command::Decompose(flags) => {
            let mut epic_file: Option<PathBuf> = None;
            let mut epic_ask: Option<String> = None;
            let mut use_llm = false;
            let mut epic_issue: Option<u64> = None;
            let mut repo_slug: Option<String> = None;
            let mut project_ref: Option<String> = None;
            let mut out_path: Option<PathBuf> = None;
            let mut sync_github = false;
            let mut json_out = false;
            let mut i = 0_usize;
            while i < flags.len() {
                match flags[i].as_str() {
                    "--epic-file" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --epic-file PATH"));
                        };
                        epic_file = Some(PathBuf::from(val));
                        i += 2;
                    }
                    "--ask" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --ask \"TEXT\""));
                        };
                        epic_ask = Some(val.clone());
                        use_llm = true;
                        i += 2;
                    }
                    "--llm" => {
                        use_llm = true;
                        i += 1;
                    }
                    "--epic-issue" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --epic-issue N"));
                        };
                        epic_issue = Some(val.parse::<u64>().map_err(|_| {
                            Error::type_error("--epic-issue must be a positive integer")
                        })?);
                        i += 2;
                    }
                    "--repo" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --repo OWNER/REPO"));
                        };
                        repo_slug = Some(val.clone());
                        i += 2;
                    }
                    "--project" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --project OWNER/NUMBER"));
                        };
                        project_ref = Some(val.clone());
                        i += 2;
                    }
                    "--out" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --out PATH"));
                        };
                        out_path = Some(PathBuf::from(val));
                        i += 2;
                    }
                    "--sync-github" => {
                        sync_github = true;
                        i += 1;
                    }
                    "--json" => {
                        json_out = true;
                        i += 1;
                    }
                    other => {
                        return Err(Error::type_error(format!(
                            "Unsupported decompose flag '{other}'. Run 'roster decompose --help'."
                        )));
                    }
                }
            }
            let mut plan = if use_llm {
                let cwd = env::current_dir()
                    .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
                let environment = with_verbosity(environment()?);
                let installation = config::default_installation_root(&environment)?;
                let prompt_text = match (epic_ask, epic_file) {
                    (Some(txt), _) => txt,
                    (None, Some(path)) => std::fs::read_to_string(&path).map_err(|e| {
                        Error::new("Error", format!("Cannot read {}: {e}", path.display()))
                    })?,
                    (None, None) => {
                        return Err(Error::type_error(
                            "Use roster decompose --ask \"TEXT\" or --epic-file PATH --llm",
                        ));
                    }
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| {
                        Error::new("RuntimeUnavailable", "Cannot initialize decompose runtime")
                    })?;
                let (healthy, _) =
                    runtime.block_on(github_agent_roster::dispatch::probe_live_fleet(
                        &cwd,
                        &installation,
                        &environment,
                    ))?;
                let chosen =
                    github_agent_roster::dispatch::select_profiles_for_task(&healthy, 4, 6)
                        .into_iter()
                        .next()
                        .ok_or_else(|| {
                            Error::new(
                                "FleetUnavailable",
                                "No healthy LLM endpoint for --llm decompose",
                            )
                        })?;
                let api_key = chosen
                    .api_key_env
                    .as_deref()
                    .and_then(|k| env::var(k).ok())
                    .filter(|v| !v.trim().is_empty());
                runtime.block_on(github_agent_roster::board::decompose_epic_with_llm(
                    &prompt_text,
                    &cwd,
                    &chosen.base_url,
                    &chosen.model,
                    api_key.as_deref(),
                    epic_issue,
                    project_ref.clone(),
                ))?
            } else {
                let epic_path = epic_file.ok_or_else(|| {
                    Error::type_error(
                        "Use roster decompose --epic-file PATH | --ask \"TEXT\" [--llm] [--json]",
                    )
                })?;
                github_agent_roster::board::load_plan_file(&epic_path)?
            };
            if epic_issue.is_some() {
                plan.epic_issue = epic_issue;
            }
            if project_ref.is_some() {
                plan.project_ref = project_ref.clone();
            }
            let mut sync_log = Vec::new();
            if let Some(ref slug) = repo_slug {
                let (proj_owner, proj_num) = match project_ref.as_deref() {
                    Some(pr) => {
                        let Some((o, n)) = pr.split_once('/') else {
                            return Err(Error::type_error(
                                "Use --project OWNER/NUMBER (e.g. R4yHarris/7)",
                            ));
                        };
                        let num = n.parse::<u64>().map_err(|_| {
                            Error::type_error("Project number in --project must be an integer")
                        })?;
                        (Some(o), Some(num))
                    }
                    None => (None, None),
                };
                sync_log = github_agent_roster::board::sync_plan_to_github_board(
                    &mut plan,
                    slug,
                    proj_owner,
                    proj_num,
                    !sync_github,
                )?;
            }
            let plan_val = plan.to_value()?;
            if let Some(ref dest) = out_path {
                std::fs::write(dest, format!("{}\n", plan_val.pretty())).map_err(|e| {
                    Error::new(
                        "Error",
                        format!("Cannot write plan {}: {e}", dest.display()),
                    )
                })?;
            }
            let stdout = if json_out {
                format!("{}\n", plan_val.pretty())
            } else {
                let mut text = github_agent_roster::board::format_plan_summary(&plan)?;
                if !sync_log.is_empty() {
                    text.push_str("\nBoard sync actions:\n");
                    for line in sync_log {
                        text.push_str(&format!("  - {line}\n"));
                    }
                }
                text
            };
            return Ok(Output::success(stdout));
        }
        local_cli::Command::Dispatch(flags) => {
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            let environment = with_verbosity(environment()?);
            let installation = config::default_installation_root(&environment)?;
            let mut opts = github_agent_roster::dispatch::DispatchOptions::default();
            let mut i = 0_usize;
            while i < flags.len() {
                match flags[i].as_str() {
                    "--plan" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --plan PATH"));
                        };
                        opts.plan_path = Some(PathBuf::from(val));
                        i += 2;
                    }
                    "--max-parallel" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --max-parallel N"));
                        };
                        opts.max_parallel = val.parse::<usize>().map_err(|_| {
                            Error::type_error("--max-parallel must be an integer 1..=16")
                        })?;
                        i += 2;
                    }
                    "--max-retries" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --max-retries N (0..=3)"));
                        };
                        opts.max_retries = val.parse::<usize>().map_err(|_| {
                            Error::type_error("--max-retries must be an integer 0..=3")
                        })?;
                        i += 2;
                    }
                    "--board-state" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --board-state PATH"));
                        };
                        opts.board_state_path = Some(PathBuf::from(val));
                        i += 2;
                    }
                    "--base" => {
                        let Some(val) = flags.get(i + 1) else {
                            return Err(Error::type_error("Use --base REF"));
                        };
                        opts.base = Some(val.clone());
                        i += 2;
                    }
                    "--no-fetch" => {
                        opts.no_fetch = true;
                        i += 1;
                    }
                    "--skip-review" => {
                        opts.skip_review = true;
                        i += 1;
                    }
                    "--integrate-origin" => {
                        opts.integrate_origin = true;
                        i += 1;
                    }
                    "--publish" => {
                        opts.publish = true;
                        i += 1;
                    }
                    "--dry-run" => {
                        opts.dry_run = true;
                        i += 1;
                    }
                    "--json" => {
                        opts.json = true;
                        i += 1;
                    }
                    other => {
                        return Err(Error::type_error(format!(
                            "Unsupported dispatch flag '{other}'. Run 'roster dispatch --help'."
                        )));
                    }
                }
            }
            let plan_path = opts.plan_path.clone().ok_or_else(|| {
                Error::type_error("Use roster dispatch --plan PATH [--max-parallel N] [--json]")
            })?;
            let plan = github_agent_roster::board::load_plan_file(&plan_path)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| {
                    Error::new(
                        "RuntimeUnavailable",
                        "Cannot initialize the native multi-agent runtime",
                    )
                })?;
            let report = runtime.block_on(github_agent_roster::dispatch::run_dispatch(
                &cwd,
                &installation,
                &environment,
                &plan,
                &opts,
            ))?;
            let stdout = if opts.json {
                format!("{}\n", report.to_value().pretty())
            } else {
                report.format_text()
            };
            let ok = opts.dry_run || (report.failed == 0 && report.blocked == 0);
            return Ok(Output {
                stdout,
                success: ok,
                diagnostic: None,
            });
        }
        local_cli::Command::CopilotDoctor(options) => {
            let report = github_agent_roster::capabilities::check_copilot_doctor(&options)?;
            let stdout = github_agent_roster::capabilities::format_copilot_doctor(&report)?;
            return Ok(Output {
                stdout,
                success: false,
                diagnostic: None,
            });
        }
        local_cli::Command::OpenShellDoctor(options) => {
            let report = github_agent_roster::openshell::check_openshell_doctor(&options)?;
            let stdout = github_agent_roster::openshell::format_openshell_doctor(&report)?;
            let ok = report.get("ok") == Some(&json::Value::Boolean(true));
            return Ok(Output {
                stdout,
                success: ok,
                diagnostic: None,
            });
        }
        local_cli::Command::ResumeGreen(issue) => {
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            let project_root = paths::resolve_project_root(&cwd)?;
            let plan = start::plan_green_checkpoint_resume(&project_root, issue, true, true)?;
            github_agent_roster::execution::checkpoints::require_restore_integration()?;
            let msg = plan
                .get("message")
                .and_then(json::Value::as_string)
                .ok_or_else(|| Error::type_error("Missing green resume message"))?
                .to_utf8()?;
            return Ok(Output::success(msg));
        }
        local_cli::Command::History(request) => {
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            return github_agent_roster::state::provenance::history::run(
                &request,
                &cwd,
                &environment()?,
            )
            .map(Output::success);
        }
        local_cli::Command::LearnRecurring => {
            let environment = environment()?;
            let installation = config::default_installation_root(&environment)?;
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            return metrics::propose_recurring_failures(&installation, &cwd, &environment).map(
                |result| {
                    Output::success(format!(
                        "Recurring failures: {} draft proposals created; {} existing drafts preserved. Human review required.\n",
                        result.created.len(),
                        result.existing.len()
                    ))
                },
            );
        }
        local_cli::Command::Bench => {
            let dispatch_ms = started.elapsed().as_secs_f64() * 1000.0;
            let environment = environment()?;
            let installation = config::default_installation_root(&environment)?;
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            let report = diagnostics::run_bench(&cwd, &installation, &environment, dispatch_ms)?;
            return Ok(Output::success(format!("{}\n", report.as_value().pretty())));
        }
        local_cli::Command::Vault(action) => {
            use std::io::IsTerminal;
            let environment = environment()?;
            match action {
                local_cli::VaultCommand::Set(name) => {
                    github_agent_roster::vault::validate_secret_name(&Text::from(name.as_str()))?;
                    if io::stdin().is_terminal() {
                        return Err(Error::type_error(
                            "Pipe the secret to roster vault set NAME through stdin.",
                        ));
                    }
                    let raw = read_input()
                        .map_err(|_| Error::new("Error", "Unable to read the secret from stdin."))?
                        .to_utf8()
                        .map_err(|_| {
                            Error::new("Error", "Unable to read the secret from stdin.")
                        })?;
                    let value = raw
                        .strip_suffix("\r\n")
                        .or_else(|| raw.strip_suffix('\n'))
                        .unwrap_or(&raw);
                    let vault =
                        github_agent_roster::vault::FileVault::from_environment(&environment)?;
                    vault.set(&name, value)?;
                    return Ok(Output::success(format!("Stored secret {name}.\n")));
                }
                local_cli::VaultCommand::List => {
                    let vault =
                        github_agent_roster::vault::FileVault::from_environment(&environment)?;
                    let names = vault.list()?;
                    return Ok(Output::success(if names.is_empty() {
                        String::new()
                    } else {
                        format!("{}\n", names.join("\n"))
                    }));
                }
                local_cli::VaultCommand::Get(name) => {
                    github_agent_roster::vault::validate_secret_name(&Text::from(name.as_str()))?;
                    if io::stdout().is_terminal() {
                        return Err(Error::type_error(
                            "Pipe roster vault get NAME; refusing to print a secret in a terminal.",
                        ));
                    }
                    let vault =
                        github_agent_roster::vault::FileVault::from_environment(&environment)?;
                    let Some(value) = vault.get(&name)? else {
                        return Err(Error::new("Error", format!("No secret stored for {name}.")));
                    };
                    return Ok(Output::success(value));
                }
            }
        }
        local_cli::Command::Doctor
        | local_cli::Command::Ask(_)
        | local_cli::Command::Question(_)
        | local_cli::Command::Clean(_)
        | local_cli::Command::Status(_)
        | local_cli::Command::Run(_)
        | local_cli::Command::Stats(_)
        | local_cli::Command::Recommend(_)
        | local_cli::Command::Eval(_) => {
            let environment = environment()?;
            let installation = config::default_installation_root(&environment)?;
            let cwd = env::current_dir()
                .map_err(|_| Error::new("Error", "Cannot resolve the invocation directory"))?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| {
                    Error::new(
                        "RuntimeUnavailable",
                        "Cannot initialize the native invocation runtime",
                    )
                })?;
            return runtime.block_on(native(command, &cwd, &installation, &environment));
        }
        local_cli::Command::Recipe(file) => {
            recipe::validate_file(&file)?;
            return Ok(Output::success(format!(
                "Valid recipe: {}\n",
                file.display()
            )));
        }
        local_cli::Command::Arguments => {
            let values = arguments::split(&read_input()?, arguments::USAGE)?;
            format!(
                "[{}]",
                values.iter().map(Text::json).collect::<Vec<_>>().join(",")
            )
        }
        local_cli::Command::Catalog { root, fields } => {
            let fields = fields.iter().map(String::as_str).collect::<Vec<_>>();
            let parsed = catalog::parse(&read_input()?, &root, &fields)?;
            format!(
                "{{\"entries\":{},\"formatted\":{}}}",
                parsed.json(),
                catalog::format(&root, &parsed).json()
            )
        }
    };
    Ok(Output::success(format!("{value}\n")))
}

fn main() -> ExitCode {
    let result = env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| Error::type_error("Native arguments must be Unicode"))
        })
        .collect::<Result<Vec<_>, _>>()
        .and_then(|args| {
            match std::thread::Builder::new()
                .stack_size(8 * 1024 * 1024)
                .spawn(move || run(&args))
            {
                Ok(handle) => handle
                    .join()
                    .map_err(|_| Error::new("Error", "Native invocation worker panicked"))?,
                Err(_) => {
                    let fallback_args = env::args_os()
                        .skip(1)
                        .map(|arg| {
                            arg.into_string()
                                .map_err(|_| Error::type_error("Native arguments must be Unicode"))
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    run(&fallback_args)
                }
            }
        });
    match result {
        Ok(output) => {
            if let Err(error) = io::stdout().lock().write_all(output.stdout.as_bytes()) {
                eprintln!("Cannot write native output: {error}");
                return ExitCode::FAILURE;
            }
            if let Some(error) = output.diagnostic {
                eprintln!("{}", error.message);
            }
            if output.success {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("{}", error.message);
            match error.code {
                Some("ROSTER_CANCELLED") => ExitCode::from(130),
                Some("ROSTER_TASK_TIMEOUT") => ExitCode::from(124),
                _ => ExitCode::FAILURE,
            }
        }
    }
}
