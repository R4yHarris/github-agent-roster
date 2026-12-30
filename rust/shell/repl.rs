use crate::json::Value;
use crate::shell::banner::banner_for_branch;
use crate::shell::dispatch::{ParsedLine, is_queue_run};
use crate::shell::permissions::settle_permission;
use crate::shell::render::ansi_paint;
use crate::shell::session::Verbosity;
use crate::shell::terminal::{
    InteractiveLineOptions, LiveQueue, LiveRunInputGuard, PermissionChoice, ScreenGuard,
    permission_menu, read_interactive_line, read_interactive_line_with_options, terminal_columns,
};
use crate::shell::{
    ShellAction, ShellSession, clean_display, format_banner, format_operator_badges, local_copy,
    render_tray_block,
};
use crate::{Error, domain};
use std::io::Write;
use std::path::Path;

pub(super) async fn submit_line(
    session: &mut ShellSession,
    raw: &str,
    interactive: bool,
) -> Result<(ShellAction, bool), Error> {
    session.last_line_work = false;
    let text = session.input_text(raw);
    let tracked = session.track_submission(&text);
    let result = submit_parsed_line(session, raw, interactive).await;
    if tracked {
        session.observe_submission(&result);
    }
    result
}

async fn submit_parsed_line(
    session: &mut ShellSession,
    raw: &str,
    interactive: bool,
) -> Result<(ShellAction, bool), Error> {
    let text = session.input_text(raw);
    if is_queue_run(&text) {
        session.check_queue_run()?;
    }
    let line = session.parse_line(&text)?;
    let assistance = line.settings_assistance();
    let work = line.starts_work(session);
    session.last_line_work = work && !assistance;
    let previous =
        assistance.then(|| (session.display.clone(), session.config.get("llm").cloned()));
    let action = if work {
        let taking_head =
            line.is_queue_run() || (text.trim().is_empty() && !session.pending_confirm);
        dispatch_work(session, line, interactive, taking_head).await
    } else {
        session.dispatch_parsed(line).await
    };
    if let Some((display, llm)) = previous {
        session.display = display;
        if llm.as_ref() != session.config.get("llm") {
            session.refresh_model_selection()?;
        }
    }
    session.persist_session_warning();
    Ok((action?, work && !assistance))
}

async fn dispatch_work(
    session: &mut ShellSession,
    line: ParsedLine<'_>,
    interactive: bool,
    taking_head: bool,
) -> Result<ShellAction, Error> {
    let queue_run = taking_head
        || session
            .queue_outcome()?
            .as_ref()
            .and_then(|outcome| outcome.get("outcome"))
            .is_some_and(|outcome| domain::is_text(Some(outcome), "started"));
    session.cancellation = crate::cancel::CancellationSource::default();
    let source = session.cancellation.clone();
    crate::shell::commands::clear_todos(&mut session.display)?;
    session.begin_phase("running")?;
    domain::put(&mut session.display, "seat", Value::Null)?;
    domain::put(&mut session.display, "worktree", Value::Null)?;
    domain::put(&mut session.display, "lastMeasuredSeat", Value::Null)?;
    let live_queue = interactive
        .then(|| std::sync::Arc::new(std::sync::Mutex::new(LiveQueue::new(session, taking_head))));
    session.live_reader = if let Some(live_queue) = &live_queue {
        LiveRunInputGuard::enter(session, live_queue.clone())?
    } else {
        None
    };
    let result = {
        let operation = session.dispatch_parsed(line);
        tokio::pin!(operation);
        tokio::select! {
            result = &mut operation => result,
            signal = tokio::signal::ctrl_c() => {
                if let Err(e) = signal {
                    eprintln!("Cannot listen for Ctrl+C: {e}");
                }
                let cancelled = source.cancel(crate::cancel::Reason::Cancelled);
                let result = operation.await;
                cancelled.and(result)
            }
        }
    };
    drop(session.live_reader.take());
    session.cancellation = crate::cancel::CancellationSource::default();
    if let Some(live_queue) = live_queue {
        live_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish(session);
    }
    let reason = source.token().reason()?;
    if result.is_err() || reason.is_some() {
        let state = if let Some(reason) = reason.filter(|_| queue_run) {
            match reason {
                crate::cancel::Reason::Cancelled => "cancelled",
                crate::cancel::Reason::TaskTimeout(_) => "failed",
            }
        } else if queue_run
            && result
                .as_ref()
                .is_err_and(|error| error.name == "PermissionDenied")
        {
            "blocked"
        } else {
            "failed"
        };
        domain::put(&mut session.display, "state", Value::string(state))?;
    } else if session.pending_permission.is_some()
        || session.pending_secret.is_some()
        || session.pending_clarification.is_some()
    {
        domain::put(&mut session.display, "state", Value::string("waiting"))?;
    } else if session.pending_confirm {
        domain::put(&mut session.display, "state", Value::string("planning"))?;
    } else if ["running", "planning", "drafting"]
        .iter()
        .any(|state| domain::is_text(session.display.get("state"), state))
    {
        domain::put(&mut session.display, "state", Value::string("idle"))?;
    }
    if let Some(reason) = reason.filter(|_| queue_run) {
        let error = reason.error();
        session.finish_queue_attempt(Err(&error))?;
    }
    source.token().check()?;
    result
}

fn emit_failure_hint(session: &mut ShellSession) {
    let Some(hint) = session.take_failure_hint() else {
        return;
    };
    let interactive = std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());
    if interactive {
        eprintln!("{}", ansi_paint(hint, "dim", session.color));
    }
}

async fn settle_repl_permission(session: &mut ShellSession) -> Result<bool, Error> {
    let result = settle_permission(session).await;
    session.persist_session_warning();
    match &result {
        Ok(allowed) => session.finish_queue_permission(Ok(*allowed))?,
        Err(error) => session.finish_queue_permission(Err(error))?,
    }
    result
}

pub fn is_local_copy_prompt(text: &str) -> Result<bool, Error> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("git init") || lower.contains("init the git") || lower.contains("worktree") {
        return Ok(false);
    }
    let cwd = std::env::current_dir().map_err(|e| Error::new("Error", e.to_string()))?;
    Ok(local_copy::Request::parse(&cwd, text.trim())?.is_some())
}

pub fn is_local_workspace_prompt(text: &str) -> Result<bool, Error> {
    let cwd = std::env::current_dir().map_err(|e| Error::new("Error", e.to_string()))?;
    Ok(crate::shell::local_tasks::Request::parse(&cwd, text.trim())?.is_some())
}

pub async fn run_prompt(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    prompt: &str,
    debug: bool,
) -> Result<String, Error> {
    if prompt.trim().is_empty() {
        return Err(Error::type_error("Supply a nonempty local prompt."));
    }

    let mut session = ShellSession::new(cwd, installation, environment, debug)?;
    session.live_output = true;
    session.verbosity = Verbosity::Quiet;
    session.statusbar = false;
    session.color = false;
    let (ShellAction::Continue(output), _) =
        submit_line(&mut session, &format!("/ask {prompt}"), false).await?
    else {
        return Err(Error::type_error(
            "This prompt requires an interactive roster session.",
        ));
    };
    if session.pending_permission.is_some() {
        print!("{output}");
        let decision = session.resolve_pending()?;
        if decision.effect == crate::shell::permissions::policy::Effect::Deny {
            session.pending_permission = None;
            return Err(Error::new(
                "PermissionDenied",
                format!("Denied: {} ({})", decision.reason, decision.source),
            ));
        }
        let choice = if decision.effect == crate::shell::permissions::policy::Effect::Allow {
            println!("Using {} permission.", decision.source);
            PermissionChoice::Once
        } else {
            permission_menu(session.pending_options()?)?
        };
        if !choice.allows() {
            return Err(Error::type_error("Denied. No action taken."));
        }
        return session.decide_permission_choice(choice).await;
    }
    if session.pending_clarification.is_some() || !session.can_drain_queue() {
        return Err(Error::new("Incomplete", output));
    }
    Ok(output)
}

pub async fn start_repl(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    debug_enabled: bool,
) -> Result<u8, Error> {
    start_repl_with_prompt(cwd, installation, environment, debug_enabled, None).await
}

pub async fn start_repl_with_prompt(
    cwd: &Path,
    installation: &Path,
    environment: &Value,
    debug_enabled: bool,
    initial: Option<&str>,
) -> Result<u8, Error> {
    use std::io::IsTerminal;
    let mut session = ShellSession::new(cwd, installation, environment, debug_enabled)?;
    session.session_persistence = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    session.live_output = true;
    session.color = color;
    let branch = clean_display(session.display.get("branch"), "-");
    let facts = banner_for_branch(cwd, installation, environment, &session.config, &branch);
    let banner = format_banner(&facts, color);
    let alternate = crate::config::environment_value(environment, "ROSTER_ALT_SCREEN")?
        .and_then(|value| value.to_utf8().ok())
        .is_some_and(|value| value == "1");
    let repo = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace");
    let _screen = ScreenGuard::enter(&format!("Roster · {repo}"), alternate)?;
    let mut stdout = std::io::stdout();
    stdout
        .write_all(banner.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|e| Error::new("Error", e.to_string()))?;

    if std::io::stdout().is_terminal() {
        match session.startup_access() {
            Ok(access) => println!("{access}"),
            Err(_) => {
                eprintln!("Access status unavailable. Check /auth status and /passkey status.")
            }
        }
        match session.startup_sessions() {
            Ok(output) => print!("{output}"),
            Err(error) => eprintln!(
                "Session history unavailable: {}",
                session.redact_text(&error.message)?
            ),
        }
        println!(
            "Describe a task or use /help.  /question read-only  /plan preview  /status progress"
        );
        println!(
            "During work: /steer NOTE  /queue ASK  /todos  /agents tree  /stop   |   /settings assist"
        );
    }
    let mut initial = initial.map(|text| format!("/ask {text}"));
    let mut prefill = None;
    let mut current_prompt = String::from("roster> ");
    loop {
        let editing_plan = session.editing_plan();
        let cols = terminal_columns();
        if !session.tray_visible {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
            let (tray_block, prompt, bar_lines) = render_tray_block(
                &session.display,
                &session.ask_queue,
                session.statusbar,
                session.debug.enabled(),
                cols,
                color,
                now_ms,
            );
            let steer_count = match session.steering_inbox.lock() {
                Ok(guard) => guard.len(),
                Err(poisoned) => poisoned.into_inner().len(),
            };
            let badge_line = format_operator_badges(
                session.attachments.len(),
                steer_count,
                session.ask_queue.len(),
                session.queue_paused,
                color,
            );
            let prompt = if session.pending_secret.is_some() {
                "Secret (input hidden, /cancel to abort): ".to_owned()
            } else if editing_plan {
                "plan> ".to_owned()
            } else {
                prompt
            };
            current_prompt = prompt.clone();
            session.bar_lines = bar_lines + usize::from(badge_line.is_some());
            session.tray_visible = true;
            let prefix = match badge_line {
                Some(line) => format!("{line}\n{tray_block}{prompt}"),
                None => format!("{tray_block}{prompt}"),
            };
            stdout
                .write_all(prefix.as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|e| Error::new("Error", e.to_string()))?;
        }

        let pastes_dir = session.session_storage_root().join("pastes");
        let Some(trimmed_line) = (if initial.is_some() {
            initial.take()
        } else {
            read_interactive_line_with_options(
                &mut stdout,
                &current_prompt,
                &session.history,
                InteractiveLineOptions {
                    secret_mode: session.pending_secret.is_some(),
                    cols,
                    cwd: &session.cwd,
                    pastes_dir: Some(&pastes_dir),
                    draft: prefill.take().as_deref(),
                },
            )?
        }) else {
            break;
        };
        if trimmed_line.trim().is_empty()
            && session
                .suppress_empty_until
                .is_some_and(|until| std::time::Instant::now() <= until)
            && session.ask_queue.is_empty()
            && !session.pending_confirm
        {
            session.suppress_empty_until = None;
            stdout
                .write_all(b"\x1b[1A\r\x1b[2K")
                .and_then(|()| stdout.write_all(current_prompt.as_bytes()))
                .and_then(|()| stdout.flush())
                .map_err(|e| Error::new("Error", e.to_string()))?;
            continue;
        }
        session.suppress_empty_until = None;
        session.tray_visible = false;
        if session.pending_secret.is_some() && color {
            let _ = stdout.write_all(b"\x1b[1A\r\x1b[2KSecret (input hidden): ********\n");
            let _ = stdout.flush();
        }
        let mut completed_work = false;
        let mut cancelled = false;
        let started = std::time::Instant::now();
        match submit_line(&mut session, &trimmed_line, true).await {
            Ok((ShellAction::Continue(out), work)) => {
                completed_work = work && !editing_plan;
                if !out.is_empty() {
                    if session.tray_visible {
                        let _ = stdout.write_all(b"\r\x1b[2K");
                        if session.bar_lines > 0 {
                            let _ = stdout.write_all(
                                format!("\x1b[{}A\r\x1b[J", session.bar_lines).as_bytes(),
                            );
                        }
                        session.tray_visible = false;
                    }
                    stdout
                        .write_all(out.as_bytes())
                        .and_then(|()| stdout.flush())
                        .map_err(|e| Error::new("Error", e.to_string()))?;
                }
            }
            Ok((ShellAction::ClearScreen, _)) => {
                session.tray_visible = false;
                stdout
                    .write_all(b"\x1b[2J\x1b[H")
                    .and_then(|()| stdout.flush())
                    .map_err(|e| Error::new("Error", e.to_string()))?;
            }
            Ok((ShellAction::Redraw, _)) => {
                if session.tray_visible {
                    let _ = stdout.write_all(b"\r\x1b[2K");
                    if session.bar_lines > 0 {
                        let _ = stdout
                            .write_all(format!("\x1b[{}A\r\x1b[J", session.bar_lines).as_bytes());
                    }
                    session.tray_visible = false;
                }
            }
            Ok((ShellAction::EditPlan(text), _)) => {
                if !std::io::stdin().is_terminal() || !stdout.is_terminal() {
                    return Err(Error::type_error(
                        "Plan editing requires an interactive terminal. No plan accepted.",
                    ));
                }
                prefill = Some(text);
                session.tray_visible = false;
                stdout
                    .write_all(b"Edit the Ask. Enter previews again; Ctrl+C then Enter cancels. No work started.\n")
                    .and_then(|()| stdout.flush())
                    .map_err(|e| Error::new("Error", e.to_string()))?;
            }
            Ok((ShellAction::RecallQueue { position, text }, _)) => {
                if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                    if let Some(index) = position
                        .checked_sub(1)
                        .filter(|index| session.ask_queue.get(*index) == Some(&text))
                    {
                        session.ask_queue.remove(index);
                        prefill = Some(text);
                        session.tray_visible = false;
                        stdout
                            .write_all(format!("Recalled queued Ask #{position} into the editor; Enter submits.\n").as_bytes())
                            .and_then(|()| stdout.flush())
                            .map_err(|e| Error::new("Error", e.to_string()))?;
                    } else {
                        eprintln!("Queued Ask changed; use /queue list before recalling.");
                    }
                } else {
                    stdout
                        .write_all(format!("Queued Ask {position}:\n{text}\nRecall requires an interactive terminal; use /queue show {position}.\n").as_bytes())
                        .and_then(|()| stdout.flush())
                        .map_err(|e| Error::new("Error", e.to_string()))?;
                }
            }
            Ok((ShellAction::PromptSecret(prompt_str), _)) => {
                session.tray_visible = false;
                stdout
                    .write_all(prompt_str.as_bytes())
                    .and_then(|()| stdout.flush())
                    .map_err(|e| Error::new("Error", e.to_string()))?;
                let Some(sec_trimmed) = read_interactive_line(
                    &mut stdout,
                    &prompt_str,
                    &session.history,
                    true,
                    cols,
                    &session.cwd,
                    None,
                )?
                else {
                    break;
                };
                match session.dispatch_line(&sec_trimmed).await {
                    Ok(ShellAction::Continue(out)) => stdout
                        .write_all(out.as_bytes())
                        .and_then(|()| stdout.flush())
                        .map_err(|e| Error::new("Error", e.to_string()))?,
                    Ok(_) => return Err(Error::type_error("Expected a secret response.")),
                    Err(error) => {
                        eprintln!("{}", session.redact_text(&error.message)?);
                        session.note_failure(&error);
                    }
                }
            }
            Ok((ShellAction::Exit, _)) => break,
            Err(err) => {
                cancelled = err.code == Some("ROSTER_CANCELLED");
                if session.tray_visible {
                    let _ = stdout.write_all(b"\r\x1b[2K");
                    if session.bar_lines > 0 {
                        let _ = stdout
                            .write_all(format!("\x1b[{}A\r\x1b[J", session.bar_lines).as_bytes());
                    }
                    session.tray_visible = false;
                }
                let mut stderr = std::io::stderr();
                let _ = stderr.write_all(format!("{}\n", err.message).as_bytes());
                let _ = stderr.flush();
            }
        }
        session.ring_if_attention(&mut stdout, started.elapsed(), cancelled);
        let settled = settle_repl_permission(&mut session).await?;
        emit_failure_hint(&mut session);
        if !settled {
            continue;
        }
        while completed_work && session.can_drain_queue() && !session.ask_queue.is_empty() {
            let Some(next_ask) = session.take_next_queued_ask(false)? else {
                break;
            };
            let remaining = session.ask_queue.len();
            let banner = format!(
                "\n[Queue] Running next queued Ask ({remaining} remaining): {}\n",
                session.redact_text(&next_ask)?
            );
            let _ = stdout.write_all(banner.as_bytes());
            let _ = stdout.flush();
            let started = std::time::Instant::now();
            let q_res = submit_line(&mut session, &format!("/ask {next_ask}"), true).await;
            match &q_res {
                Ok(_) => session.finish_queue_attempt(Ok(()))?,
                Err(error) => session.finish_queue_attempt(Err(error))?,
            }
            match q_res {
                Ok((ShellAction::Continue(out), _)) => {
                    if !out.is_empty() {
                        let _ = stdout.write_all(out.as_bytes());
                        let _ = stdout.flush();
                    }
                    session.ring_if_attention(&mut stdout, started.elapsed(), false);
                    let settled = settle_repl_permission(&mut session).await?;
                    emit_failure_hint(&mut session);
                    if !settled {
                        break;
                    }
                }
                Ok((ShellAction::Exit, _)) => {
                    session.persist_session_warning();
                    return Ok(0);
                }
                Ok(_) => {}
                Err(err) => {
                    let mut stderr = std::io::stderr();
                    let _ = stderr
                        .write_all(format!("{}\n", session.redact_text(&err.message)?).as_bytes());
                    let _ = stderr.flush();
                    session.ring_if_attention(
                        &mut stdout,
                        started.elapsed(),
                        err.code == Some("ROSTER_CANCELLED"),
                    );
                    emit_failure_hint(&mut session);
                    break;
                }
            }
        }
    }
    session.persist_session_warning();
    Ok(0)
}
