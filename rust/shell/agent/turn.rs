use super::context::compact_nlp_messages;
use super::response::synthesis_request;
use super::schema::nlp_agent_tool_definitions;
use super::tools::ToolActivity;
use crate::json::Value;
use crate::shell::ShellSession;
use crate::shell::chat::shell_chat;
use crate::{Error, domain};

fn request_messages(request: &mut Value) -> Result<&mut Vec<Value>, Error> {
    if let Value::Object(fields) = request {
        for (key, value) in fields {
            if crate::text::ascii(&key.0, "messages") {
                if let Value::Array(messages) = value {
                    return Ok(messages);
                }
            }
        }
    }
    Err(Error::type_error(
        "Agent request requires a messages array.",
    ))
}

fn message_text(message: &Value) -> Option<String> {
    message
        .get("content")
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn refuses_native_action(ask: &str, response: &str) -> bool {
    let ask = ask.to_ascii_lowercase();
    let response = response.to_ascii_lowercase();
    let action = [
        "copy",
        "move",
        "git init",
        "worktree",
        "mkdir",
        "create file",
        "edit file",
        "delete file",
    ]
    .iter()
    .any(|needle| ask.contains(needle));
    action
        && [
            "read-only workspace orchestrator",
            "i can't copy",
            "i cannot copy",
            "i can't run",
            "i cannot run",
            "i can't edit",
            "i cannot edit",
            "belongs to a coding seat",
            "needs a coding seat",
            "that needs a seat",
        ]
        .iter()
        .any(|needle| response.contains(needle))
}

fn step_phase(activity: &ToolActivity, planning_only: bool) -> &'static str {
    let last = activity
        .trace
        .last()
        .and_then(|trace| trace.split_whitespace().next());
    if planning_only {
        return match last {
            None => {
                "Planning only: choosing a first change to propose (no implementation or tests)"
            }
            Some("list_dir") => {
                "Planning only: reviewing the directory listing to choose files to inspect"
            }
            Some("read_file") => {
                "Planning only: checking the file against the Ask to propose changes and tests"
            }
            Some("search_text") => {
                "Planning only: reviewing search results for affected code and dependencies"
            }
            Some("git_inspect" | "run_check") => {
                "Planning only: reviewing Git information for changes that may affect the plan"
            }
            _ => "Planning only: checking dependencies and blockers before proposing a change",
        };
    }
    match last {
        None => "Choosing a plan of action from the Ask and repository evidence (model decision)",
        Some("list_dir") => "Reviewing the directory listing to choose what to inspect next",
        Some("read_file") => "Checking the file against the Ask before choosing the next action",
        Some("search_text") => "Reviewing search results to locate relevant code",
        Some("git_inspect") => "Reviewing the Git inspection before deciding how to proceed",
        Some("run_check") => {
            "Reviewing check output and deciding whether repair or verification is next"
        }
        Some("write_file" | "edit_file" | "write_report") => {
            "Reviewing the written change and choosing the next verification step"
        }
        Some("workspace_action") => {
            "Reviewing the workspace action result and choosing the next step"
        }
        Some("start_sdlc_delivery") => "Reviewing the native planner, coder and reviewer handoff",
        Some("run_roster_command") => "Reviewing Roster status and choosing the next step",
        _ => "Reviewing the last action and choosing the next step",
    }
}

impl ShellSession {
    fn apply_agent_steering(&mut self, messages: &mut Vec<Value>) -> Result<usize, Error> {
        let notes = crate::seats::coder::drain_steering_notes(
            &Some(self.steering_inbox.clone()),
            &self.redaction_config()?,
        );
        if !notes.is_empty() {
            self.agent_progress(&format!(
                "Applying {} operator steering note(s) to the next model decision.",
                notes.len()
            ));
            for note in &notes {
                messages.push(Value::object(vec![
                    ("role", Value::string("user")),
                    ("content", Value::String(note.clone())),
                ]));
            }
        }
        Ok(notes.len())
    }

    fn update_agent_usage(
        &mut self,
        usage: &Value,
        total_completion_tokens: &mut u64,
    ) -> Result<(), Error> {
        if let Some(pt) = domain::safe_integer(usage.get("prompt_tokens")) {
            domain::put(&mut self.display, "contextUsed", Value::Number(pt as f64))?;
        }
        if let Some(ct) = domain::safe_integer(usage.get("completion_tokens")) {
            *total_completion_tokens = total_completion_tokens.saturating_add(ct);
            domain::put(
                &mut self.display,
                "outputTokens",
                Value::Number(*total_completion_tokens as f64),
            )?;
        }
        Ok(())
    }

    pub(in crate::shell) async fn run_agentic_nlp_turn(
        &mut self,
        user_text: &str,
        planning_only: bool,
    ) -> Result<Option<String>, Error> {
        let Some(base_llm) = self.config.get("llm").cloned() else {
            return Ok(None);
        };
        if !base_llm.get("base_url").is_some_and(domain::truthy)
            || !base_llm.get("model").is_some_and(domain::truthy)
        {
            return Ok(None);
        }

        self.begin_phase(if planning_only {
            "planning"
        } else {
            "drafting"
        })?;
        self.last_ask_text = Some(user_text.to_owned());

        let llm = self.select_nlp_fleet_llm(user_text, base_llm);
        let context_max = domain::safe_integer(llm.get("context_max")).unwrap_or(131_072);

        let history_chars: usize = self
            .conversation_turns
            .iter()
            .map(|t| t.user.len() + t.tool_summary.len() + t.assistant.len())
            .sum();
        if self.conversation_turns.len() > 6 || (history_chars as u64 / 4) > (context_max / 2) {
            let _ = self.compact_conversation_history(false);
        }
        let admission = crate::llm::admission::Admission::default();
        let Some(mut chat) = shell_chat(llm.clone(), &admission, 16_384, true)? else {
            return Ok(None);
        };
        let mut transport =
            crate::llm::http::HttpTransport::new().map_err(|failure| *failure.error)?;
        let input = self.agent_input(user_text, planning_only);
        let mut request = Value::object(vec![
            (
                "messages",
                Value::Array(input.messages(&self.conversation_turns)),
            ),
            ("tools", nlp_agent_tool_definitions()),
        ]);
        let creds = self.llm_credentials(Some(&llm), Some(&chat))?;
        let mut total_completion_tokens = 0_u64;
        let mut activity = ToolActivity::default();
        let mut auto_gate_attempts = 0;
        let mut final_text = None;
        let max_turns = input.turn_limit();
        let mut follow_up = None;
        let mut step = 0;
        let token = self.cancellation.token();
        while step < max_turns {
            token.check()?;
            step += 1;
            let phase = follow_up
                .take()
                .unwrap_or_else(|| step_phase(&activity, planning_only));
            self.agent_phase(step, phase)?;
            self.apply_agent_steering(request_messages(&mut request)?)?;
            compact_nlp_messages(request_messages(&mut request)?, context_max);
            let mut obs = crate::llm::control::NoObserver;
            let (res_message, res_usage, res_finish_reason) = match self
                .await_model(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(180),
                        chat.complete(
                            &request,
                            &mut transport,
                            &mut obs,
                            &creds,
                            crate::llm::openai::CallOptions {
                                signal: Some(&token),
                                parent: None,
                                retry_command: None,
                            },
                        ),
                    ),
                    step,
                    phase,
                )
                .await
            {
                Ok(Ok(res)) => (res.message, res.usage, res.finish_reason),
                Ok(Err(failure)) if failure.truncated == Some(true) => {
                    let msg = failure
                        .partial
                        .map(|b| *b)
                        .unwrap_or_else(|| Value::object(Vec::new()));
                    (
                        msg,
                        None,
                        failure
                            .finish_reason
                            .map(Value::String)
                            .or_else(|| Some(Value::string("length"))),
                    )
                }
                Ok(Err(failure)) => {
                    token.check()?;
                    return Err(Error::new(
                        "ModelError",
                        self.redact_text(&failure.error.message)?,
                    ));
                }
                Err(_) => {
                    return Err(Error::new(
                        "ModelError",
                        "Model request timed out. Check /status and /doctor before retrying.",
                    ));
                }
            };
            token.check()?;
            if let Some(usage) = &res_usage {
                self.update_agent_usage(usage, &mut total_completion_tokens)?;
            }
            let messages = request_messages(&mut request)?;
            if let Some(calls) = res_message
                .get("tool_calls")
                .and_then(domain::items)
                .filter(|items| !items.is_empty())
            {
                let before = activity.trace.len();
                self.run_agent_tools(
                    &input,
                    &mut activity,
                    messages,
                    &res_message,
                    calls,
                    step - 1,
                )
                .await?;
                if self.pending_permission.is_some() {
                    return Ok(Some(activity.outputs.join("\n")));
                }
                if activity.trace.len() == before {
                    follow_up = Some(if planning_only {
                        "Planning only: no action ran. Choosing another source or finishing the plan"
                    } else {
                        "No action ran. Reviewing the skipped request and choosing another approach"
                    });
                }
                if activity.repeats >= 6 || step == max_turns {
                    if let Some(feedback) = self.completion_feedback(&input, &mut activity).await? {
                        return Err(Error::new("Incomplete", feedback));
                    }
                    break;
                }
                continue;
            }
            let content_opt = message_text(&res_message);
            if domain::is_text(res_finish_reason.as_ref(), "length")
                && step < max_turns
                && !(input.deliverables.is_empty()
                    && content_opt
                        .as_ref()
                        .is_some_and(|partial| partial.len() >= 400))
            {
                if let Some(partial) = content_opt {
                    messages.push(Value::object(vec![
                        ("role", Value::string("assistant")),
                        ("content", Value::string(&partial)),
                    ]));
                }
                messages.push(Value::object(vec![
                    ("role", Value::string("user")),
                    (
                        "content",
                        Value::string(if planning_only {
                            "Your response hit the output token limit. Return a shorter plan with the first change, allowed files and checks. Do not start implementation."
                        } else {
                            "Your previous response hit the output token limit (finish_reason=length) because it attempted to generate too many large files in one turn. Emit ONLY ONE write_file tool call per turn and continue with the next remaining file."
                        }),
                    ),
                ]));
                follow_up = Some(if planning_only {
                    "Planning only: continuing after the model reached its response limit"
                } else {
                    "Continuing after the model reached its response limit"
                });
                continue;
            }
            if let Some(feedback) = self.completion_feedback(&input, &mut activity).await? {
                if auto_gate_attempts >= 8 || step >= max_turns {
                    return Err(Error::new("Incomplete", feedback));
                }
                auto_gate_attempts += 1;
                activity.seen.clear();
                if let Some(ref c) = content_opt {
                    messages.push(Value::object(vec![
                        ("role", Value::string("assistant")),
                        ("content", Value::string(c)),
                    ]));
                }
                messages.push(Value::object(vec![
                    ("role", Value::string("user")),
                    ("content", Value::string(&feedback)),
                ]));
                follow_up = Some(
                    "Reviewing a missing deliverable or failed check to decide what to repair",
                );
                continue;
            }
            if let Some(ref content) = content_opt
                && refuses_native_action(user_text, content)
            {
                return Err(Error::new(
                    "Incomplete",
                    "The model declined a native workspace action that Roster supports. Use /fs or /git, or ask again with an explicit local path; no action was reported complete.",
                ));
            }
            final_text = content_opt;
            break;
        }

        if final_text.is_none()
            && (!activity.trace.is_empty()
                || !activity.files.is_empty()
                || !input.evidence.is_empty())
        {
            let phase = if planning_only {
                "Planning only: preparing the proposed first change from the available evidence"
            } else {
                "Preparing the final summary from repository evidence and tool results"
            };
            self.report_activity(None, phase)?;
            let grace_req = synthesis_request(&input, request_messages(&mut request)?);
            let mut obs = crate::llm::control::NoObserver;
            let grace_out = match self
                .await_model(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(180),
                        chat.complete(
                            &grace_req,
                            &mut transport,
                            &mut obs,
                            &creds,
                            crate::llm::openai::CallOptions {
                                signal: Some(&token),
                                parent: None,
                                retry_command: None,
                            },
                        ),
                    ),
                    step,
                    phase,
                )
                .await
            {
                Ok(Ok(res)) => Some((res.message, res.usage)),
                Ok(Err(failure)) if failure.truncated == Some(true) => {
                    failure.partial.map(|b| (*b, None))
                }
                _ => None,
            };
            if let Some((grace_msg, grace_usage)) = grace_out {
                if let Some(usage) = &grace_usage {
                    self.update_agent_usage(usage, &mut total_completion_tokens)?;
                }
                final_text = message_text(&grace_msg);
            }
        }
        token.check()?;
        self.finish_agent_turn(&input, activity, final_text)
    }
}

#[cfg(test)]
#[test]
fn shell_model_steps_explain_the_actual_phase_and_consume_operator_steering()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "roster-agent-steering-{}",
        crate::state::files::nonce()?
    ));
    crate::state::files::create_private_directories(&root)?;
    let mut session = ShellSession::new(&root, &root, &Value::object(Vec::new()), false)?;
    let mut activity = ToolActivity::default();
    assert!(step_phase(&activity, false).contains("plan of action"));
    assert!(step_phase(&activity, true).contains("Planning only"));
    activity.trace.push("list_dir src".to_owned());
    assert!(step_phase(&activity, true).contains("directory listing"));
    activity.trace.push("read_file src/main.rs".to_owned());
    assert!(step_phase(&activity, true).contains("propose changes and tests"));
    session.agent_phase(3, step_phase(&activity, true))?;
    session.report_activity(None, "Action: Reading file src/main.rs\r\nfor review")?;
    assert_eq!(session.display.get("agentStep"), Some(&Value::Number(3.0)));
    assert!(domain::is_text(
        session.display.get("agentPhase"),
        "Action: Reading file src/main.rs for review"
    ));
    activity.trace.push("run_check cargo_test".to_owned());
    assert!(step_phase(&activity, false).contains("check output"));
    session
        .steering_inbox
        .lock()
        .map_err(|_| "steering lock")?
        .push_back("Focus on the Rust backend first".to_owned());
    let mut messages = Vec::new();
    assert_eq!(session.apply_agent_steering(&mut messages)?, 1);
    assert_eq!(session.apply_agent_steering(&mut messages)?, 0);
    assert!(
        messages[0]
            .get("content")
            .and_then(Value::as_string)
            .and_then(|text| text.to_utf8().ok())
            .is_some_and(|text| text.contains("Focus on the Rust backend first"))
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn tool_batch_preserves_call_ids_and_rejects_repetition_writes_and_invalid_arguments()
-> Result<(), Box<dyn std::error::Error>> {
    use super::input::{Report, TurnInput};
    use crate::state::files;

    let root = std::env::temp_dir().join(format!("roster-tool-batch-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let mut session = ShellSession::new(&root, &root, &Value::object(vec![]), false)?;
    session.dispatch_line("/queue Keep this Ask").await?;
    let input = TurnInput {
        user_text: "show status",
        prompt: "show status".to_owned(),
        repos: Vec::new(),
        matched_repos: Vec::new(),
        evidence: String::new(),
        deliverables: Vec::new(),
        report: Report::None,
        planning_only: false,
    };
    let mut request = Value::object(vec![("messages", Value::Array(Vec::new()))]);
    let mut activity = ToolActivity::default();
    let call = |id: &str, args: &str| {
        Value::object(vec![
            ("id", Value::string(id)),
            (
                "function",
                Value::object(vec![
                    ("name", Value::string("run_roster_command")),
                    ("arguments", Value::string(args)),
                ]),
            ),
        ])
    };
    let calls = [
        call("a", r#"{"command":"/status"}"#),
        call("", r#"{"command": "/status"}"#),
        call("b", r#"{"command":"/queue clear"}"#),
        call("c", "not JSON"),
        call("d", "[]"),
        Value::object(vec![
            ("id", Value::string("e")),
            (
                "function",
                Value::object(vec![("name", Value::string("list_dir"))]),
            ),
        ]),
    ];
    session
        .run_agent_tools(
            &input,
            &mut activity,
            request_messages(&mut request)?,
            &Value::Null,
            &calls,
            0,
        )
        .await?;
    let messages = request_messages(&mut request)?;
    assert_eq!(messages.len(), calls.len() + 1);
    let normalized = messages[0]
        .get("tool_calls")
        .and_then(domain::items)
        .ok_or("missing calls")?;
    assert_eq!(normalized.len(), calls.len());
    for ((call, response), id) in normalized
        .iter()
        .zip(&messages[1..])
        .zip(["a", "call_1_2", "b", "c", "d", "e"])
    {
        assert!(domain::is_text(call.get("id"), id));
        assert!(domain::is_text(response.get("tool_call_id"), id));
    }
    assert!(message_text(&messages[1]).is_some_and(|s| s.contains("Queue: 1/16")));
    assert!(message_text(&messages[2]).is_some_and(|s| s.contains("repetition_guard")));
    assert!(message_text(&messages[3]).is_some_and(|s| s.contains("Only read-only")));
    for response in &messages[4..] {
        assert!(message_text(response).is_some_and(|s| s.contains("JSON object")));
    }
    assert_eq!(activity.trace.len(), 2);
    assert_eq!(activity.outputs.len(), 1);
    assert_eq!(session.ask_queue, ["Keep this Ask"]);
    assert!(session.pending_permission.is_none());
    let rejected = Value::object(vec![(
        "function",
        Value::object(vec![
            ("name", Value::string("start_sdlc_delivery")),
            (
                "arguments",
                Value::string(r#"{"repo":".","files_allowed":["README.md"]}"#),
            ),
        ]),
    )]);
    session
        .run_agent_tools(
            &input,
            &mut activity,
            messages,
            &Value::Null,
            &[rejected],
            1,
        )
        .await?;
    assert!(
        messages
            .last()
            .and_then(message_text)
            .is_some_and(|s| s.contains("existing Git repository"))
    );
    assert_eq!(session.cwd, root);
    assert!(session.last_ask_file.is_none());
    assert!(!root.join(".roster").join("asks").exists());
    let message_count = messages.len();
    session
        .cancellation
        .cancel(crate::cancel::Reason::Cancelled)?;
    assert!(
        session
            .run_agent_tools(&input, &mut activity, messages, &Value::Null, &calls, 2)
            .await
            .is_err()
    );
    assert_eq!(messages.len(), message_count);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn workspace_tool_requests_native_permission_instead_of_claiming_read_only()
-> Result<(), Box<dyn std::error::Error>> {
    use super::input::{Report, TurnInput};
    use crate::state::files;

    let root = std::env::temp_dir().join(format!("roster-workspace-tool-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    let mut session = ShellSession::new(&root, &root, &Value::object(Vec::new()), false)?;
    let input = TurnInput {
        user_text: "Initialize the Git repository and create a worktree",
        prompt: "Initialize Git".to_owned(),
        repos: Vec::new(),
        matched_repos: Vec::new(),
        evidence: String::new(),
        deliverables: Vec::new(),
        report: Report::None,
        planning_only: false,
    };
    let mut request = Value::object(vec![("messages", Value::Array(Vec::new()))]);
    let mut activity = ToolActivity::default();
    let call = Value::object(vec![
        ("id", Value::string("workspace")),
        (
            "function",
            Value::object(vec![
                ("name", Value::string("workspace_action")),
                (
                    "arguments",
                    Value::string(r#"{"operation":"git_init","source":"."}"#),
                ),
            ]),
        ),
    ]);
    session
        .run_agent_tools(
            &input,
            &mut activity,
            request_messages(&mut request)?,
            &Value::Null,
            &[call],
            0,
        )
        .await?;
    assert!(session.pending_permission.is_some());
    assert!(
        activity
            .outputs
            .iter()
            .any(|output| output.contains("Permission Required"))
    );
    assert!(!root.join(".git").exists());
    assert!(session.decide_permission(false).await?.contains("Denied"));
    assert!(!root.join(".git").exists());
    assert!(refuses_native_action(
        "copy the repository",
        "I'm Roster, a read-only workspace orchestrator; I can't copy"
    ));
    assert!(!refuses_native_action(
        "explain Git",
        "Git is read-only in this example"
    ));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(test)]
#[tokio::test(flavor = "current_thread")]
async fn planning_only_refuses_writes_tests_and_delivery_but_allows_repository_reads()
-> Result<(), Box<dyn std::error::Error>> {
    use super::input::{Report, TurnInput};
    use crate::state::files;

    let root = std::env::temp_dir().join(format!("roster-planning-guard-{}", files::nonce()?));
    files::create_private_directories(&root)?;
    std::fs::write(root.join("README.md"), "evidence")?;
    let mut session = ShellSession::new(&root, &root, &Value::object(Vec::new()), false)?;
    let input = TurnInput {
        user_text: "Complete the migration of the entire backend to Rust",
        prompt: "Planning only".to_owned(),
        repos: Vec::new(),
        matched_repos: Vec::new(),
        evidence: String::new(),
        deliverables: Vec::new(),
        report: Report::None,
        planning_only: true,
    };
    assert_eq!(input.turn_limit(), 16);
    let mut activity = ToolActivity::default();
    let mut messages = Vec::new();
    let calls = [
        ("write_file", r#"{"path":"README.md","content":"changed"}"#),
        ("run_check", r#"{"command":"cargo_test","repo":"."}"#),
        (
            "start_sdlc_delivery",
            r#"{"repo":".","files_allowed":["README.md"]}"#,
        ),
        (
            "workspace_action",
            r#"{"operation":"git_init","source":"."}"#,
        ),
        ("list_dir", r#"{"path":"."}"#),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, args))| {
        Value::object(vec![
            ("id", Value::string(&format!("planning-{index}"))),
            (
                "function",
                Value::object(vec![
                    ("name", Value::string(name)),
                    ("arguments", Value::string(args)),
                ]),
            ),
        ])
    })
    .collect::<Vec<_>>();
    session
        .run_agent_tools(
            &input,
            &mut activity,
            &mut messages,
            &Value::Null,
            &calls,
            0,
        )
        .await?;
    assert_eq!(std::fs::read_to_string(root.join("README.md"))?, "evidence");
    assert!(!root.join(".git").exists());
    assert!(session.pending_permission.is_none());
    assert!(session.last_ask_file.is_none());
    assert!(activity.files.is_empty());
    assert_eq!(activity.trace, ["list_dir ."]);
    for message in messages.get(1..5).ok_or("missing planning guards")? {
        assert!(message_text(message).is_some_and(|text| text.contains("planning_guard")));
    }
    assert!(
        messages
            .last()
            .and_then(message_text)
            .is_some_and(|text| text.contains("README.md"))
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}
