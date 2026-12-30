use crate::json::Value;
use crate::shell::agent::model_read_only_command;
use crate::shell::terminal::route_busy;
use crate::shell::{ShellAction, ShellHistory, ShellSession, local_copy};
use crate::state::{files, redaction};
use std::fs;

#[test]
fn translated_history_preserves_recency_bounds_and_filters_new_secrets()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-history-{}", files::nonce()?));
    files::create_private_directories(&root.join(".roster"))?;
    let env = Value::object(vec![("API_KEY", Value::string("private-example"))]);
    let mut history = ShellHistory::new(&root, Some(&env));
    let text = (0..205)
        .map(|i| format!("item {i}\r\n"))
        .collect::<String>();
    fs::write(
        history.path(),
        format!("{text}private-example\n/vault list\n"),
    )?;
    assert_eq!(history.load()?.first().map(String::as_str), Some("item 5"));
    history.record_entries(&["show status", "/status"])?;
    history.record_entries(&["show token usage", "/usage"])?;
    history.record_entries(&["show status", "/status"])?;
    let saved = crate::paths::file_information(history.path())?.identity;
    history.record_entries(&["show status", "/status"])?;
    assert_eq!(
        crate::paths::file_information(history.path())?.identity,
        saved
    );
    assert_eq!(
        history.recent(&env, 3),
        ["/usage", "show status", "/status"]
    );
    history.record("echo newly-protected", false)?;
    history.protect_credential("newly-protected")?;
    history.record_entries(&[
        "/auth set CUSTOM hidden-example",
        "/auth set\u{a0}CUSTOM hidden-example",
        "/auth \u{2009}set CUSTOM hidden-example",
        "echo newly-protected",
    ])?;
    let persisted = fs::read_to_string(history.path())?;
    assert!(!persisted.contains("newly-protected"));
    assert!(!persisted.contains("hidden-example"));
    assert!(!persisted.contains("private-example"));
    assert!(!persisted.contains("token"));
    assert_eq!(persisted.matches("show status\n/status\n").count(), 1);
    assert!(persisted.ends_with("/usage\nshow status\n/status\n"));
    assert_eq!(history.load()?, persisted.lines().collect::<Vec<_>>());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn invalid_invocation_settings_cannot_restore_default_shell_permissions()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-invalid-config-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![("ROSTER_TASK_TIMEOUT_MS", Value::string("invalid"))]);
    let error = ShellSession::new(&root, &root, &env, false)
        .err()
        .ok_or("Invalid settings were silently discarded")?;
    assert!(error.message.contains("timeout") || error.message.contains("ROSTER_TASK_TIMEOUT_MS"));
    assert!(!root.join(".roster").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn attachment_ids_survive_drops_and_shared_outputs_redact_and_honor_cancellation()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-io-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![("API_KEY", Value::string("private-example"))]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    for name in ["first.md", "second.md", "third.md"] {
        fs::write(root.join(name), "Example private-example")?;
    }
    for command in [
        "/paste first.md",
        "/paste second.md",
        "/paste drop 1",
        "/paste third.md",
    ] {
        session.dispatch_line(command).await?;
    }
    assert_eq!(
        session.attachments.iter().map(|a| a.id).collect::<Vec<_>>(),
        [2, 3]
    );
    for attachment in &session.attachments {
        let excerpt = attachment
            .text_excerpt
            .as_deref()
            .ok_or("No text excerpt")?;
        assert!(excerpt.contains("Example"));
        assert!(!excerpt.contains("private-example"));
    }
    let output = root.join("reports").join("notes.md");
    let body = session.write_text_output(&output, "Example private-example")?;
    assert!(body.ends_with('\n'));
    assert!(!body.contains("private-example"));
    assert_eq!(fs::read_to_string(&output)?, body);
    assert!(
        session
            .write_text_output(&root.join("agent-policy.yml"), "no")
            .is_err()
    );
    assert!(!root.join("agent-policy.yml").exists());
    session
        .cancellation
        .cancel(crate::cancel::Reason::Cancelled)?;
    assert!(session.write_text_output(&output, "late").is_err());
    assert_eq!(fs::read_to_string(&output)?, body);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn slash_syntax_aliases_and_clarifications_use_the_same_routing_as_execution()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-routing-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let mut session = ShellSession::new(&root, &root, &Value::object(vec![]), false)?;
    for line in ["/Status", "/status2", "//status", "/status\u{a0}--offline"] {
        let error = session
            .dispatch_line(line)
            .await
            .err()
            .ok_or("invalid command accepted")?;
        assert_eq!(error.name, "Error");
        assert_eq!(error.message, "Unknown command. /help lists commands.");
    }
    session.dispatch_line("/qs\tFirst\nSecond").await?;
    assert_eq!(session.ask_queue, ["First\nSecond"]);
    assert!(session.parse_line("/qs  run")?.starts_work(&session));
    assert!(!session.parse_line("/qs list")?.starts_work(&session));
    let direct = session.dispatch_line("/status").await?;
    assert_eq!(session.dispatch_line("/status\x0b--offline").await?, direct);
    assert!(!session.parse_line("show status")?.starts_work(&session));
    for option in [
        "--plan",
        "--confirm",
        "--unknown",
        "--merge",
        "--stage --pr",
    ] {
        let err = session
            .dispatch_line(&format!("/run 108 {option}"))
            .await
            .err()
            .ok_or("invalid issue option accepted")?;
        assert_eq!(err.name, "TypeError");
        assert!(session.last_ask_file.is_none());
        assert!(!root.join(".gitignore").exists());
    }
    session.pending_clarification = Some("Select an action".to_owned());
    assert!(session.parse_line("show status")?.starts_work(&session));
    let waiting = session.dispatch_line("/status").await?;
    assert!(
        matches!(waiting, ShellAction::Continue(ref out) if out.contains("Queue: 1/16 (waiting (clarification))"))
    );
    assert_eq!(
        session.dispatch_line("/status\x0b--offline").await?,
        waiting
    );
    assert!(session.pending_clarification.is_some());
    session.pending_secret = Some("API_KEY".to_owned());
    let raw = "\x1b[200~/qs run\x1b[201~";
    assert_eq!(session.input_text(raw), raw);
    assert!(!session.parse_line(raw)?.starts_work(&session));
    assert_eq!(session.ask_queue, ["First\nSecond"]);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn local_copy_is_one_shot_and_never_uses_queued_or_scripted_consent()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-consent-{}", files::nonce()?));
    let source = root.join("from WSL");
    let destination = root.join("Dev Drive");
    files::create_private_directories(&source.join(".git").join("objects"))?;
    fs::write(source.join(".git").join("HEAD"), "ref: refs/heads/main\n")?;
    fs::write(source.join("local.bin"), [0, 1, 255])?;
    let mut session = ShellSession::new(&root, &root, &Value::object(vec![]), false)?;
    session.dispatch_line("/queue yes").await?;
    let command = r#"copy the repository from "from WSL" to "Dev Drive" local only"#;
    let request = session.dispatch_line(command).await?;
    assert!(
        matches!(request, ShellAction::Continue(ref s) if s.contains("Permission Required") && s.contains("from WSL") && s.contains("Dev Drive"))
    );
    assert!(!session.can_drain_queue());
    assert!(!destination.exists());
    assert!(session.dispatch_line("yes").await.is_err());
    assert!(session.dispatch_line("/permissions auto").await.is_err());
    assert!(session.decide_permission(false).await?.contains("Denied"));
    let via_ask = session.dispatch_line(&format!("/ask\t{command}")).await?;
    assert_eq!(via_ask, request);
    assert!(session.decide_permission(false).await?.contains("Denied"));
    assert!(session.dispatch_line("/permissions auto").await.is_err());
    assert!(session.dispatch_line("/permissions always").await.is_err());
    assert!(
        session
            .dispatch_line(r#"/copyrepo "from WSL" fresh --yes"#)
            .await
            .is_err()
    );
    assert!(!destination.exists());
    assert_eq!(session.ask_queue, ["yes"]);
    session
        .dispatch_line(r#"/copyrepo "from WSL" "Dev Drive""#)
        .await?;
    assert!(
        session
            .decide_permission(true)
            .await?
            .contains("Copied and verified 2 files")
    );
    assert_eq!(fs::read(destination.join("local.bin"))?, [0, 1, 255]);
    assert_eq!(
        fs::read(destination.join(".git").join("HEAD"))?,
        fs::read(source.join(".git").join("HEAD"))?
    );
    assert!(session.decide_permission(true).await.is_err());
    fs::write(source.join("local.bin"), "changed")?;
    session.dispatch_line(command).await?;
    assert!(session.decide_permission(true).await.is_err());
    assert_eq!(fs::read(destination.join("local.bin"))?, [0, 1, 255]);
    assert!(
        session
            .dispatch_line(r#"/copyrepo "from WSL" "from WSL/nested""#)
            .await
            .is_err()
    );
    session
        .dispatch_line(r#"/copyrepo "from WSL" fresh"#)
        .await?;
    fs::write(source.join(".env"), "private")?;
    assert!(session.decide_permission(true).await.is_err());
    assert!(!root.join("fresh").exists());
    fs::remove_file(source.join(".env"))?;
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source.join("local.bin"), source.join("alias"))?;
        session
            .dispatch_line(r#"/copyrepo "from WSL" fresh"#)
            .await?;
        assert!(session.decide_permission(true).await.is_err());
        assert!(!root.join("fresh").exists());
        fs::remove_file(source.join("alias"))?;
    }
    let cancelled = crate::cancel::CancellationSource::default();
    cancelled.cancel(crate::cancel::Reason::Cancelled)?;
    let copy = local_copy::Request::parse(&root, r#"/copyrepo "from WSL" fresh"#)?
        .ok_or("Missing copy")?;
    assert!(copy.execute(false, &cancelled.token()).is_err());
    assert!(!root.join("fresh").exists());
    assert!(
        session
            .history
            .lines()
            .iter()
            .all(|line| !line.contains("from WSL"))
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn permission_grants_are_exact_session_scoped_and_revocable()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-permission-controls-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![
        (
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        ),
        ("HOME", Value::string(&root.to_string_lossy())),
        ("USERPROFILE", Value::string(&root.to_string_lossy())),
    ]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    let command = "/fs mkdir approved";
    assert!(
        matches!(session.dispatch_line(command).await?, ShellAction::Continue(ref out) if out.contains("3 Allow for this session") && out.contains("4 Allow permanently"))
    );
    assert!(
        session
            .decide_permission_choice(crate::shell::terminal::PermissionChoice::Permanent)
            .await?
            .contains("Recorded permanent permission")
    );
    assert!(root.join("approved").is_dir());
    let mut restarted = ShellSession::new(&root, &root, &env, false)?;
    assert!(
        matches!(restarted.dispatch_line(command).await?, ShellAction::Continue(ref out) if out.contains("Permission Granted"))
    );
    assert!(restarted.recorded_permission()?.is_some());
    assert!(
        restarted
            .decide_permission(true)
            .await?
            .contains("Directory ready")
    );
    let list = restarted.handle_permissions_command("list")?;
    assert!(list.contains("permanent"));
    let id = list
        .lines()
        .find(|line| line.contains("permanent"))
        .ok_or("missing grant")?
        .split_whitespace()
        .next()
        .ok_or("missing ID")?;
    assert!(
        restarted
            .handle_permissions_command(&format!("revoke {id}"))?
            .contains("Revoked 1")
    );
    assert!(
        matches!(restarted.dispatch_line(command).await?, ShellAction::Continue(ref out) if out.contains("Permission Required"))
    );
    assert!(restarted.decide_permission(false).await?.contains("Denied"));
    let session_command = "/fs mkdir session-approved";
    restarted.dispatch_line(session_command).await?;
    assert!(
        restarted
            .decide_permission_choice(crate::shell::terminal::PermissionChoice::Session)
            .await?
            .contains("Recorded session permission")
    );
    let mut next = ShellSession::new(&root, &root, &env, false)?;
    assert!(
        matches!(next.dispatch_line(session_command).await?, ShellAction::Continue(ref out) if out.contains("Permission Required"))
    );
    assert!(next.decide_permission(false).await?.contains("Denied"));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn live_and_idle_controls_preserve_capacity_pause_and_secrets()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-controls-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let mut session = ShellSession::new(&root, &root, &Value::object(vec![]), false)?;
    session.dispatch_line("/queue First").await?;
    session.dispatch_line("/queue pause").await?;
    assert_eq!(
        session.dispatch_line("").await?,
        ShellAction::Continue(String::new())
    );
    assert!(session.dispatch_line("/queue drop 0").await.is_err());
    assert!(session.dispatch_line("/queue run extra").await.is_err());
    assert!(session.authorize_write(&root.join(".git/config")).is_err());
    assert!(
        session
            .authorize_write(&root.join("agent-policy.yml"))
            .is_err()
    );
    assert!(!model_read_only_command("/permissions auto"));
    assert!(!model_read_only_command("/queue run"));
    assert!(!model_read_only_command("/board delete 1 --yes"));
    assert!(model_read_only_command("/status"));
    assert!(!session.parse_line("/status")?.starts_work(&session));
    assert!(!session.parse_line("/usage")?.starts_work(&session));
    assert_eq!(session.ask_queue, ["First"]);
    session.dispatch_line("/verbosity quiet").await?;
    let status = session.dispatch_line("/status").await?;
    assert!(
        matches!(status, ShellAction::Continue(ref out) if out.contains("1/16 (paused)") && out.contains("Verbosity: quiet"))
    );
    let live = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let config = redaction::Config {
        environment: Value::object(vec![("API_KEY", Value::string("private-example"))]),
        ..Default::default()
    };
    let send = |line: &str| route_busy(line, &session.steering_inbox, &live, &config, 15);
    for line in [
        "/queue private-example",
        "/steer private-example",
        "private-example",
    ] {
        assert!(send(line).is_some_and(|out| !out.contains("private-example")));
    }
    assert!(send("/queue Last").is_some_and(|s| s.contains("#16")));
    assert!(send("/queue Lost").is_some_and(|s| s.contains("full")));
    assert!(send("/status").is_some_and(|s| s.contains("16/16")));
    assert!(send("/agents show 42").is_some_and(|s| s.contains("when idle")));
    assert!(send("/processes show 42").is_some_and(|s| s.contains("when idle")));
    assert!(send("/steering typo").is_some_and(|s| s.contains("Busy")));
    assert!(
        session
            .steering_inbox
            .lock()
            .map_err(|_| "lock")?
            .is_empty()
    );
    assert_eq!(*live.lock().map_err(|_| "lock")?, ["Last"]);
    for _ in 0..16 {
        assert!(send("/steer stay in scope").is_some_and(|out| out.contains("next coder turn")));
    }
    assert!(send("overflow").is_some_and(|out| out.contains("full")));
    assert!(send("/steer clear").is_some_and(|out| out.contains("cleared")));
    session.dispatch_line("/queue resume").await?;
    session.pending_clarification = Some("Missing file scope".to_owned());
    session.dispatch_line("/status").await?;
    assert!(session.dispatch_line("/queue run").await.is_err());
    assert_eq!(session.ask_queue, ["First"]);
    assert!(!session.can_drain_queue());
    session.pending_clarification = None;
    session.pending_secret = Some("API_KEY".to_owned());
    assert!(!session.can_drain_queue());
    assert!(!session.parse_line("secret")?.starts_work(&session));
    session.pending_secret = None;
    assert!(session.can_drain_queue());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn next_generation_queue_and_steering_controls_are_bounded_and_nonexecuting()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-nextgen-controls-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![("API_KEY", Value::string("private-example"))]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.dispatch_line("/queue First ask").await?;
    session.dispatch_line("/queue Second ask").await?;
    session.dispatch_line("/queue edit 2 Revised ask").await?;
    session.dispatch_line("/queue duplicate 1").await?;
    assert_eq!(session.ask_queue, ["First ask", "Revised ask", "First ask"]);
    let shown = session.dispatch_line("/queue show 2").await?;
    assert!(matches!(shown, ShellAction::Continue(ref text) if text.contains("Revised ask")));
    let json = session.dispatch_line("/queue list --json").await?;
    let ShellAction::Continue(json) = json else {
        return Err("Queue JSON did not return text".into());
    };
    let parsed = crate::json::parse(&crate::text::Text::from(json.trim()))?;
    assert_eq!(parsed.get("paused"), Some(&Value::Boolean(false)));
    assert_eq!(
        parsed
            .get("asks")
            .and_then(crate::domain::items)
            .map(<[Value]>::len),
        Some(3)
    );
    let recalled = session.dispatch_line("/queue recall 2").await?;
    assert_eq!(
        recalled,
        ShellAction::RecallQueue {
            position: 2,
            text: "Revised ask".to_owned(),
        }
    );
    assert_eq!(session.ask_queue.len(), 3);
    assert!(session.dispatch_line("/queue edit 0 no").await.is_err());
    assert!(
        session
            .dispatch_line("/queue edit 1 private-example")
            .await
            .is_err()
    );
    session.pending_confirm = true;
    assert!(session.dispatch_line("/queue recall 1").await.is_err());
    assert_eq!(session.ask_queue.len(), 3);
    session.pending_confirm = false;
    for index in 4..=16 {
        session
            .dispatch_line(&format!("/queue Capacity {index}"))
            .await?;
    }
    assert!(session.dispatch_line("/queue duplicate 1").await.is_err());
    assert_eq!(session.ask_queue.len(), 16);
    session.dispatch_line("/steer First note").await?;
    session.dispatch_line("/steer Second note").await?;
    session.dispatch_line("/steer edit 2 Revised note").await?;
    let shown = session.dispatch_line("/steer show 2").await?;
    assert!(matches!(shown, ShellAction::Continue(ref text) if text.contains("Revised note")));
    session.dispatch_line("/steer drop 1").await?;
    let json = session.dispatch_line("/steer list --json").await?;
    let ShellAction::Continue(json) = json else {
        return Err("Steering JSON did not return text".into());
    };
    let parsed = crate::json::parse(&crate::text::Text::from(json.trim()))?;
    assert_eq!(
        parsed
            .get("notes")
            .and_then(crate::domain::items)
            .map(<[Value]>::len),
        Some(1)
    );
    assert!(
        session
            .dispatch_line("/steer edit 1 private-example")
            .await
            .is_err()
    );
    let live = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let redaction = redaction::Config::default();
    assert!(
        route_busy(
            "/queue edit 1 changed",
            &session.steering_inbox,
            &live,
            &redaction,
            0,
        )
        .is_some_and(|text| text.contains("when idle"))
    );
    assert!(
        route_busy(
            "/steer drop 1",
            &session.steering_inbox,
            &live,
            &redaction,
            0,
        )
        .is_some_and(|text| text.contains("when idle"))
    );
    assert!(live.lock().map_err(|_| "live queue lock")?.is_empty());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn idle_ask_controls_never_become_live_notes_or_queued_text()
-> Result<(), Box<dyn std::error::Error>> {
    let inbox = crate::seats::coder::new_steering_inbox();
    inbox
        .lock()
        .map_err(|_| "lock")?
        .push_back("Keep".to_owned());
    let live = std::sync::Arc::new(std::sync::Mutex::new(vec!["First".to_owned()]));
    for line in [
        "/ask --turns",
        "/ask --turn 1 --json",
        "/ask --reuse 1",
        "/ask --reuse 1 --steer",
        "/queue steer 1",
        "/qs steer 1",
        "q:steer 1",
        "/steer queue 1",
        "/steer queue",
    ] {
        assert!(!model_read_only_command(line));
        assert!(route_busy(line, &inbox, &live, &redaction::Config::default(), 0).is_some());
        assert_eq!(*live.lock().map_err(|_| "lock")?, ["First"], "{line}");
        assert_eq!(*inbox.lock().map_err(|_| "lock")?, ["Keep"], "{line}");
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn agents_settings_and_history_views_are_safe_read_only_snapshots()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-nextgen-views-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![("API_KEY", Value::string("private-example"))]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session
        .history
        .record_entries(&["/queue first", "/status", "/queue second"])?;
    let history = session.dispatch_line("/history search queue").await?;
    assert!(
        matches!(history, ShellAction::Continue(ref text) if text.contains("1. /queue second") && text.contains("2. /queue first"))
    );
    let secret_search = session
        .dispatch_line("/history search private-example")
        .await?;
    assert!(
        matches!(secret_search, ShellAction::Continue(ref text) if !text.contains("private-example"))
    );
    session.display = Value::object(vec![
        ("busy", Value::Boolean(true)),
        ("seat", Value::string("coder")),
        ("state", Value::string("drafting")),
        ("model", Value::string("served-model")),
        (
            "lastQueueOutcome",
            Value::object(vec![
                ("outcome", Value::string("completed")),
                ("text", Value::string("private-example")),
            ]),
        ),
        (
            "waves",
            Value::Array(vec![Value::object(vec![
                ("issue", Value::Number(42.0)),
                ("wave", Value::Number(2.0)),
                ("seat", Value::string("reviewer")),
                ("state", Value::string("waiting")),
                ("model", Value::string("child-model")),
            ])]),
        ),
    ]);
    session.last_measured_seat = Some(Value::object(vec![("seat", Value::string("planner"))]));
    let agents = session.dispatch_line("/agents tree").await?;
    assert!(
        matches!(agents, ShellAction::Continue(ref text) if text.contains("planner -> coder -> reviewer") && text.contains("#42 wave:2") && text.contains("Last queue outcome: completed") && !text.contains("private-example"))
    );
    session.queue_paused = true;
    let json = session.dispatch_line("/processes --json").await?;
    let ShellAction::Continue(json) = json else {
        return Err("Agents JSON did not return text".into());
    };
    let parsed = crate::json::parse(&crate::text::Text::from(json.trim()))?;
    assert_eq!(parsed.get("active"), Some(&Value::Boolean(true)));
    assert_eq!(parsed.get("seat"), Some(&Value::string("coder")));
    assert_eq!(parsed.get("lastSeat"), Some(&Value::string("planner")));
    let queue = parsed.get("queue").ok_or("missing queue snapshot")?;
    assert_eq!(queue.get("readiness"), Some(&Value::string("paused")));
    assert_eq!(
        queue
            .get("lastOutcome")
            .and_then(|outcome| outcome.get("outcome")),
        Some(&Value::string("completed"))
    );
    assert!(!json.contains("private-example"));
    assert_eq!(
        parsed
            .get("children")
            .and_then(crate::domain::items)
            .map(<[Value]>::len),
        Some(1)
    );
    let settings = session.dispatch_line("/settings").await?;
    assert!(
        matches!(settings, ShellAction::Continue(ref text) if text.contains("Settings (effective session values)") && text.contains("Permission mode: prompt"))
    );
    let json = session.dispatch_line("/settings --json").await?;
    let ShellAction::Continue(json) = json else {
        return Err("Settings JSON did not return text".into());
    };
    let parsed = crate::json::parse(&crate::text::Text::from(json.trim()))?;
    assert_eq!(parsed.get("permissionMode"), Some(&Value::string("prompt")));
    assert!(!json.contains("private-example"));
    assert!(model_read_only_command("/agents tree --json"));
    assert!(model_read_only_command("/agents show 42"));
    assert!(model_read_only_command("/processes show 42 --json"));
    assert!(!model_read_only_command("/agents show 0"));
    assert!(!model_read_only_command("/agents show 42 --json extra"));
    assert!(!model_read_only_command("/agents show 42\n"));
    assert!(model_read_only_command("/settings status --json"));
    assert!(model_read_only_command("/history search queue"));
    assert!(model_read_only_command("/queue show 2"));
    assert!(!model_read_only_command("/queue edit 2 changed"));
    assert!(!model_read_only_command("/settings set effort h"));
    assert_eq!(
        crate::shell::translation::translate_natural_language_command("show agents"),
        Some("/agents".to_owned())
    );
    assert_eq!(
        crate::shell::translation::translate_natural_language_command("show settings"),
        Some("/settings".to_owned())
    );
    assert_eq!(
        crate::shell::translation::translate_natural_language_command("search history for queue"),
        Some("/history search queue".to_owned())
    );
    assert!(
        session
            .dispatch_line("/settings set openshell.enabled true")
            .await
            .is_err()
    );
    assert!(!root.join(".roster").join("config.yml").exists());
    fs::remove_dir_all(root)?;
    Ok(())
}
