use crate::Error;
use crate::json::Value;
use crate::shell::diagnosis::{ASK_LIMIT, Category, EVIDENCE_LIMIT, FailureRecord};
use crate::shell::{ShellAction, ShellSession};
use std::time::Duration;

const NO_FAILURE: &str = "No failures recorded in this session.";
const RESOLVED_LINE: &str = "A later Ask succeeded; this failure may be resolved.";
const NO_MESSAGE: &str = "(no message recorded)";

struct Report {
    category: Category,
    error_name: &'static str,
    error_code: Option<&'static str>,
    ask: String,
    evidence: String,
    age: Duration,
    resolved: bool,
}

fn format_age(age: Duration) -> String {
    let seconds = age.as_secs();
    match seconds {
        0..60 => format!("{seconds} s ago"),
        60..3600 => format!("{} min ago", seconds / 60),
        _ => format!("{} h ago", seconds / 3600),
    }
}

fn render_text(report: &Report) -> String {
    let mut out = format!(
        "Last failure: {} ({}) {}\n",
        report.category.label(),
        report.error_name,
        format_age(report.age)
    );
    if !report.ask.is_empty() {
        out.push_str(&format!("Ask: {}\n", report.ask));
    }
    out.push_str(&format!("Cause: {}\n", report.category.cause()));
    out.push_str(&format!("Evidence: {}\n", report.evidence));
    out.push_str("Next:\n");
    for (index, step) in report.category.next().iter().enumerate() {
        out.push_str(&format!("  {}. {step}\n", index + 1));
    }
    if report.resolved {
        out.push_str(RESOLVED_LINE);
        out.push('\n');
    }
    out
}

fn render_json(report: &Report) -> String {
    let code = report.error_code.map_or(Value::Null, Value::string);
    let next = report
        .category
        .next()
        .iter()
        .map(|step| Value::string(step))
        .collect();
    let failure = Value::object(vec![
        ("category", Value::string(report.category.key())),
        ("errorName", Value::string(report.error_name)),
        ("errorCode", code),
        ("cause", Value::string(report.category.cause())),
        ("evidence", Value::string(&report.evidence)),
        ("ask", Value::string(&report.ask)),
        ("ageSeconds", Value::Number(report.age.as_secs() as f64)),
        ("resolved", Value::Boolean(report.resolved)),
        ("next", Value::Array(next)),
    ]);
    format!("{}\n", Value::object(vec![("failure", failure)]).json())
}

fn render(report: Option<&Report>, json: bool) -> String {
    match (report, json) {
        (Some(report), true) => render_json(report),
        (Some(report), false) => render_text(report),
        (None, true) => format!("{}\n", Value::object(vec![("failure", Value::Null)]).json()),
        (None, false) => format!("{NO_FAILURE}\n"),
    }
}

impl ShellSession {
    pub(super) fn command_why(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let json = match raw_args {
            "" => false,
            "--json" => true,
            _ => return Err(Error::type_error("Use /why [--json].")),
        };
        let report = self.last_failure.as_ref().map(|record| self.report(record));
        Ok(ShellAction::Continue(render(report.as_ref(), json)))
    }

    fn report(&self, record: &FailureRecord) -> Report {
        let evidence = self
            .bounded_redaction(&record.message, EVIDENCE_LIMIT)
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| NO_MESSAGE.to_owned());
        Report {
            category: record.category,
            error_name: record.error_name,
            error_code: record.error_code,
            ask: self
                .bounded_redaction(&record.ask_summary, ASK_LIMIT)
                .unwrap_or_default(),
            evidence,
            age: record.recorded_at.elapsed(),
            resolved: record.resolved,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::repl::submit_line;
    use crate::state::files;
    use crate::text::Text;
    use std::fs;
    use std::path::PathBuf;

    const FIXTURE_SECRET: &str = "fixture-secret-123";

    struct Fixture {
        root: PathBuf,
        session: ShellSession,
    }

    impl Fixture {
        fn new(extra: Vec<(&str, Value)>) -> Result<Self, Box<dyn std::error::Error>> {
            let root = std::env::temp_dir().join(format!("roster-why-{}", files::nonce()?));
            let project = root.join("project");
            files::create_private_directories(&project)?;
            let mut entries = vec![(
                "ROSTER_MACHINE_HOME",
                Value::string(&root.to_string_lossy()),
            )];
            entries.extend(extra);
            let session = ShellSession::new(&project, &project, &Value::object(entries), false)?;
            Ok(Self { root, session })
        }

        async fn run(&mut self, line: &str) -> Result<String, Box<dyn std::error::Error>> {
            match self.session.dispatch_line(line).await? {
                ShellAction::Continue(output) => Ok(output),
                other => Err(format!("unexpected action {other:?}").into()),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn report(age_seconds: u64, resolved: bool) -> Report {
        Report {
            category: Category::Permission,
            error_name: "PermissionDenied",
            error_code: None,
            ask: "/fs mkdir x".to_owned(),
            evidence: "Denied: protected path (managed policy)".to_owned(),
            age: Duration::from_secs(age_seconds),
            resolved,
        }
    }

    #[test]
    fn age_uses_seconds_minutes_and_hours() {
        assert_eq!(format_age(Duration::from_secs(0)), "0 s ago");
        assert_eq!(format_age(Duration::from_secs(59)), "59 s ago");
        assert_eq!(format_age(Duration::from_secs(60)), "1 min ago");
        assert_eq!(format_age(Duration::from_secs(3599)), "59 min ago");
        assert_eq!(format_age(Duration::from_secs(3600)), "1 h ago");
        assert_eq!(format_age(Duration::from_secs(90_000)), "25 h ago");
    }

    #[test]
    fn text_report_has_the_documented_labelled_lines() {
        let text = render(Some(&report(125, false)), false);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(
            lines[0],
            "Last failure: PERMISSION (PermissionDenied) 2 min ago"
        );
        assert_eq!(lines[1], "Ask: /fs mkdir x");
        assert_eq!(lines[2], format!("Cause: {}", Category::Permission.cause()));
        assert_eq!(
            lines[3],
            "Evidence: Denied: protected path (managed policy)"
        );
        assert_eq!(lines[4], "Next:");
        assert!(lines[5].starts_with("  1. Run /permissions list"));
        assert!(!text.contains("may be resolved"));
        let resolved = render(Some(&report(5, true)), false);
        assert!(resolved.ends_with("A later Ask succeeded; this failure may be resolved.\n"));
        let mut without_ask = report(5, false);
        without_ask.ask.clear();
        assert!(!render(Some(&without_ask), false).contains("Ask:"));
    }

    #[test]
    fn json_report_has_the_documented_fields() -> Result<(), Box<dyn std::error::Error>> {
        let mut input = report(7_300, true);
        input.error_code = Some("ROSTER_POLICY_DENIED");
        let text = render(Some(&input), true);
        assert!(text.ends_with('\n'));
        let parsed = crate::json::parse(&Text::from(text.trim_end()))?;
        let failure = parsed.get("failure").ok_or("missing failure")?;
        let string = |name: &str| {
            failure
                .get(name)
                .and_then(Value::as_string)
                .and_then(|value| value.to_utf8().ok())
        };
        assert_eq!(string("category").as_deref(), Some("permission"));
        assert_eq!(string("errorName").as_deref(), Some("PermissionDenied"));
        assert_eq!(string("errorCode").as_deref(), Some("ROSTER_POLICY_DENIED"));
        assert_eq!(string("ask").as_deref(), Some("/fs mkdir x"));
        assert_eq!(
            string("cause").as_deref(),
            Some(Category::Permission.cause())
        );
        assert_eq!(
            failure.get("ageSeconds").and_then(Value::as_number),
            Some(7_300.0)
        );
        assert_eq!(failure.get("resolved"), Some(&Value::Boolean(true)));
        let steps = match failure.get("next") {
            Some(Value::Array(steps)) => steps.len(),
            _ => 0,
        };
        assert_eq!(steps, Category::Permission.next().len());
        input.error_code = None;
        let parsed = crate::json::parse(&Text::from(render(Some(&input), true).trim_end()))?;
        assert_eq!(
            parsed
                .get("failure")
                .and_then(|value| value.get("errorCode")),
            Some(&Value::Null)
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn why_with_no_failure_is_explicit_in_text_and_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(Vec::new())?;
        assert_eq!(
            fixture.run("/why").await?,
            "No failures recorded in this session.\n"
        );
        assert_eq!(fixture.run("/why --json").await?, "{\"failure\":null}\n");
        assert!(fixture.run("/why --yaml").await.is_err());
        assert!(fixture.run("/why --json extra").await.is_err());
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_line_is_recorded_and_why_never_overwrites_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(vec![("ROSTER_REQUIRE_PASSKEY", Value::string("true"))])?;
        let failure = submit_line(&mut fixture.session, "/vault get SERVICE_PASSWORD", false).await;
        assert!(failure.is_err());
        assert_eq!(
            fixture.session.take_failure_hint(),
            Some("Run /why for the cause and next steps.")
        );
        assert_eq!(fixture.session.take_failure_hint(), None);
        let (action, work) = submit_line(&mut fixture.session, "/why", false).await?;
        assert!(!work);
        let ShellAction::Continue(text) = action else {
            return Err("expected text".into());
        };
        assert!(text.starts_with("Last failure: CREDENTIAL (TypeError) "));
        assert!(text.contains("Ask: /vault get SERVICE_PASSWORD\n"));
        assert!(text.contains("Evidence: Passkey verification is required"));
        assert!(text.contains("/passkey verify"));
        assert!(
            submit_line(&mut fixture.session, "/why nonsense", false)
                .await
                .is_err()
        );
        assert_eq!(fixture.session.take_failure_hint(), None);
        let json = fixture.run("/why --json").await?;
        assert!(json.contains("\"category\":\"credential\""));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn usage_failures_are_explainable_but_never_hinted()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(Vec::new())?;
        assert!(
            submit_line(&mut fixture.session, "/nonexistent-command", false)
                .await
                .is_err()
        );
        assert_eq!(fixture.session.take_failure_hint(), None);
        let text = fixture.run("/why").await?;
        assert!(text.starts_with("Last failure: USAGE (Error) "));
        assert!(text.contains("Evidence: Unknown command. /help lists commands."));
        assert!(text.contains("Run /help to list commands."));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_later_successful_work_outcome_marks_the_failure_resolved()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(Vec::new())?;
        fixture
            .session
            .note_failure_parts("Error", None, "The LLM request failed.");
        assert!(!fixture.run("/why").await?.contains("may be resolved"));
        fixture.session.note_work_outcome();
        let text = fixture.run("/why").await?;
        assert!(text.contains("Last failure: MODEL (Error) "));
        assert!(text.ends_with("A later Ask succeeded; this failure may be resolved.\n"));
        assert!(
            fixture
                .run("/why --json")
                .await?
                .contains("\"resolved\":true")
        );
        fixture
            .session
            .note_failure_parts("Error", None, "The LLM request failed.");
        assert!(
            fixture
                .run("/why --json")
                .await?
                .contains("\"resolved\":false")
        );
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn work_outcome_follows_run_state_and_pending_decisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(Vec::new())?;
        crate::domain::put(
            &mut fixture.session.display,
            "state",
            Value::string("failed"),
        )?;
        fixture.session.note_work_outcome();
        let text = fixture.run("/why").await?;
        assert!(text.starts_with("Last failure: TOOL (RunFailed) "));
        assert!(text.contains("The run ended in the failed state without an error message"));
        assert_eq!(
            fixture.session.take_failure_hint(),
            Some("Run /why for the cause and next steps.")
        );
        crate::domain::put(
            &mut fixture.session.display,
            "state",
            Value::string("cancelled"),
        )?;
        fixture.session.note_work_outcome();
        assert!(
            fixture
                .run("/why")
                .await?
                .starts_with("Last failure: CANCELLED (RunCancelled) ")
        );
        crate::domain::put(&mut fixture.session.display, "state", Value::string("idle"))?;
        fixture.session.pending_confirm = true;
        fixture.session.note_work_outcome();
        assert!(!fixture.run("/why").await?.contains("may be resolved"));
        fixture.session.pending_confirm = false;
        fixture.session.note_work_outcome();
        assert!(fixture.run("/why").await?.contains("may be resolved"));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn secrets_from_the_environment_never_reach_why_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(vec![(
            "ROSTER_FIXTURE_TOKEN",
            Value::string(FIXTURE_SECRET),
        )])?;
        fixture.session.submitted_line = format!("/ask deploy using {FIXTURE_SECRET} now");
        fixture.session.note_failure_parts(
            "ModelError",
            None,
            &format!("The LLM request failed for {FIXTURE_SECRET}\nsecond line"),
        );
        let text = fixture.run("/why").await?;
        let json = fixture.run("/why --json").await?;
        for output in [&text, &json] {
            assert!(!output.contains(FIXTURE_SECRET), "{output}");
            assert!(output.contains("[redacted]"), "{output}");
        }
        assert!(text.contains("Evidence: The LLM request failed for [redacted] second line\n"));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn secrets_registered_after_the_failure_are_redacted_at_render_time()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(Vec::new())?;
        fixture.session.submitted_line = format!("/ask use {FIXTURE_SECRET}");
        fixture.session.note_failure_parts(
            "Error",
            None,
            &format!("Upstream rejected {FIXTURE_SECRET} as invalid"),
        );
        assert!(
            fixture
                .session
                .last_failure
                .as_ref()
                .is_some_and(|record| record.message.contains(FIXTURE_SECRET))
        );
        fixture.session.history.protect_credential(FIXTURE_SECRET)?;
        let text = fixture.run("/why").await?;
        let json = fixture.run("/why --json").await?;
        assert!(!text.contains(FIXTURE_SECRET), "{text}");
        assert!(!json.contains(FIXTURE_SECRET), "{json}");
        assert!(text.contains("Evidence: Upstream rejected [redacted] as invalid"));
        assert!(text.contains("Ask: /ask use [redacted]"));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn evidence_and_ask_are_single_line_and_bounded() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut fixture = Fixture::new(Vec::new())?;
        fixture.session.submitted_line = format!("/ask line one\nline two {}", "y".repeat(500));
        fixture.session.note_failure_parts(
            "Error",
            None,
            &format!("first\n\tsecond \x1b[31mred\x1b[0m {}", "z".repeat(1_000)),
        );
        let text = fixture.run("/why").await?;
        let ask = text
            .lines()
            .find_map(|line| line.strip_prefix("Ask: "))
            .ok_or("missing ask")?;
        let evidence = text
            .lines()
            .find_map(|line| line.strip_prefix("Evidence: "))
            .ok_or("missing evidence")?;
        assert_eq!(ask.chars().count(), ASK_LIMIT);
        assert!(ask.starts_with("/ask line one line two y"));
        assert_eq!(evidence.chars().count(), EVIDENCE_LIMIT);
        assert!(evidence.starts_with("first second red z"));
        assert!(!text.contains('\x1b'));
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn submissions_with_secrets_or_why_are_not_remembered_as_asks()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = Fixture::new(Vec::new())?;
        assert!(fixture.session.track_submission("/ask build the thing"));
        assert_eq!(fixture.session.submitted_line, "/ask build the thing");
        assert!(!fixture.session.track_submission("/why --json"));
        assert!(!fixture.session.track_submission("/why bogus"));
        assert_eq!(fixture.session.submitted_line, "/ask build the thing");
        assert!(
            fixture
                .session
                .track_submission(&format!("/auth token SERVICE {FIXTURE_SECRET}"))
        );
        assert!(fixture.session.submitted_line.is_empty());
        assert!(
            fixture
                .session
                .track_submission("/settings assist use my key")
        );
        assert!(fixture.session.submitted_line.is_empty());
        fixture.session.pending_secret = Some("SERVICE".to_owned());
        assert!(fixture.session.track_submission(FIXTURE_SECRET));
        assert!(fixture.session.submitted_line.is_empty());
        Ok(())
    }
}
