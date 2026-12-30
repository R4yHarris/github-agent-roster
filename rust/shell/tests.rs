mod controls;
mod workspace;

use crate::json::Value;
use crate::onboard::{check_app_identity, format_app_identity};
use crate::shell::observer::ShellLiveObserver;
use crate::shell::terminal::format_multiline_editor_repaint;
use crate::shell::{
    EventSink, LineEditor, ShellAction, ShellSession, canonical_command, collect_banner_facts,
    complete_command, config_setting, format_banner, format_context_readout, format_help,
    format_operator_badges, format_tray, format_usage, parse_shell_evaluation_args,
    render_tray_block, route_live_run_line, safe_history_line, wrap_narration,
};
use crate::state::{files, redaction};
use crate::{Error, MAX_SAFE_INTEGER, config};
use std::fs;
use std::path::Path;

#[test]
fn shell_commands_help_tray_usage_and_settings_preserve_contracts() -> Result<(), Error> {
    assert_eq!(canonical_command("q"), "quit");
    assert_eq!(canonical_command("undo"), "rewind");
    assert_eq!(canonical_command("qs"), "queue");
    let (completions, _) = complete_command("/qu");
    assert_eq!(completions, vec!["/question", "/queue", "/quit"]);
    let quit_help = format_help("/q").ok_or_else(|| Error::new("TestError", "help"))?;
    assert!(quit_help.contains("Aliases: /q, /exit; bare exit"));
    assert_eq!(canonical_command("exit"), "quit");
    let map_help = format_help("/map").ok_or_else(|| Error::new("TestError", "map help"))?;
    assert!(map_help.contains("Write a filename-only repo map"));
    let settings_help =
        format_help("settings").ok_or_else(|| Error::new("TestError", "settings help"))?;
    assert!(settings_help.contains("explain KEY"));
    assert!(settings_help.contains("protected keys are refused"));
    let settings_group =
        format_help("Settings").ok_or_else(|| Error::new("TestError", "settings group"))?;
    assert!(settings_group.starts_with("Commands:\nSettings\n"));
    let model_help = format_help("model").ok_or_else(|| Error::new("TestError", "model help"))?;
    assert!(model_help.starts_with("Usage: /model"));
    let model_group = format_help("Model").ok_or_else(|| Error::new("TestError", "model group"))?;
    assert!(model_group.starts_with("Commands:\nModel\n"));
    assert!(format_help("unknown-command").is_none());
    assert!(format_help("//").is_none());
    assert!(format_help("//run").is_none());
    assert_eq!(
        wrap_narration("hello world 12345678 next", 21),
        vec!["hello world 12345678", "next"]
    );
    assert!(format_context_readout(None, Some(MAX_SAFE_INTEGER + 1), None).is_err());

    let eval = parse_shell_evaluation_args(
        "roster-42-coder reject 3 n --minutes 10 --note \"Missed edge case\"",
    )?;
    assert_eq!(eval.values[1], "reject");
    assert_eq!(eval.minutes, 10);
    assert_eq!(eval.comment, "Missed edge case");
    assert!(parse_shell_evaluation_args("roster-42-coder reject 3 n --minutes 10").is_err());

    let setting = config_setting("effort", "h", Some(&Value::object(Vec::new())), None)?;
    assert_eq!(setting.field, "effort");
    assert!(
        config_setting(
            "effort",
            "https://bad.example",
            Some(&Value::object(Vec::new())),
            None
        )
        .is_err()
    );

    assert!(safe_history_line(
        "/status 42",
        Some(&Value::object(Vec::new())),
        false
    ));
    assert!(!safe_history_line(
        "/vault set TOKEN",
        Some(&Value::object(Vec::new())),
        false
    ));
    assert!(!safe_history_line(
        "export TOKEN=secret",
        Some(&Value::object(Vec::new())),
        false
    ));

    let display = Value::object(vec![
        ("issue", Value::Number(42.0)),
        ("state", Value::string("drafting")),
        ("model", Value::string("qwen")),
        ("effort", Value::string("h")),
        ("contextUsed", Value::Number(12_000.0)),
        ("contextMax", Value::Number(32_000.0)),
        ("startedAt", Value::Number(1000.0)),
    ]);
    let tray = format_tray(&display, 80, false, 66_000.0, true);
    assert!(tray.rail.contains("#42 draft"));
    assert!(tray.rail.contains("qwen h"));
    assert!(tray.rail.contains("12.0k/32.0k"));
    assert!(tray.rail.contains("1m05s*"));
    assert!(tray.detail.is_some());

    let usage = format_usage(&display, None, 66_000.0);
    assert!(usage.contains("Model: qwen\n"));
    assert!(usage.contains("Prompt tokens: 12000\n"));
    assert!(usage.contains("Effort: high\n"));
    assert!(usage.contains("Elapsed: 1m05s\n"));

    let app_missing = check_app_identity(Path::new("."), Some(&Value::object(Vec::new())))?;
    assert_eq!(app_missing.get("envPresent"), Some(&Value::Boolean(false)));
    let formatted_app = format_app_identity(&app_missing)?;
    assert!(formatted_app.contains("App env missing"));

    let mut sink = EventSink::new(200.0);
    sink.receive(
        &Value::object(vec![
            ("type", Value::string("seat-start")),
            ("seat", Value::string("coder")),
        ]),
        Some(42),
        1000.0,
    );
    assert_eq!(sink.phase(), Some("draft"));
    sink.receive(
        &Value::object(vec![
            ("type", Value::string("tool")),
            ("name", Value::string("read_file")),
            ("path", Value::string("README.md")),
        ]),
        Some(42),
        1000.0,
    );
    sink.receive(
        &Value::object(vec![
            ("type", Value::string("wrote")),
            ("path", Value::string("README.md")),
        ]),
        Some(42),
        1050.0,
    );
    sink.receive(
        &Value::object(vec![
            ("type", Value::string("seat-end")),
            ("verdict", Value::string("pass")),
        ]),
        Some(42),
        1100.0,
    );
    let events = sink.take_emitted();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].get("kind"), Some(&Value::string("phase")));
    assert_eq!(events[1].get("kind"), Some(&Value::string("tool")));
    assert_eq!(events[2].get("kind"), Some(&Value::string("verdict")));
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn shell_session_dispatcher_banner_and_tray_block_work_end_to_end() -> Result<(), Error> {
    let install = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = std::env::temp_dir().join(format!(
        "roster-shell-test-{}-{}",
        std::process::id(),
        files::nonce()?
    ));
    files::create_private_directories(&root)?;
    let env = Value::object(Vec::new());
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.config = config::defaults()?.as_value().clone();
    let facts = collect_banner_facts(&root, install, &env, &session.config);
    let banner = format_banner(&facts, false);
    assert!(banner.contains("github-agent-roster"));
    assert!(banner.contains("contracts"));

    let (block, prompt, bar_lines) = render_tray_block(
        &session.display,
        &session.ask_queue,
        true,
        false,
        80,
        false,
        1000.0,
    );
    assert_eq!(bar_lines, 3);
    assert!(block.contains("idle"));
    assert_eq!(prompt, "roster> ");

    let help_act = session.dispatch_line("/help").await?;
    assert!(matches!(help_act, ShellAction::Continue(ref s) if s.contains("Commands:\n")));
    assert!(format_help("todos").is_some_and(|help| help.starts_with("Usage: /todos [--json]")));
    assert!(
        matches!(session.dispatch_line("/todos").await?, ShellAction::Continue(s) if s.contains("No coder checklist observed"))
    );
    assert!(session.dispatch_line("/todos --clear").await.is_err());

    let status_act = session.dispatch_line("/status").await?;
    assert!(matches!(status_act, ShellAction::Continue(ref s) if s.contains("State: idle\n")));

    let eff_act = session.dispatch_line("/effort m").await?;
    assert_eq!(eff_act, ShellAction::Continue("Effort: m\n".to_owned()));

    let sb_act = session.dispatch_line("/statusbar off").await?;
    assert_eq!(
        sb_act,
        ShellAction::Continue("Status bars off.\n".to_owned())
    );
    assert!(!session.statusbar);

    let q_act = session
        .dispatch_line("/queue Add a Status section to README.md.")
        .await?;
    assert!(matches!(q_act, ShellAction::Continue(ref s) if s.contains("Queued Ask 1:")));
    let q_list = session.dispatch_line("/queue list").await?;
    assert!(
        matches!(q_list, ShellAction::Continue(ref s) if s.contains("1. Add a Status section to README.md."))
    );
    let q_clear = session.dispatch_line("/queue clear").await?;
    assert_eq!(
        q_clear,
        ShellAction::Continue("Ask queue cleared.\n".to_owned())
    );

    let long_ask = "Can we take inventory of all the command features within the roster CLI, / or otherwise to determine a feature list and then update the documentaiton and Readme.md file in the base repo so that when a user lands on the GitHub page they see all the features nad functionalities and understand how to use them. Take inventory, what is currently working or a future feature or command and then update the command and status into the readme.md file.";
    let ask_act = session.dispatch_line(long_ask).await?;
    assert!(
        matches!(ask_act, ShellAction::Continue(ref s) if s.contains("Ask kind: slice") && s.contains("Allowed files: README.md"))
    );

    let plan_act = session
        .dispatch_line("/plan Update README.md with a status table.")
        .await?;
    assert!(
        matches!(plan_act, ShellAction::Continue(ref s) if s.contains("Plan ready. Press Enter to accept and continue"))
    );
    assert!(session.pending_confirm);
    let stop_act = session.dispatch_line("/stop").await?;
    assert_eq!(
        stop_act,
        ShellAction::Continue("Run cancelled.\n".to_owned())
    );
    assert!(!session.pending_confirm);

    {
        use crate::llm::control::Observer;
        let mut obs = ShellLiveObserver::new(
            &mut session.display,
            &mut session.last_measured_seat,
            &mut session.last_finish_reason,
            &session.ask_queue,
            session.statusbar,
            session.debug.enabled(),
            false,
            false,
            &mut session.tray_visible,
            &mut session.bar_lines,
            Some(42),
        );
        obs.emit(Value::object(vec![
            ("type", Value::string("seat-start")),
            ("seat", Value::string("planner")),
        ]))
        .await?;
        obs.emit(Value::object(vec![
            ("type", Value::string("delta")),
            ("text", Value::string("## Outcome\nUpdate README.md\n")),
        ]))
        .await?;
        obs.emit(Value::object(vec![
            ("type", Value::string("usage")),
            ("input", Value::Number(1200.0)),
            ("output", Value::Number(300.0)),
        ]))
        .await?;
        obs.emit(Value::object(vec![
            ("type", Value::string("seat-end")),
            ("verdict", Value::string("pass")),
        ]))
        .await?;
    }
    assert_eq!(session.display.get("state"), Some(&Value::string("passed")));
    assert_eq!(session.display.get("seat"), Some(&Value::string("planner")));
    assert_eq!(
        session.display.get("contextUsed"),
        Some(&Value::Number(1200.0))
    );

    assert_eq!(
        session.dispatch_line("/resume").await?,
        ShellAction::Continue("No local issue runs.\n".to_owned())
    );
    assert!(session.dispatch_line("/resume 42 --invalid").await.is_err());
    let issue_wt = root.join(".worktrees").join("issue-42");
    let cp_dir = issue_wt.join(".roster").join("checkpoints").join("42");
    files::create_private_directories(&cp_dir)?;
    fs::write(
        issue_wt.join("ASSIGNMENT.md"),
        "# Assignment\n\n- Issue URL: https://github.com/example/project/issues/42\n- Issue number: 42\n- Title: Add status\n\n## Ask\n\nAdd a Status section to README.md.\n",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?;
    fs::write(
        issue_wt.join("TASK.md"),
        "# Task: Add status\n\ndifficulty: 1\ntask_class: docs\n\n## Acceptance checks\n- README has Status\n\n## Files allowed\n- `README.md`\n\n## Ask\nAdd a Status section to README.md.\n",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?;
    fs::write(
        cp_dir.join("1"),
        "{\"number\":1,\"task\":\"issue-42\",\"seat\":\"coder\",\"status\":\"before-write\",\"time\":\"2026-10-20T00:00:00.000Z\",\"ref\":\"refs/roster/checkpoints/issue-42/1\",\"tree\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"scope\":[\"README.md\"]}\n",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?;
    fs::write(
        cp_dir.join("2"),
        "{\"number\":2,\"task\":\"issue-42\",\"seat\":\"coder\",\"status\":\"verified\",\"time\":\"2026-10-20T00:05:00.000Z\",\"ref\":\"refs/roster/checkpoints/issue-42/2\",\"tree\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\",\"scope\":[\"README.md\"]}\n",
    )
    .map_err(|e| Error::new("Error", e.to_string()))?;
    let resume_list = session.dispatch_line("/resume").await?;
    assert_eq!(
        resume_list,
        ShellAction::Continue("#42 | Add status | coder | idle | issue-42\n".to_owned())
    );
    assert!(session.dispatch_line("/resume 42 --green").await.is_err());
    let snapshot = Value::object(vec![
        ("done", Value::Number(0.0)),
        ("total", Value::Number(1.0)),
        (
            "items",
            Value::Array(vec![Value::object(vec![
                ("id", Value::Number(1.0)),
                ("status", Value::string("pending")),
                ("check", Value::string("Previous run")),
            ])]),
        ),
    ]);
    super::commands::observe_todos(&mut session.display, &snapshot)?;
    let (shown, work) = super::repl::submit_line(&mut session, "/todos", false).await?;
    assert!(
        !work
            && matches!(shown, ShellAction::Continue(text) if text.contains("1. [pending] Previous run"))
    );
    assert!(
        super::repl::submit_line(&mut session, "/question", false)
            .await
            .is_err()
    );
    assert_eq!(
        session.dispatch_line("/todos --json").await?,
        ShellAction::Continue("{\"checklist\":null}\n".to_owned())
    );
    super::commands::observe_todos(&mut session.display, &snapshot)?;
    let resume_act = session.dispatch_line("/resume 42").await?;
    assert_eq!(
        session.dispatch_line("/todos --json").await?,
        ShellAction::Continue("{\"checklist\":null}\n".to_owned())
    );
    assert_eq!(
        resume_act,
        ShellAction::Continue("Resumed local issue #42 (idle).\n".to_owned())
    );
    let cp_act = session.dispatch_line("/checkpoints").await?;
    assert_eq!(
        cp_act,
        ShellAction::Continue(
            "1 | coder | before-write | 2026-10-20T00:00:00.000Z\n2 | coder | verified | 2026-10-20T00:05:00.000Z\n".to_owned()
        )
    );
    assert!(matches!(
        session.dispatch_line("/undo 1").await,
        Err(err) if err.message == "Use /undo for the latest checkpoint only."
    ));
    assert!(matches!(
        session.dispatch_line("/rewind invalid").await,
        Err(err) if err.message == "Use /rewind N."
    ));
    assert!(session.dispatch_line("/rewind 1").await.is_err());
    assert!(session.dispatch_line("/undo").await.is_err());

    assert_eq!(
        session.dispatch_line("/clear").await?,
        ShellAction::ClearScreen
    );
    assert_eq!(session.dispatch_line("/redraw").await?, ShellAction::Redraw);
    assert_eq!(session.dispatch_line("/quit").await?, ShellAction::Exit);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn cli_ux_multi_file_drop_bracketed_paste_live_steering_and_queue_work_end_to_end()
-> Result<(), Error> {
    let root = std::env::temp_dir().join(format!(
        "roster-cli-ux-test-{}-{}",
        std::process::id(),
        files::nonce()?
    ));
    files::create_private_directories(&root)?;
    let f1 = root.join("alpha file.txt");
    let f2 = root.join("beta.rs");
    fs::write(&f1, "alpha body\n").map_err(|e| Error::new("TestError", e.to_string()))?;
    fs::write(&f2, "pub fn beta() -> u32 { 42 }\n")
        .map_err(|e| Error::new("TestError", e.to_string()))?;

    let env = Value::object(vec![
        ("HOME", Value::string(&root.display().to_string())),
        ("USERPROFILE", Value::string(&root.display().to_string())),
    ]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.config = config::defaults()?.as_value().clone();

    let ps_drop = format!("& '{}' '{}'", f1.display(), f2.display());
    let drop_act = session.dispatch_line(&ps_drop).await?;
    assert!(
        matches!(drop_act, ShellAction::Continue(ref s) if s.contains("Attached #1:") && s.contains("Attached #2:")),
        "expected multi-file PowerShell drop to attach both files: {drop_act:?}"
    );
    assert_eq!(session.attachments.len(), 2);

    assert_eq!(canonical_command("attach"), "paste");
    let attach_list = session.dispatch_line("/attach list").await?;
    assert!(
        matches!(attach_list, ShellAction::Continue(ref s) if s.contains("alpha file.txt") && s.contains("beta.rs"))
    );

    let steer_act = session
        .dispatch_line("/steer Keep the public API unchanged.")
        .await?;
    assert!(
        matches!(steer_act, ShellAction::Continue(ref s) if s.contains("Queued steering note #1"))
    );
    let steer_list = session.dispatch_line("/steer list").await?;
    assert!(
        matches!(steer_list, ShellAction::Continue(ref s) if s.contains("1. Keep the public API unchanged."))
    );
    let drained = crate::seats::coder::drain_steering_notes(
        &Some(std::sync::Arc::clone(&session.steering_inbox)),
        &redaction::Config::default(),
    );
    assert_eq!(drained.len(), 1);
    assert!(
        drained[0]
            .to_utf8()?
            .contains("Allowed Files and TASK.md remain unchanged")
    );

    let live_q = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let live_steer = route_live_run_line(
        "/steer Focus on edge cases",
        &session.steering_inbox,
        &live_q,
    );
    assert!(live_steer.is_some_and(|s| s.contains("[Steer #1 queued")));
    let live_queued = route_live_run_line(
        "/queue Add unit tests for parser",
        &session.steering_inbox,
        &live_q,
    );
    assert!(live_queued.is_some_and(|s| s.contains("[Queued Ask #1")));

    let _ = session.dispatch_line("/queue First ask").await?;
    let _ = session.dispatch_line("/queue Second ask").await?;
    let mv = session.dispatch_line("/queue move 2 1").await?;
    assert!(matches!(mv, ShellAction::Continue(ref s) if s.contains("Moved queued Ask 2 -> 1")));
    assert_eq!(session.ask_queue[0], "Second ask");
    let paused = session.dispatch_line("/queue pause").await?;
    assert!(matches!(paused, ShellAction::Continue(ref s) if s.contains("Ask queue paused")));
    assert!(session.queue_paused);
    let resumed = session.dispatch_line("/queue resume").await?;
    assert!(matches!(resumed, ShellAction::Continue(ref s) if s.contains("Ask queue resumed")));
    assert!(!session.queue_paused);
    let promoted = session.dispatch_line("/queue next 2").await?;
    assert!(
        matches!(promoted, ShellAction::Continue(ref s) if s.contains("Promoted queued Ask 2 -> 1"))
    );
    assert_eq!(session.ask_queue[0], "First ask");
    let badges = format_operator_badges(2, 1, 2, true, false);
    assert_eq!(
        badges.as_deref(),
        Some("[Attachments: 2] \u{00b7} [Steer: 1 pending] \u{00b7} [Queue: 2 paused]")
    );
    assert_eq!(format_operator_badges(0, 0, 0, false, false), None);

    let pastes_dir = root.join("pastes");
    let mut editor = LineEditor::new(Vec::new(), false)
        .with_cwd(&root)
        .with_pastes_dir(&pastes_dir);
    let mut pending = Vec::new();
    let big_paste = b"\x1b[200~line1\nline2\nline3\nline4\nline5\nline6\x1b[201~";
    let _ = editor.feed_bytes(&mut pending, big_paste);
    assert!(editor.text().starts_with("[Pasted text #1: 6 lines ->"));
    let expanded = crate::attachments::expand_paste_references(&editor.text());
    assert!(expanded.contains("line1\nline2\nline3\nline4\nline5\nline6"));

    let mut ml = LineEditor::new(Vec::new(), false);
    let mut p2 = Vec::new();
    let _ = ml.feed_bytes(&mut p2, b"row1\x1b\rrow2");
    let mut prev_r = 0_usize;
    let painted = format_multiline_editor_repaint("roster> ", &ml, &mut prev_r, 80);
    assert!(painted.contains("row1\r\nrow2"));
    assert_eq!(prev_r, 1);

    let mut tab_ed = LineEditor::new(Vec::new(), false);
    let mut p3 = Vec::new();
    let _ = tab_ed.feed_bytes(&mut p3, b"/q");
    let cands = tab_ed.tab_candidates();
    assert!(cands.contains(&"/queue".to_owned()));
    assert!(cands.contains(&"/quit".to_owned()));

    let _ = fs::remove_dir_all(&root);
    Ok(())
}
