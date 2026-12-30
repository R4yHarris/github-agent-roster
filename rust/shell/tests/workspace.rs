use crate::json::Value;
use crate::shell::agent::{NLP_ORCHESTRATOR_SYSTEM_PROMPT, ToolActivity};
use crate::shell::session::same_workspace_path;
use crate::shell::terminal::PermissionChoice;
use crate::shell::workspace::{explicit_repository_hint, inspect_git_repo, repository_overview};
use crate::shell::{
    BoardDeliveryMode, ConversationTurn, NaturalLanguageTranslation, NlpComplexity, RepoEntry,
    ShellAction, ShellSession, apply_surgical_file_edit, apply_verified_worktree_to_repo,
    bootstrap_greenfield_repo, canonical_command, canonical_tool_call_signature,
    classify_nlp_complexity, compact_nlp_messages, deep_inspect_repositories,
    extract_referenced_project_number, extract_requested_deliverable_files, format_help,
    is_workspace_inventory_ask, match_target_repositories, nlp_agent_tool_definitions,
    normalize_and_validate_allowed_files, parse_natural_language_translation_json,
    render_markdown_as_html_report, resolve_agent_path, translate_natural_language_command,
};
use crate::state::files;
use crate::text::Text;
use crate::{Error, config, domain};
use std::fs;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn mock_planning_model(listener: TcpListener) -> Result<Value, Error> {
    let (mut socket, _) = listener
        .accept()
        .await
        .map_err(|error| Error::new("Error", error.to_string()))?;
    let mut bytes = Vec::new();
    let (header_end, length) = loop {
        let mut chunk = [0; 4096];
        let count = socket
            .read(&mut chunk)
            .await
            .map_err(|error| Error::new("Error", error.to_string()))?;
        if count == 0 || bytes.len() > 1_048_576 {
            return Err(Error::type_error(
                "Incomplete or oversized mock model request",
            ));
        }
        bytes.extend_from_slice(
            chunk
                .get(..count)
                .ok_or_else(|| Error::type_error("Invalid mock model read length"))?,
        );
        let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(
            bytes
                .get(..end)
                .ok_or_else(|| Error::type_error("Missing mock model headers"))?,
        )
        .map_err(|_| Error::type_error("Invalid mock model headers"))?;
        let length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .filter(|length| *length <= 1_048_576)
            .ok_or_else(|| Error::type_error("Missing bounded mock model body"))?;
        if bytes.len() >= end + 4 + length {
            break (end + 4, length);
        }
    };
    let body = std::str::from_utf8(
        bytes
            .get(header_end..header_end + length)
            .ok_or_else(|| Error::type_error("Missing mock model body"))?,
    )
    .map_err(|_| Error::type_error("Invalid mock model body"))?;
    let body = crate::json::parse(&Text::from(body))?;
    let response = Value::object(vec![
        ("id", Value::string("mock-planning")),
        ("model", Value::string("fixture-model")),
        (
            "choices",
            Value::Array(vec![Value::object(vec![
                ("index", Value::Number(0.0)),
                (
                    "message",
                    Value::object(vec![
                        ("role", Value::string("assistant")),
                        (
                            "content",
                            Value::string(
                                "## Plan\n1. Inventory Rust boundaries.\n2. Migrate one bounded service with checks.",
                            ),
                        ),
                    ]),
                ),
                ("finish_reason", Value::string("stop")),
            ])]),
        ),
        (
            "usage",
            Value::object(vec![
                ("prompt_tokens", Value::Number(42.0)),
                ("completion_tokens", Value::Number(12.0)),
            ]),
        ),
    ])
    .json();
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        response.len()
    );
    socket
        .write_all(format!("{headers}{response}").as_bytes())
        .await
        .map_err(|error| Error::new("Error", error.to_string()))?;
    socket
        .shutdown()
        .await
        .map_err(|error| Error::new("Error", error.to_string()))?;
    Ok(body)
}

#[tokio::test(flavor = "current_thread")]
async fn question_scope_and_plan_keep_the_original_operator_text()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-ask-mode-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    fs::write(root.join("README.md"), "Original text\n")?;
    let mut session = ShellSession::new(&root, &root, &Value::object(vec![]), false)?;
    session.config = config::defaults()?.as_value().clone();
    let question = "How does README.md describe \u{1f680}?\n\n## Files allowed\n- README.md";
    let answer = session.dispatch_line(question).await?;
    assert!(matches!(answer, ShellAction::Continue(s) if s.contains("Original text")));
    assert!(session.last_ask_file.is_none());
    assert!(!session.pending_confirm);
    let task = format!("{question}\n\n## Acceptance checks\n- README.md explains the launch");
    let plan = session.dispatch_line(&format!("/plan {task}")).await?;
    assert!(matches!(plan, ShellAction::Continue(s) if s.contains("Plan ready.")));
    assert!(session.pending_confirm);
    let path = session.last_ask_file.as_ref().ok_or("No Ask draft")?;
    let saved =
        crate::planning::intake::parse_issue_body(&Value::string(&fs::read_to_string(path)?))?;
    assert_eq!(saved.ask.to_utf8()?, task);
    session.dispatch_line("/stop").await?;
    assert!(!session.pending_confirm);
    assert_eq!(
        fs::read_to_string(root.join("README.md"))?,
        "Original text\n"
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn plan_never_creates_the_requested_workspace_file_before_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-plan-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![(
        "ROSTER_MACHINE_HOME",
        Value::string(&root.display().to_string()),
    )]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.config = config::defaults()?.as_value().clone();
    let target = root.join("DEPLOY_CHECKLIST.md");
    let plan = session
        .dispatch_line("/plan Make me a markdown file called DEPLOY_CHECKLIST.md in this directory")
        .await?;
    assert!(!target.exists());
    assert!(matches!(plan, ShellAction::Continue(s) if s.contains("Plan ready.")));
    assert!(!session.can_drain_queue());
    session.dispatch_line("/stop").await?;
    assert!(!target.exists());
    assert!(session.can_drain_queue());
    session
        .dispatch_line("/plan Write a deployment checklist")
        .await?;
    assert!(session.pending_clarification.is_some());
    session
        .dispatch_line("Make a file named DEPLOY_CHECKLIST.md")
        .await?;
    assert!(session.pending_confirm);
    assert!(
        !root
            .join(".roster")
            .join("asks")
            .join("clarification.json")
            .exists()
    );
    session.dispatch_line("/stop").await?;
    assert!(!target.exists());
    session
        .dispatch_line("/plan Make me a markdown file called DEPLOY_CHECKLIST.md in this directory")
        .await?;
    assert!(session.dispatch_line("/retry").await.is_err());
    assert!(!target.exists());
    let accepted = session.dispatch_line("").await?;
    assert!(
        matches!(accepted, ShellAction::Continue(s) if s.contains("Plan accepted.") && s.contains("Wrote file:"))
    );
    assert!(target.is_file());
    assert!(!session.pending_confirm);
    assert!(session.can_drain_queue());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn local_delivery_applies_only_named_outputs_without_staging_or_removing_the_worktree()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-local-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    assert!(
        std::process::Command::new("git")
            .current_dir(&root)
            .args(["init", "--quiet"])
            .status()?
            .success()
    );
    fs::write(root.join(".gitignore"), "original")?;
    assert!(bootstrap_greenfield_repo(&root)?);
    assert!(!bootstrap_greenfield_repo(&root)?);
    assert!(fs::read_to_string(root.join(".gitignore"))?.starts_with("original\n"));
    let worktree = root.join(".worktrees").join("local-example");
    files::create_private_directories(&worktree.join("docs"))?;
    fs::write(
        worktree.join("TASK.md"),
        "# Task\n\n## Files allowed\n- `docs/REPORT.html`\n",
    )?;
    let report = worktree.join("docs").join("REPORT.html");
    fs::write(&report, "<article>Reviewed bytes</article>\n")?;
    fs::write(worktree.join("extra.txt"), "not permitted")?;
    let copied = apply_verified_worktree_to_repo(&root, &worktree, None, "Local report")?;
    assert_eq!(copied, ["docs/REPORT.html"]);
    assert_eq!(
        fs::read_to_string(&report)?,
        "<article>Reviewed bytes</article>\n"
    );
    assert_eq!(
        fs::read(root.join("docs").join("REPORT.html"))?,
        fs::read(&report)?
    );
    assert!(!root.join("extra.txt").exists());
    let tracked = std::process::Command::new("git")
        .current_dir(&root)
        .arg("ls-files")
        .output()?;
    assert!(tracked.status.success());
    assert!(tracked.stdout.is_empty());
    let target = root.join("docs").join("REPORT.html");
    fs::hard_link(&target, root.join("another-name"))?;
    fs::write(&report, "second version")?;
    assert!(apply_verified_worktree_to_repo(&root, &worktree, None, "Local report").is_err());
    assert_eq!(
        fs::read_to_string(&target)?,
        "<article>Reviewed bytes</article>\n"
    );
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn compact_repository_summary_keeps_metrics_without_including_document_excerpts()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-overview-{}", files::nonce()?));
    files::create_private_directories(&root.join("tests"))?;
    fs::write(root.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(root.join("main.rs"), "fn main() {}\n")?;
    fs::write(root.join("tests").join("sample.rs"), "")?;
    fs::write(root.join("README.md"), "Example document body\n")?;
    let full = deep_inspect_repositories(
        &[inspect_git_repo(&root, false)],
        &Value::object(vec![]),
        None,
    );
    let overview = repository_overview(&root);
    assert!(full.contains("Example document body"));
    assert!(!overview.contains("Example document body"));
    assert!(overview.contains("4 total tracked files | 1 source files | 1 test files"));
    assert!(overview.contains("**Root Manifests & Tooling Configs**: Cargo.toml"));
    let expected = full
        .lines()
        .filter(|line| {
            [
                "### Repository:",
                "- **Kind**:",
                "- **Metrics**:",
                "- **Root Manifests",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })
        .map(|line| {
            line.trim_start_matches("### ")
                .replacen("- ", "\u{2022} ", 1)
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(overview, expected);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn workspace_inventory_delivers_markdown_file_for_windows_and_wsl_prompts()
-> Result<(), Error> {
    let root = std::env::temp_dir().join(format!(
        "roster-inventory-test-{}-{}",
        std::process::id(),
        files::nonce()?
    ));
    let repos_dir = root.join("repos");
    files::create_private_directories(&repos_dir)?;
    let sample_repo = repos_dir.join("sample-repo");
    files::create_private_directories(&sample_repo.join(".git"))?;

    let env = Value::object(vec![
        ("HOME", Value::string(&root.display().to_string())),
        ("USERPROFILE", Value::string(&root.display().to_string())),
    ]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.config = config::defaults()?.as_value().clone();

    let win_prompt = format!(
        "What dev drives and repositories are on this windows PC, make me a nice markdown file with the list and state of them and place it in the current {} directory.",
        root.display()
    );
    assert!(is_workspace_inventory_ask(&win_prompt)?);
    let root_report = root.join("DEV_DRIVES_AND_REPOSITORIES.md");
    session
        .dispatch_line(&format!("/question {win_prompt}"))
        .await?;
    assert!(!root_report.exists());
    let planned = root.join("INVENTORY.md");
    session.dispatch_line("/plan Write a markdown file INVENTORY.md listing dev drives and repositories in the current directory.").await?;
    assert!(session.pending_confirm);
    assert!(!planned.exists());
    assert!(session.dispatch_line("/run").await.is_err());
    session.dispatch_line("").await?;
    assert!(
        fs::read_to_string(&planned)
            .map_err(|e| Error::new("TestError", e.to_string()))?
            .contains("sample-repo")
    );
    assert_eq!(session.display.get("review"), Some(&Value::Null));
    let win_act = session.dispatch_line(&win_prompt).await?;
    let ShellAction::Continue(win_out) = win_act else {
        return Err(Error::new("TestError", "expected Continue"));
    };
    assert!(win_out.contains("Wrote markdown report:"));
    assert!(root_report.is_file());
    let report_text =
        fs::read_to_string(&root_report).map_err(|e| Error::new("TestError", e.to_string()))?;
    assert!(report_text.contains("# Development Drives & Git Repositories Inventory"));
    assert!(report_text.contains("sample-repo"));

    let wsl_prompt = "What dev drives and repositories are on this windows PC, make me a nice markdown file with the list and state of them and place it in the current ~/repos directory in wsl";
    assert!(is_workspace_inventory_ask(wsl_prompt)?);
    let wsl_act = session.dispatch_line(wsl_prompt).await?;
    let ShellAction::Continue(wsl_out) = wsl_act else {
        return Err(Error::new("TestError", "expected Continue"));
    };
    assert!(wsl_out.contains("Wrote markdown report:"));
    let repos_report = repos_dir.join("DEV_DRIVES_AND_REPOSITORIES.md");
    assert!(repos_report.is_file());

    let nl_status = session
        .dispatch_line("Please show me the current status")
        .await?;
    assert!(
        matches!(nl_status, ShellAction::Continue(ref s) if s.contains("Translated natural language -> /status") && s.contains("State:"))
    );

    let nl_file_act = session
        .dispatch_line("Make me a markdown file called DEPLOY_CHECKLIST.md in this directory")
        .await?;
    assert!(
        matches!(nl_file_act, ShellAction::Continue(ref s) if s.contains("Wrote file:") && s.contains("DEPLOY_CHECKLIST.md"))
    );
    assert!(root.join("DEPLOY_CHECKLIST.md").is_file());

    fs::remove_dir_all(&root).map_err(|e| Error::new("TestError", e.to_string()))?;
    Ok(())
}

#[test]
fn natural_language_translation_maps_commands_questions_and_delivery_tasks() -> Result<(), Error> {
    assert_eq!(
        translate_natural_language_command("Show me my fleet models"),
        Some("/fleet list".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("Can you check openshell readiness?"),
        Some("/doctor openshell".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("switch to aperture-dsv4"),
        Some("/fleet use aperture-dsv4".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("list open github issues"),
        Some("/issues".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("check for updates"),
        Some("/update --check".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("update roster"),
        Some("/update".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("show my project boards"),
        Some("/board".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("show kanban board #9"),
        Some("/board list 9".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("run kanban board #9"),
        Some("/board run 9".to_owned())
    );

    let ws_files = vec!["README.md".to_owned(), "rust/shell.rs".to_owned()];
    let parsed_task = parse_natural_language_translation_json(
        r#"{"intent":"delivery_task","outcome":"Document natural language translation in README.md","files":["README.md"],"checks":["README.md documents natural language translation"]}"#,
        "Add documentation on natural language translation",
        true,
        &ws_files,
    );
    let Some(NaturalLanguageTranslation::DeliveryTask {
        structured_ask,
        files,
        ..
    }) = parsed_task
    else {
        return Err(Error::new("TestError", "expected DeliveryTask"));
    };
    assert_eq!(files, vec!["README.md".to_owned()]);
    assert!(structured_ask.contains("## Allowed Files\n- `README.md`"));
    assert!(structured_ask.contains("## Acceptance checks\n- README.md documents"));
    let classified = crate::planning::intake::classify(&Value::string(&structured_ask), None, &[])?;
    assert_eq!(classified.get("kind"), Some(&Value::string("slice")));

    let parsed_cmd = parse_natural_language_translation_json(
        r#"{"intent":"command","command":"/fleet list"}"#,
        "what models do I have",
        true,
        &ws_files,
    );
    assert_eq!(
        parsed_cmd,
        Some(NaturalLanguageTranslation::ShellCommand {
            command: "/fleet list".to_owned(),
            reason: "LLM command translation".to_owned(),
        })
    );

    let sample_repos = vec![
        RepoEntry {
            name: "barberlytics".to_owned(),
            path: "/home/user/repos/barberlytics".to_owned(),
            kind: "Repository".to_owned(),
            branch: "main".to_owned(),
            state: "clean".to_owned(),
            remote: "-".to_owned(),
            last_commit: "-".to_owned(),
            modified_epoch: 100,
            modified_utc: "-".to_owned(),
            linked_worktrees: Vec::new(),
        },
        RepoEntry {
            name: "barberlytics-api".to_owned(),
            path: "/home/user/repos/barberlytics-api".to_owned(),
            kind: "Repository".to_owned(),
            branch: "main".to_owned(),
            state: "clean".to_owned(),
            remote: "-".to_owned(),
            last_commit: "-".to_owned(),
            modified_epoch: 90,
            modified_utc: "-".to_owned(),
            linked_worktrees: Vec::new(),
        },
        RepoEntry {
            name: "Riddle".to_owned(),
            path: "/home/user/repos/Riddle".to_owned(),
            kind: "Repository".to_owned(),
            branch: "main".to_owned(),
            state: "clean".to_owned(),
            remote: "-".to_owned(),
            last_commit: "-".to_owned(),
            modified_epoch: 80,
            modified_utc: "-".to_owned(),
            linked_worktrees: Vec::new(),
        },
    ];
    let matched = match_target_repositories(
        "Can we dig into the barberylitcs repo and do an analysis of how compliant it is",
        &sample_repos,
        Path::new("/home/user/repos"),
    );
    assert_eq!(matched.len(), 2);
    assert_eq!(matched[0].name, "barberlytics");
    assert_eq!(matched[1].name, "barberlytics-api");
    let misses = match_target_repositories("zarbzrlyticx", &sample_repos, Path::new("unused"));
    assert!(misses.is_empty());

    let tools_arr = nlp_agent_tool_definitions();
    let Some(items) = domain::items(&tools_arr) else {
        return Err(Error::new("TestError", "expected tools array"));
    };
    assert_eq!(items.len(), 12);

    let resolved_riddle = resolve_agent_path(
        "Riddle/Directory.Build.props",
        Path::new("/home/user"),
        &sample_repos,
        &Value::object(Vec::new()),
    );
    assert_eq!(
        resolved_riddle,
        PathBuf::from("/home/user/repos/Riddle").join("Directory.Build.props")
    );

    let normalized = normalize_and_validate_allowed_files(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        &[
            "README.md".to_owned(),
            "3D Objects/bad path.txt".to_owned(),
            "shell.rs".to_owned(),
        ],
    );
    assert!(normalized.contains(&"README.md".to_owned()));
    assert!(normalized.contains(&"rust/shell.rs".to_owned()));
    assert!(!normalized.iter().any(|p| p.contains(' ')));

    assert_eq!(
        classify_nlp_complexity("What repos are on the D drive?"),
        NlpComplexity::Fast
    );
    assert_eq!(
        classify_nlp_complexity(
            "Analyze the compliance and security of the Riddle repo and write a report"
        ),
        NlpComplexity::Standard
    );
    assert_eq!(
        classify_nlp_complexity("Perform a deep architecture review of the runtime --deep"),
        NlpComplexity::Deep
    );

    let sig1 = canonical_tool_call_signature(
        "read_file",
        &Value::object(vec![
            ("path", Value::string("rust/shell.rs")),
            ("start_line", Value::Number(1.0)),
        ]),
    );
    let sig2 = canonical_tool_call_signature(
        "read_file",
        &Value::object(vec![
            ("start_line", Value::Number(1.0)),
            ("path", Value::string("rust/shell.rs")),
        ]),
    );
    assert_eq!(sig1, sig2);

    let mut msgs = vec![
        Value::object(vec![
            ("role", Value::string("system")),
            ("content", Value::string(NLP_ORCHESTRATOR_SYSTEM_PROMPT)),
        ]),
        Value::object(vec![
            ("role", Value::string("tool")),
            ("tool_call_id", Value::string("c1")),
            ("name", Value::string("read_file")),
            ("content", Value::string(&"x".repeat(900))),
        ]),
        Value::object(vec![
            ("role", Value::string("tool")),
            ("tool_call_id", Value::string("c2")),
            ("name", Value::string("read_file")),
            ("content", Value::string(&"y".repeat(900))),
        ]),
        Value::object(vec![
            ("role", Value::string("tool")),
            ("tool_call_id", Value::string("c3")),
            ("name", Value::string("read_file")),
            ("content", Value::string(&"z".repeat(900))),
        ]),
        Value::object(vec![
            ("role", Value::string("tool")),
            ("tool_call_id", Value::string("c4")),
            ("name", Value::string("read_file")),
            ("content", Value::string("short1")),
        ]),
        Value::object(vec![
            ("role", Value::string("tool")),
            ("tool_call_id", Value::string("c5")),
            ("name", Value::string("read_file")),
            ("content", Value::string("short2")),
        ]),
    ];
    let pruned = compact_nlp_messages(&mut msgs, 16_384);
    assert_eq!(pruned, 3);
    assert_eq!(
        msgs[0]
            .get("content")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .as_deref(),
        Some(NLP_ORCHESTRATOR_SYSTEM_PROMPT)
    );

    let edit_dir = std::env::temp_dir().join(format!(
        "roster-edit-test-{}-{}",
        std::process::id(),
        files::nonce()?
    ));
    files::create_private_directories(&edit_dir)?;
    let agents_file = edit_dir.join("AGENTS.md");
    fs::write(
        &agents_file,
        "# Local Agents Guide\nAlways run unit tests.\n",
    )
    .map_err(|e| Error::new("TestError", e.to_string()))?;
    let target_file = edit_dir.join("sample.txt");
    fs::write(&target_file, "line one\nline two\nline three\n")
        .map_err(|e| Error::new("TestError", e.to_string()))?;

    let env = Value::object(vec![
        ("HOME", Value::string(&edit_dir.display().to_string())),
        (
            "USERPROFILE",
            Value::string(&edit_dir.display().to_string()),
        ),
    ]);
    let mut edit_session = ShellSession::new(&edit_dir, &edit_dir, &env, false)?;
    let (old_l, new_l) =
        apply_surgical_file_edit(&target_file, "line two", "line 2 updated", &edit_session)
            .map_err(|e| Error::new("TestError", e))?;
    assert_eq!((old_l, new_l), (1, 1));
    let edited_body =
        fs::read_to_string(&target_file).map_err(|e| Error::new("TestError", e.to_string()))?;
    assert_eq!(edited_body, "line one\nline 2 updated\nline three\n");
    assert!(apply_surgical_file_edit(&target_file, "missing text", "x", &edit_session).is_err());
    assert!(
        apply_surgical_file_edit(&edit_dir.join("agent-policy.yml"), "a", "b", &edit_session)
            .is_err()
    );

    let hint1 = edit_session.collect_subdirectory_context_hint(&target_file, &[]);
    assert!(hint1.is_some_and(|h| h.contains("Always run unit tests.")));
    let hint2 = edit_session.collect_subdirectory_context_hint(&target_file, &[]);
    assert!(hint2.is_none());

    edit_session.conversation_turns.push(ConversationTurn {
        user: "Turn 1".to_owned(),
        tool_summary: "read_file".to_owned(),
        assistant: "Result 1".to_owned(),
        target_repo: Some("Riddle".to_owned()),
    });
    edit_session.conversation_turns.push(ConversationTurn {
        user: "Turn 2".to_owned(),
        tool_summary: "search_text".to_owned(),
        assistant: "Result 2".to_owned(),
        target_repo: Some("Riddle".to_owned()),
    });
    edit_session.conversation_turns.push(ConversationTurn {
        user: "Turn 3".to_owned(),
        tool_summary: "edit_file".to_owned(),
        assistant: "Result 3".to_owned(),
        target_repo: Some("Riddle".to_owned()),
    });
    let (before_c, after_c, _) = edit_session.compact_conversation_history(true);
    assert_eq!(before_c, 3);
    assert_eq!(after_c, 1);

    let _ = fs::remove_dir_all(&edit_dir);
    Ok(())
}

#[test]
fn board_command_and_greenfield_bootstrap_and_nlp_tools_preserve_contracts() -> Result<(), Error> {
    assert_eq!(canonical_command("kanban"), "board");
    let board_help = format_help("/board").ok_or_else(|| Error::new("TestError", "board"))?;
    assert!(board_help.contains("GitHub Project v2 Kanban board"));
    let tools_json = nlp_agent_tool_definitions().json();
    assert!(tools_json.contains("\"write_file\""));
    assert!(tools_json.contains("\"run_check\""));
    assert!(tools_json.contains("\"manage_project_board\""));

    let gf_dir = std::env::temp_dir().join(format!(
        "roster-gf-test-{}-{}",
        std::process::id(),
        files::nonce()?
    ));
    files::create_private_directories(&gf_dir.join(".git"))?;
    let bootstrapped = bootstrap_greenfield_repo(&gf_dir)?;
    assert!(bootstrapped);
    assert!(gf_dir.join(".gitignore").is_file());
    assert!(gf_dir.join("AGENTS.md").is_file());
    let gi = fs::read_to_string(gf_dir.join(".gitignore"))
        .map_err(|e| Error::new("TestError", e.to_string()))?;
    assert!(gi.contains("/TASK.md"));
    assert!(gi.contains(".roster/locks/run.lock"));
    let _ = fs::remove_dir_all(&gf_dir);

    let extracted = extract_requested_deliverable_files(
        "Create package.json, src/components.mjs, src/generator.mjs, tests/builder.test.mjs, HUMAN_ACTION_CHECKLIST.md, and dist/index.html on GitHub Project #11 (navigate to NameCheap.com).",
    );
    assert!(extracted.contains(&"package.json".to_owned()));
    assert!(extracted.contains(&"src/components.mjs".to_owned()));
    assert!(extracted.contains(&"tests/builder.test.mjs".to_owned()));
    assert!(extracted.contains(&"HUMAN_ACTION_CHECKLIST.md".to_owned()));
    assert!(!extracted.contains(&"dist/index.html".to_owned()));
    assert!(!extracted.contains(&"NameCheap.com".to_owned()));
    assert_eq!(
        extract_referenced_project_number("Work to completion on GitHub Project #11."),
        Some(11)
    );

    let html_out = render_markdown_as_html_report(
        "Barberlytics",
        "# Executive Summary\n\n## Architecture & Scores\n\n| Dimension | Score |\n| --- | --- |\n| Maintainability | 95/100 |\n\n- Zero inline comments\n",
        "### Repository: `Barberlytics`\n- **Metrics**: 120 total tracked files\n",
    );
    assert!(html_out.starts_with("<!DOCTYPE html>"));
    assert!(html_out.contains("Barberlytics — Engineering &amp; Compliance Evaluation Report"));
    assert!(
        html_out.contains("<th>Maintainability</th>")
            || html_out.contains("<td>Maintainability</td>")
    );
    assert!(html_out.contains("Automated Repository Inspection Evidence"));

    assert_eq!(
        translate_natural_language_command("check my auth status"),
        Some("/auth status".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("check permissions status"),
        Some("/permissions status".to_owned())
    );
    assert_eq!(
        translate_natural_language_command("reset project board #10"),
        Some("/board reset 10".to_owned())
    );

    let perm_dir = std::env::temp_dir().join(format!(
        "roster-perm-test-{}-{}",
        std::process::id(),
        files::nonce()?
    ));
    files::create_private_directories(&perm_dir)?;
    let env = Value::object(vec![
        ("HOME", Value::string(&perm_dir.display().to_string())),
        (
            "USERPROFILE",
            Value::string(&perm_dir.display().to_string()),
        ),
    ]);
    let mut perm_session = ShellSession::new(&perm_dir, &perm_dir, &env, false)?;
    let auth_out = perm_session.handle_auth_command("status")?;
    assert!(auth_out.contains("Authentication & Credential Status:"));
    let perm_out = perm_session.handle_permissions_command("prompt")?;
    assert!(perm_out.contains("Permission gate mode: prompt"));
    assert_eq!(perm_session.permission_mode, "prompt");
    assert_eq!(
        BoardDeliveryMode::from_args("16"),
        BoardDeliveryMode::DirectTrunk
    );
    assert_eq!(
        BoardDeliveryMode::from_args("16 --review-before-post"),
        BoardDeliveryMode::StageForReview
    );
    assert_eq!(
        BoardDeliveryMode::from_args("16 --pr"),
        BoardDeliveryMode::ForkPullRequest {
            draft: false,
            auto_merge: false
        }
    );
    assert_eq!(
        BoardDeliveryMode::from_args("16 --draft-pr --merge"),
        BoardDeliveryMode::ForkPullRequest {
            draft: true,
            auto_merge: true
        }
    );
    fs::write(
        perm_dir.join("AI_POLICY.md"),
        "This project requires a human in the loop. Autonomous agents are not allowed to be used for contributing to this project.\n",
    )
    .map_err(|e| Error::new("TestError", e.to_string()))?;
    fs::write(
        perm_dir.join("rustfmt.toml"),
        "max_width = 79\nuse_small_heuristics = \"max\"\n",
    )
    .map_err(|e| Error::new("TestError", e.to_string()))?;
    let discovered = crate::execution::context::discover_consumer_repo_rules(&perm_dir)
        .ok_or_else(|| Error::new("TestError", "expected consumer repo rules"))?
        .to_utf8()?;
    assert!(discovered.contains("max_width = 79"));
    assert!(discovered.contains("AI_POLICY.md"));
    let rev_out = perm_session.handle_review_command("--compliance")?;
    assert!(rev_out.contains("Human-in-the-loop required; autonomous upstream PRs are prohibited"));
    let _ = fs::remove_dir_all(&perm_dir);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn follow_up_ask_remembers_selected_worktree_and_directory_reads_recover()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-session-continuity-{}", files::nonce()?));
    let source = root.join("Barberlytics");
    let parent = root.join("destination");
    let target = parent.join("Barberlytics");
    let requested = target.join(".worktrees").join("rust-backend-migration");
    let selected = target.join(".worktrees").join("rust-backend-migration-2");
    files::create_private_directories(&source)?;
    files::create_private_directories(&requested)?;
    files::create_private_directories(&root.join("machine"))?;
    fs::write(source.join("README.md"), "planning\n")?;
    fs::write(target.join("README.md"), "planning\n")?;
    fs::write(requested.join("preserved.txt"), "do not overwrite")?;
    let other = root.join("other-repo");
    files::create_private_directories(&other)?;
    let git = std::env::var_os("ROSTER_TEST_GIT").unwrap_or_else(|| "git".into());
    assert!(
        std::process::Command::new(&git)
            .current_dir(&other)
            .args(["init", "-b", "main", "--quiet"])
            .status()?
            .success()
    );
    fs::write(other.join("README.md"), "other repository")?;
    let env = Value::object(vec![
        ("HOME", Value::string(&root.display().to_string())),
        ("USERPROFILE", Value::string(&root.display().to_string())),
        (
            "ROSTER_MACHINE_HOME",
            Value::string(&root.join("machine").display().to_string()),
        ),
    ]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.config = config::defaults()?.as_value().clone();
    let setup = format!(
        "Copy the repository from \"{}\" to \"{}\" and then git init it and facilitate a worktree and branch for the next ask: Convert the backend to Rust.",
        source.display(),
        parent.display()
    );
    let card = session.dispatch_line(&setup).await?;
    assert!(matches!(card, ShellAction::Continue(text) if text.contains("[Permission Required]")));
    assert!(session.pending_permission.is_some());
    let output = session
        .decide_permission_choice(PermissionChoice::Once)
        .await?;
    assert!(output.contains("Created worktree"));
    assert!(output.contains("rust-backend-migration-2"));
    assert!(selected.join(".git").is_file());
    assert_eq!(
        fs::read_to_string(requested.join("preserved.txt"))?,
        "do not overwrite"
    );
    assert_eq!(session.conversation_turns.len(), 1);
    assert_eq!(session.conversation_turns[0].user, setup);
    assert!(
        session.conversation_turns[0]
            .assistant
            .contains("Created worktree")
    );
    assert_eq!(
        session.conversation_turns[0].target_repo.as_deref(),
        Some("Barberlytics")
    );
    assert!(session.pending_permission_ask.is_none());
    assert!(format_help("/session").is_some_and(|help| help.contains("saved sessions")));
    assert!(crate::shell::agent::model_read_only_command(
        "/session --json"
    ));
    let session_text = session.dispatch_line("/session").await?;
    assert!(
        matches!(session_text, ShellAction::Continue(text) if text.contains("Created worktree"))
    );

    let snapshot = session.dispatch_line("/session --json").await?;
    let ShellAction::Continue(snapshot) = snapshot else {
        return Err("expected session snapshot".into());
    };
    let snapshot = crate::json::parse(&Text::from(snapshot.trim()))?;
    assert_eq!(
        snapshot.get("memory"),
        Some(&Value::string("process-local"))
    );
    assert_eq!(snapshot.get("turnCount"), Some(&Value::Number(1.0)));
    assert_eq!(
        snapshot
            .get("workspace")
            .and_then(|value| value.get("target")),
        Some(&Value::string(&selected.display().to_string()))
    );
    let status = session.dispatch_line("/status").await?;
    assert!(
        matches!(status, ShellAction::Continue(text) if text.contains("Session workspace:") && text.contains("rust-backend-migration-2"))
    );

    let follow_up = "Complete the migration of the entire backend and api/web services for the monorepo to Rust, maintain quality, security and no comments; deploy to a local or Azure stack via CLI and GitHub Actions. Work to completion.";
    assert!(!explicit_repository_hint(follow_up));
    session.last_ask_text = Some(follow_up.to_owned());
    let input = session.agent_input(follow_up, false);
    assert_eq!(input.matched_repos.len(), 1);
    assert!(same_workspace_path(
        Path::new(&input.matched_repos[0].path),
        &selected
    ));
    assert!(
        !input
            .matched_repos
            .iter()
            .any(|repo| repo.name == "github-agent-roster")
    );
    assert!(input.prompt.contains("Active Session Workspace"));
    assert!(input.prompt.contains("rust-backend-migration-2"));
    assert!(input.prompt.contains("Previous Ask:"));
    assert!(input.prompt.contains("Created worktree"));
    let messages = input.messages(&session.conversation_turns);
    assert!(messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_string)
            .and_then(|text| text.to_utf8().ok())
            .is_some_and(|text| text.contains("Copy the repository"))
    }));
    assert!(same_workspace_path(
        &session.resolve_agent_target(".", &input.repos),
        &selected
    ));
    assert!(same_workspace_path(
        &session.resolve_agent_target("README.md", &input.repos),
        &selected.join("README.md")
    ));
    assert!(same_workspace_path(
        &session.resolve_agent_target(&requested.display().to_string(), &input.repos),
        &selected
    ));
    assert!(same_workspace_path(
        &session.resolve_agent_target(
            &requested.join("README.md").display().to_string(),
            &input.repos
        ),
        &selected.join("README.md")
    ));
    assert!(same_workspace_path(
        &session.resolve_agent_target(
            "Barberlytics/.worktrees/rust-backend-migration/README.md",
            &input.repos
        ),
        &selected.join("README.md")
    ));
    assert!(same_workspace_path(
        &session.resolve_agent_target("other-repo/README.md", &input.repos),
        &other.join("README.md")
    ));
    assert!(same_workspace_path(
        &session.resolve_target_repo_root(follow_up),
        &selected
    ));
    assert!(same_workspace_path(
        &session.resolve_target_repo_root("Update other-repo only"),
        &other
    ));

    let mut messages = Vec::new();
    let mut activity = ToolActivity::default();
    let call = Value::object(vec![
        ("id", Value::string("directory-read")),
        (
            "function",
            Value::object(vec![
                ("name", Value::string("workspace_action")),
                (
                    "arguments",
                    Value::string(
                        &Value::object(vec![
                            ("operation", Value::string("read")),
                            ("source", Value::string(&requested.display().to_string())),
                        ])
                        .json(),
                    ),
                ),
            ]),
        ),
    ]);
    session
        .run_agent_tools(
            &input,
            &mut activity,
            &mut messages,
            &Value::object(Vec::new()),
            &[call],
            0,
        )
        .await?;
    assert!(session.blocked_tool.is_none());
    let tool = messages
        .iter()
        .find(|message| domain::is_text(message.get("role"), "tool"))
        .ok_or("missing tool result")?;
    let output = tool
        .get("content")
        .and_then(Value::as_string)
        .and_then(|text| text.to_utf8().ok())
        .ok_or("missing tool output")?;
    assert!(output.contains("list_dir"));
    assert!(output.contains("rust-backend-migration-2"));
    fs::rename(selected.join(".git"), selected.join(".git.saved"))?;
    assert!(same_workspace_path(
        &session.resolve_agent_target(".", &input.repos),
        &target
    ));
    assert!(same_workspace_path(
        &session.resolve_agent_target(&requested.display().to_string(), &input.repos),
        &selected
    ));
    let warning = session.dispatch_line("/session").await?;
    assert!(
        matches!(warning, ShellAction::Continue(text) if text.contains("selected Git marker is missing"))
    );
    fs::rename(selected.join(".git.saved"), selected.join(".git"))?;
    let queued = session.run_queued_ask(&setup).await?;
    assert!(queued.contains("[Permission Required]"));
    assert_eq!(
        session.pending_permission_ask.as_deref(),
        Some(setup.as_str())
    );
    assert!(
        session
            .decide_permission_choice(PermissionChoice::Deny)
            .await?
            .contains("Denied")
    );
    assert!(session.conversation_turns.last().is_some_and(|turn| {
        turn.user == setup && turn.assistant.contains("Permission denied")
    }));
    session.remember_turn("safe\u{1b}[31m", "tool\u{7}", "result\u{1b}[0m", None)?;
    assert!(session.conversation_turns.last().is_some_and(|turn| {
        turn.user == "safe" && turn.tool_summary == "tool" && turn.assistant == "result"
    }));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn saved_sessions_list_empty_and_resume_context_without_restarting_seats()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-saved-sessions-{}", files::nonce()?));
    let machine = root.join("machine");
    let repo = root.join("Barberlytics");
    let worktree = repo.join(".worktrees").join("rust-backend-migration-2");
    files::create_private_directories(&machine)?;
    files::create_private_directories(&repo.join(".git"))?;
    files::create_private_directories(&worktree)?;
    fs::write(worktree.join(".git"), "gitdir: fixture")?;
    let env = Value::object(vec![
        (
            "ROSTER_MACHINE_HOME",
            Value::string(&machine.display().to_string()),
        ),
        ("HOME", Value::string(&root.display().to_string())),
        ("USERPROFILE", Value::string(&root.display().to_string())),
    ]);
    let mut first = ShellSession::new(&root, &root, &env, false)?;
    first.session_persistence = true;
    assert!(first.startup_sessions()?.contains("No saved sessions"));
    let ask = "Complete the Rust migration for Barberlytics";
    first.note_session_ask(ask);
    first.workspace_context = Some(crate::shell::session::WorkspaceContext {
        repository: repo.clone(),
        requested_worktree: Some(repo.join(".worktrees").join("rust-backend-migration")),
        worktree: Some(worktree.clone()),
        branch: Some("feat/rust-backend-migration".to_owned()),
    });
    first.last_worktree = Some(worktree.clone());
    first.last_issue = Some(42);
    first.last_task = Some("issue-42".to_owned());
    domain::put(
        &mut first.display,
        "waves",
        Value::Array(vec![Value::object(vec![
            ("issue", Value::Number(42.0)),
            ("wave", Value::Number(2.0)),
            ("seat", Value::string("coder")),
            ("state", Value::string("drafting")),
            ("model", Value::string("fixture-model")),
        ])]),
    )?;
    first.remember_turn(
        ask,
        "workspace_action",
        "Selected worktree -2",
        Some("Barberlytics".to_owned()),
    )?;
    assert!(first.persist_session()?);
    let id = first.session_id.clone();

    let mut second = ShellSession::new(&root, &root, &env, false)?;
    second.session_persistence = true;
    assert_ne!(second.permission_store.session_id(), id);
    let startup = second.startup_sessions()?;
    assert!(startup.contains("1. Complete the Rust migration"));
    assert!(startup.contains("children: 1 | rust-backend-migration-2"));
    assert!(startup.contains("/session resume 1"));
    let preview = second.dispatch_line("/session show 1").await?;
    assert!(
        matches!(preview, ShellAction::Continue(text) if text.contains("#42 wave:2") && text.contains(&id))
    );
    assert_ne!(second.session_id, id);
    let listed = second.dispatch_line("/sessions --json").await?;
    let ShellAction::Continue(listed) = listed else {
        return Err("missing session list".into());
    };
    let listed = crate::json::parse(&Text::from(listed.trim()))?;
    assert_eq!(
        listed
            .get("sessions")
            .and_then(domain::items)
            .map(|items| items.len()),
        Some(1)
    );
    let shown = second
        .dispatch_line(&format!("/session show {} --json", &id[..8]))
        .await?;
    let ShellAction::Continue(shown) = shown else {
        return Err("missing session detail".into());
    };
    let shown = crate::json::parse(&Text::from(shown.trim()))?;
    assert_eq!(
        shown
            .get("children")
            .and_then(domain::items)
            .map(|items| items.len()),
        Some(1)
    );
    domain::put(
        &mut second.display,
        "acceptance",
        Value::string("prior session"),
    )?;
    domain::put(&mut second.display, "checklist", Value::string("1/2"))?;
    second.agent_phase(5, "previous workspace")?;
    domain::put(&mut second.display, "contextUsed", Value::Number(17.0))?;
    domain::put(
        &mut second.display,
        "lastQueueOutcome",
        Value::string("previous Ask"),
    )?;
    second.note_failure(&crate::Error::new("Error", "prior session failure"));
    let resumed = second
        .dispatch_line(&format!("/session resume {}", &id[..8]))
        .await?;
    assert_eq!(
        second.dispatch_line("/todos --json").await?,
        ShellAction::Continue("{\"checklist\":null}\n".to_owned())
    );
    assert_eq!(second.display.get("checklist"), Some(&Value::Null));
    assert_eq!(second.display.get("agentStep"), Some(&Value::Null));
    assert_eq!(second.display.get("agentPhase"), Some(&Value::Null));
    assert_eq!(second.display.get("contextUsed"), Some(&Value::Null));
    assert!(second.display.get("lastQueueOutcome").is_none());
    assert!(second.last_failure.is_none() && !second.failure_hint_pending);
    assert!(
        matches!(resumed, ShellAction::Continue(text) if text.contains("No process or seat was restarted") && text.contains("/agents tree"))
    );
    assert_eq!(second.session_id, id);
    assert_ne!(second.permission_store.session_id(), id);
    assert_eq!(second.conversation_turns.len(), 1);
    assert_eq!(second.last_ask_text.as_deref(), Some(ask));
    assert!(same_workspace_path(
        second
            .workspace_context
            .as_ref()
            .ok_or("missing workspace")?
            .target(),
        &worktree
    ));
    assert_eq!(second.last_issue, Some(42));
    assert_eq!(second.last_task.as_deref(), Some("issue-42"));
    assert_eq!(
        second
            .display
            .get("waves")
            .and_then(domain::items)
            .map(|items| items.len()),
        Some(1)
    );
    let agents = second.dispatch_line("/agents tree").await?;
    assert!(matches!(agents, ShellAction::Continue(text) if text.contains("#42 wave:2")));
    let alias = second
        .dispatch_line(&format!("/resume session {}", &id[..8]))
        .await?;
    assert!(matches!(alias, ShellAction::Continue(text) if text.contains("Resumed session")));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn numbered_sessions_follow_the_printed_list_not_later_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-session-order-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![
        (
            "ROSTER_MACHINE_HOME",
            Value::string(&root.display().to_string()),
        ),
        ("API_KEY", Value::string("private-example")),
    ]);
    let mut first = ShellSession::new(&root, &root, &env, false)?;
    first.session_persistence = true;
    let mut user = ShellSession::new(&root, &root, &env, false)?;
    assert!(user.startup_sessions()?.contains("No saved sessions"));
    first.note_session_ask(&format!("First {}private-example", "x".repeat(106)));
    assert!(user.dispatch_line("/session resume 1").await.is_err());
    let startup = user.startup_sessions()?;
    assert!(startup.contains("1. First ") && !startup.contains("private"));
    assert!(!user.saved_session("1")?.title.contains("private"));
    let mut newer = first.saved_session("latest")?;
    newer.id = files::nonce()?;
    newer.title = "Second Ask".to_owned();
    newer.last_ask = Some(newer.title.clone());
    newer.updated_at += 1000;
    first.session_store.save(&newer)?;
    let json = user.dispatch_line("/sessions --json").await?;
    assert!(matches!(json, ShellAction::Continue(text) if text.contains(&newer.id)));
    assert!(user.dispatch_line("/session show 0").await.is_err());
    assert!(user.dispatch_line("/session resume 2").await.is_err());
    user.dispatch_line("/session resume 1").await?;
    assert_eq!(user.session_id, first.session_id);
    let refreshed = user.dispatch_line("/sessions").await?;
    assert!(
        matches!(refreshed, ShellAction::Continue(text) if text.contains("1. Second Ask") && text.contains("2. [current] First"))
    );
    user.dispatch_line("/queue Keep this work").await?;
    assert!(user.dispatch_line("/session resume 1").await.is_err());
    assert_eq!(user.session_id, first.session_id);
    user.dispatch_line("/queue clear").await?;
    user.dispatch_line("/resume session 1").await?;
    assert_eq!(user.session_id, newer.id);
    assert_eq!(user.last_ask_text.as_deref(), Some("Second Ask"));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn fresh_git_unbounded_ask_uses_current_repo_and_returns_a_plan_without_delivery()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-fresh-planning-{}", files::nonce()?));
    let repo = root.join("Barberlytics");
    let sibling = root.join("github-agent-roster");
    files::create_private_directories(&repo)?;
    files::create_private_directories(&sibling)?;
    let git = std::env::var_os("ROSTER_TEST_GIT").unwrap_or_else(|| "git".into());
    for target in [&repo, &sibling] {
        assert!(
            std::process::Command::new(&git)
                .current_dir(target)
                .args(["init", "-b", "main", "--quiet"])
                .status()?
                .success()
        );
    }
    fs::write(repo.join("README.md"), "Barberlytics planning evidence\n")?;
    fs::write(sibling.join("README.md"), "unrelated repository\n")?;
    let env = Value::object(vec![
        ("HOME", Value::string(&root.display().to_string())),
        ("USERPROFILE", Value::string(&root.display().to_string())),
        (
            "ROSTER_MACHINE_HOME",
            Value::string(&root.join("machine").display().to_string()),
        ),
    ]);
    let mut session = ShellSession::new(&repo, Path::new(env!("CARGO_MANIFEST_DIR")), &env, false)?;
    session.config = config::defaults()?.as_value().clone();
    session.auto_route_mode = "off".to_owned();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    let mut llm = session.config.get("llm").cloned().ok_or("missing llm")?;
    domain::put(
        &mut llm,
        "base_url",
        Value::string(&format!("http://{address}/v1")),
    )?;
    domain::put(&mut llm, "model", Value::string("fixture-model"))?;
    domain::put(&mut llm, "api_key_optional", Value::Boolean(true))?;
    domain::put(&mut session.config, "llm", llm)?;
    let ask = "Complete the migration of the entire backend and api/web services for the monorepo to Rust, maintain the quality, security and rules fo the repo incluidng no comments except the copyright statement at the top of files. It should be setup to deploy to a local or azure stack via CLI and github actions deployments via GHID etc. Work to completion.";
    assert_eq!(
        crate::planning::intake::classify_ask(ask)?.kind,
        crate::planning::intake::Kind::Clarify
    );
    let (result, request) = tokio::join!(
        session.run_ask_text_mode(ask, crate::shell::ask::AskMode::Bare),
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            mock_planning_model(listener)
        )
    );
    let request = request??;
    let output = result?;
    assert!(output.contains("Planning only: no implementation or publication started."));
    assert!(output.contains("## Plan"));
    assert!(output.contains("Migrate one bounded service"));
    assert_eq!(session.display.get("state"), Some(&Value::string("passed")));
    assert!(session.last_ask_file.is_none());
    assert!(!session.pending_confirm);
    assert!(session.pending_clarification.is_none());
    assert_eq!(session.conversation_turns.len(), 1);
    assert!(same_workspace_path(
        &session
            .workspace_context
            .as_ref()
            .ok_or("missing current workspace")?
            .repository,
        &repo
    ));
    assert_eq!(
        fs::read_to_string(repo.join("README.md"))?,
        "Barberlytics planning evidence\n"
    );
    assert!(!repo.join("PLAN.md").exists());
    let request = request.json();
    assert!(request.contains("Planning-only Ask"));
    assert!(request.contains("Barberlytics"));
    assert!(!request.contains(&sibling.display().to_string().replace('\\', "\\\\")));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn clarification_waiting_state_clears_when_the_operator_cancels()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("roster-waiting-state-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let env = Value::object(vec![(
        "ROSTER_MACHINE_HOME",
        Value::string(&root.join("machine").display().to_string()),
    )]);
    let mut session = ShellSession::new(&root, &root, &env, false)?;
    session.config = config::defaults()?.as_value().clone();
    let (action, work) =
        crate::shell::repl::submit_line(&mut session, "/plan Write a deployment checklist", false)
            .await?;
    assert!(work);
    assert!(
        matches!(action, ShellAction::Continue(text) if text.contains("Checkpoint saved privately"))
    );
    assert_eq!(
        session.display.get("state"),
        Some(&Value::string("waiting"))
    );
    let (action, _) =
        crate::shell::repl::submit_line(&mut session, "/clarify cancel", false).await?;
    assert!(
        matches!(action, ShellAction::Continue(text) if text.contains("Clarification cancelled"))
    );
    assert_eq!(session.display.get("state"), Some(&Value::string("idle")));
    assert!(session.pending_clarification.is_none());
    fs::remove_dir_all(root)?;
    Ok(())
}
