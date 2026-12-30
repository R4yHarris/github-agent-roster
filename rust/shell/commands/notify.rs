use crate::json::Value;
use crate::shell::{ShellAction, ShellSession, clean_display};
use crate::{Error, config};
use std::io::{IsTerminal, Write};
use std::time::Duration;

const USAGE: &str = "Use /notify [status|attention|all|off|test] [--json].";
const BELL: u8 = 0x07;
const LONG_RUN: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::shell) enum NotifyMode {
    Off,
    Attention,
    All,
}

impl NotifyMode {
    pub(in crate::shell) fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "attention" => Some(Self::Attention),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub(in crate::shell) fn from_environment(environment: &Value) -> Self {
        config::environment_value(environment, "ROSTER_NOTIFY")
            .ok()
            .flatten()
            .and_then(|value| value.to_utf8().ok())
            .and_then(|value| Self::parse(&value))
            .unwrap_or(Self::Attention)
    }

    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Attention => "attention",
            Self::All => "all",
        }
    }

    fn explanation(self) -> &'static str {
        match self {
            Self::Off => "No bell, even when a run needs you.",
            Self::Attention => "Rings once when a run fails, blocks or waits for your decision.",
            Self::All => {
                "Rings for those cases and once after a successful run of 15 seconds or more."
            }
        }
    }

    fn events(self) -> &'static [&'static str] {
        match self {
            Self::Off => &[],
            Self::Attention => &["failed", "blocked", "waiting"],
            Self::All => &["failed", "blocked", "waiting", "completed-15s"],
        }
    }
}

enum Request {
    Status { json: bool },
    Test,
    Set(NotifyMode),
}

impl Request {
    fn parse(args: &str) -> Option<Self> {
        let lowered = args.to_ascii_lowercase();
        let words = lowered.split_whitespace().collect::<Vec<_>>();
        match words.as_slice() {
            [] | ["status"] => Some(Self::Status { json: false }),
            ["--json"] | ["status", "--json"] => Some(Self::Status { json: true }),
            ["test"] => Some(Self::Test),
            [mode] => NotifyMode::parse(mode).map(Self::Set),
            _ => None,
        }
    }
}

pub(in crate::shell) fn should_ring(
    mode: NotifyMode,
    state: &str,
    elapsed: Duration,
    interactive: bool,
    work: bool,
) -> bool {
    if !interactive || !work {
        return false;
    }
    let attention = matches!(state, "failed" | "blocked" | "waiting");
    match mode {
        NotifyMode::Off => false,
        NotifyMode::Attention => attention,
        NotifyMode::All => attention || (state != "cancelled" && elapsed >= LONG_RUN),
    }
}

fn terminal_interactive() -> bool {
    std::io::stdout().is_terminal() && std::io::stdin().is_terminal()
}

fn ring(out: &mut impl Write) -> std::io::Result<()> {
    out.write_all(&[BELL]).and_then(|()| out.flush())
}

impl ShellSession {
    pub(in crate::shell) fn ring_if_attention(
        &self,
        out: &mut impl Write,
        elapsed: Duration,
        cancelled: bool,
    ) -> bool {
        self.ring_when(out, elapsed, cancelled, terminal_interactive())
    }

    fn ring_when(
        &self,
        out: &mut impl Write,
        elapsed: Duration,
        cancelled: bool,
        interactive: bool,
    ) -> bool {
        let state = if cancelled {
            "cancelled".to_owned()
        } else {
            clean_display(self.display.get("state"), "idle")
        };
        should_ring(
            self.notify,
            &state,
            elapsed,
            interactive && self.live_reader.is_none(),
            self.last_line_work,
        ) && ring(out).is_ok()
    }

    pub(super) fn command_notify(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let request = Request::parse(raw_args).ok_or_else(|| Error::type_error(USAGE))?;
        let output = match request {
            Request::Status { json } => self.notify_status(json, terminal_interactive()),
            Request::Test => self.notify_test(&mut std::io::stdout(), terminal_interactive())?,
            Request::Set(mode) => {
                self.notify = mode;
                format!("Notifications: {}.\n{}\n", mode.label(), mode.explanation())
            }
        };
        Ok(ShellAction::Continue(output))
    }

    fn notify_status(&self, json: bool, interactive: bool) -> String {
        let mode = self.notify;
        if json {
            let events = mode.events().iter().map(|event| Value::string(event));
            return format!(
                "{}\n",
                Value::object(vec![
                    ("mode", Value::string(mode.label())),
                    ("channel", Value::string("bell")),
                    ("interactive", Value::Boolean(interactive)),
                    ("events", Value::Array(events.collect())),
                ])
                .json()
            );
        }
        format!(
            "Notifications: {}\nChannel: bell (one BEL after the final output; the status rail always keeps the text state)\nInteractive terminal: {} (stdin and stdout must both be terminals)\nRules: {}\nSilent while healthy, for read-only commands such as /status and /notify, in piped or quiet runs and during live steering.\n",
            mode.label(),
            if interactive { "yes" } else { "no" },
            mode.explanation(),
        )
    }

    fn notify_test(&self, out: &mut impl Write, interactive: bool) -> Result<String, Error> {
        let mut text = if interactive {
            ring(out).map_err(|error| {
                Error::new("Error", format!("Cannot ring the terminal bell: {error}"))
            })?;
            "Notification test: rang the terminal bell once.\n".to_owned()
        } else {
            "Notification test: no bell sent; stdin and stdout must both be terminals.\n".to_owned()
        };
        if self.notify == NotifyMode::Off {
            text.push_str("Mode is off, so automatic alerts stay silent; use /notify attention to enable them.\n");
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain;
    use crate::shell::agent::model_read_only_command;
    use crate::shell::commands::{canonical_command, commands, complete_command, format_help};
    use crate::shell::configuration::ProposalSource;
    use crate::shell::repl::submit_line;
    use crate::state::files;
    use crate::text::Text;
    use std::fs;
    use std::path::PathBuf;

    const STATES: [&str; 11] = [
        "idle",
        "running",
        "planning",
        "drafting",
        "testing",
        "reviewing",
        "passed",
        "failed",
        "blocked",
        "waiting",
        "cancelled",
    ];

    fn fixture(
        extra: Vec<(&str, Value)>,
    ) -> Result<(PathBuf, ShellSession), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-notify-{}", files::nonce()?));
        let project = root.join("project");
        let installation = root.join("installation");
        let home = root.join("home");
        files::create_private_directories(&project.join(".git"))?;
        files::create_private_directories(&installation)?;
        files::create_private_directories(&home)?;
        let mut entries = vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&home.to_string_lossy()),
        )];
        entries.extend(extra);
        Ok((
            root,
            ShellSession::new(&project, &installation, &Value::object(entries), false)?,
        ))
    }

    fn output(action: ShellAction) -> Result<String, Box<dyn std::error::Error>> {
        match action {
            ShellAction::Continue(text) => Ok(text),
            _ => Err("Notify did not return text".into()),
        }
    }

    fn json(action: ShellAction) -> Result<Value, Box<dyn std::error::Error>> {
        Ok(crate::json::parse(&Text::from(output(action)?.trim()))?)
    }

    fn state(session: &ShellSession) -> String {
        clean_display(session.display.get("state"), "-")
    }

    #[test]
    fn decision_table_rings_only_for_attention_or_long_success_on_interactive_work() {
        let secs = Duration::from_secs;
        let rows = [
            (NotifyMode::Attention, "failed", 0, true),
            (NotifyMode::Attention, "blocked", 0, true),
            (NotifyMode::Attention, "waiting", 0, true),
            (NotifyMode::Attention, "cancelled", 3600, false),
            (NotifyMode::Attention, "idle", 3600, false),
            (NotifyMode::Attention, "passed", 3600, false),
            (NotifyMode::All, "failed", 0, true),
            (NotifyMode::All, "blocked", 0, true),
            (NotifyMode::All, "waiting", 0, true),
            (NotifyMode::All, "cancelled", 3600, false),
            (NotifyMode::All, "idle", 14, false),
            (NotifyMode::All, "idle", 15, true),
            (NotifyMode::All, "passed", 16, true),
            (NotifyMode::All, "planning", 15, true),
            (NotifyMode::Off, "failed", 3600, false),
            (NotifyMode::Off, "waiting", 3600, false),
            (NotifyMode::Off, "idle", 3600, false),
        ];
        for (mode, state, seconds, expected) in rows {
            assert_eq!(
                should_ring(mode, state, secs(seconds), true, true),
                expected,
                "{mode:?} {state} {seconds}s"
            );
        }
        assert!(!should_ring(
            NotifyMode::All,
            "idle",
            Duration::from_millis(14_999),
            true,
            true
        ));
        assert!(should_ring(
            NotifyMode::All,
            "idle",
            Duration::from_millis(15_000),
            true,
            true
        ));
    }

    #[test]
    fn decision_is_silent_off_terminal_and_for_non_work_lines_in_every_combination() {
        for mode in [NotifyMode::Off, NotifyMode::Attention, NotifyMode::All] {
            for state in STATES {
                for seconds in [0, 14, 15, 3600] {
                    let elapsed = Duration::from_secs(seconds);
                    for (interactive, work) in [(false, false), (false, true), (true, false)] {
                        assert!(
                            !should_ring(mode, state, elapsed, interactive, work),
                            "{mode:?} {state} {seconds}s interactive={interactive} work={work}"
                        );
                    }
                    let rings = should_ring(mode, state, elapsed, true, true);
                    let attention = matches!(state, "failed" | "blocked" | "waiting");
                    let long_success = state != "cancelled" && seconds >= 15;
                    assert_eq!(
                        rings,
                        match mode {
                            NotifyMode::Off => false,
                            NotifyMode::Attention => attention,
                            NotifyMode::All => attention || long_success,
                        },
                        "{mode:?} {state} {seconds}s"
                    );
                }
            }
        }
    }

    #[test]
    fn modes_parse_case_insensitively_and_the_environment_ignores_invalid_values()
    -> Result<(), Box<dyn std::error::Error>> {
        for (text, mode) in [
            ("off", NotifyMode::Off),
            ("Attention", NotifyMode::Attention),
            (" ALL ", NotifyMode::All),
        ] {
            assert_eq!(NotifyMode::parse(text), Some(mode));
        }
        for text in ["", "on", "true", "status", "test", "attention all", "none"] {
            assert_eq!(NotifyMode::parse(text), None, "{text}");
        }
        let env = |value: &str| Value::object(vec![("ROSTER_NOTIFY", Value::string(value))]);
        assert_eq!(
            NotifyMode::from_environment(&Value::object(Vec::new())),
            NotifyMode::Attention
        );
        for (value, mode) in [
            ("off", NotifyMode::Off),
            ("ALL", NotifyMode::All),
            ("Attention", NotifyMode::Attention),
            ("loud", NotifyMode::Attention),
            ("", NotifyMode::Attention),
            ("  ", NotifyMode::Attention),
        ] {
            assert_eq!(NotifyMode::from_environment(&env(value)), mode, "{value}");
        }
        let (root, session) = fixture(vec![("ROSTER_NOTIFY", Value::string("OFF"))])?;
        assert_eq!(session.notify, NotifyMode::Off);
        fs::remove_dir_all(root)?;
        let (root, session) = fixture(vec![("ROSTER_NOTIFY", Value::string("loud"))])?;
        assert_eq!(session.notify, NotifyMode::Attention);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notify_command_reports_status_json_and_sets_the_process_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture(Vec::new())?;
        let text = output(session.dispatch_line("/notify").await?)?;
        assert!(text.starts_with("Notifications: attention\nChannel: bell"));
        assert!(text.contains("Interactive terminal: "));
        assert!(text.contains("Rings once when a run fails, blocks or waits"));
        assert!(text.contains("/status and /notify"));
        assert_eq!(
            output(session.dispatch_line("/notify status").await?)?,
            text
        );
        let status = json(session.dispatch_line("/notify --json").await?)?;
        assert_eq!(status.get("mode"), Some(&Value::string("attention")));
        assert_eq!(status.get("channel"), Some(&Value::string("bell")));
        assert!(matches!(status.get("interactive"), Some(Value::Boolean(_))));
        assert_eq!(
            status.get("events"),
            Some(&Value::Array(vec![
                Value::string("failed"),
                Value::string("blocked"),
                Value::string("waiting"),
            ]))
        );
        assert_eq!(
            json(session.dispatch_line("/notify status --json").await?)?,
            status
        );
        assert_eq!(
            output(session.dispatch_line("/notify ALL").await?)?,
            "Notifications: all.\nRings for those cases and once after a successful run of 15 seconds or more.\n"
        );
        assert_eq!(session.notify, NotifyMode::All);
        let all = json(session.dispatch_line("/notify status --json").await?)?;
        assert_eq!(all.get("mode"), Some(&Value::string("all")));
        assert_eq!(
            all.get("events"),
            Some(&Value::Array(vec![
                Value::string("failed"),
                Value::string("blocked"),
                Value::string("waiting"),
                Value::string("completed-15s"),
            ]))
        );
        assert_eq!(
            output(session.dispatch_line("/notify off").await?)?,
            "Notifications: off.\nNo bell, even when a run needs you.\n"
        );
        let off = json(session.dispatch_line("/notify --json").await?)?;
        assert_eq!(off.get("events"), Some(&Value::Array(Vec::new())));
        assert!(
            output(session.dispatch_line("/notify attention").await?)?
                .starts_with("Notifications: attention.\n")
        );
        for args in [
            "loud",
            "on",
            "off all",
            "off --json",
            "test --json",
            "--json status",
            "status extra",
            "status --json --json",
            "attention\n/quit",
        ] {
            let error = session
                .dispatch_line(&format!("/notify {args}"))
                .await
                .err()
                .ok_or("invalid notify input accepted")?;
            assert_eq!(error.name, "TypeError", "{args}");
            assert_eq!(
                error.message,
                "Use /notify [status|attention|all|off|test] [--json]."
            );
        }
        assert_eq!(session.notify, NotifyMode::Attention);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notify_test_rings_once_only_on_an_interactive_terminal()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture(Vec::new())?;
        let mut bell = Vec::new();
        let text = session.notify_test(&mut bell, true)?;
        assert_eq!(bell, [0x07]);
        assert_eq!(text, "Notification test: rang the terminal bell once.\n");
        let mut silent = Vec::new();
        let text = session.notify_test(&mut silent, false)?;
        assert!(silent.is_empty());
        assert_eq!(
            text,
            "Notification test: no bell sent; stdin and stdout must both be terminals.\n"
        );
        session.dispatch_line("/notify off").await?;
        let mut off = Vec::new();
        let text = session.notify_test(&mut off, true)?;
        assert_eq!(off, [0x07]);
        assert!(text.contains("Mode is off, so automatic alerts stay silent"));
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("closed"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let error = session
            .notify_test(&mut Broken, true)
            .err()
            .ok_or("broken terminal reported a ring")?;
        assert!(error.message.contains("Cannot ring the terminal bell"));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_and_waiting_work_lines_ring_once_but_stale_state_stays_silent()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture(Vec::new())?;
        let error = submit_line(&mut session, "/retry", false)
            .await
            .err()
            .ok_or("retry without a previous command succeeded")?;
        assert_eq!(state(&session), "failed");
        assert!(session.last_line_work);
        let cancelled = error.code == Some("ROSTER_CANCELLED");
        assert!(!cancelled);
        let mut bell = Vec::new();
        assert!(session.ring_when(&mut bell, Duration::ZERO, cancelled, true));
        assert_eq!(bell, [0x07]);
        let mut piped = Vec::new();
        assert!(!session.ring_when(&mut piped, Duration::ZERO, cancelled, false));
        assert!(piped.is_empty());
        let mut operator_stop = Vec::new();
        assert!(!session.ring_when(&mut operator_stop, Duration::from_secs(60), true, true));
        assert!(operator_stop.is_empty());

        let (_, work) = match submit_line(&mut session, "/notify status", false).await? {
            (ShellAction::Continue(text), work) => (text, work),
            _ => return Err("notify status did not return text".into()),
        };
        assert!(!work);
        assert!(!session.last_line_work);
        assert_eq!(state(&session), "failed");
        let mut stale = Vec::new();
        assert!(!session.ring_when(&mut stale, Duration::from_secs(60), false, true));
        assert!(stale.is_empty());

        submit_line(&mut session, "/notify off", false).await?;
        submit_line(&mut session, "/retry", false)
            .await
            .err()
            .ok_or("retry without a previous command succeeded")?;
        let mut off = Vec::new();
        assert!(!session.ring_when(&mut off, Duration::ZERO, false, true));
        assert!(off.is_empty());

        session.notify = NotifyMode::Attention;
        session.last_line_work = true;
        domain::put(&mut session.display, "state", Value::string("waiting"))?;
        let mut waiting = Vec::new();
        assert!(session.ring_when(&mut waiting, Duration::ZERO, false, true));
        assert_eq!(waiting, [0x07]);
        domain::put(&mut session.display, "state", Value::string("idle"))?;
        let mut healthy = Vec::new();
        assert!(!session.ring_when(&mut healthy, Duration::from_secs(600), false, true));
        session.notify = NotifyMode::All;
        assert!(session.ring_when(&mut healthy, Duration::from_secs(15), false, true));
        assert_eq!(healthy, [0x07]);
        let mut quick = Vec::new();
        assert!(!session.ring_when(&mut quick, Duration::from_secs(14), false, true));
        assert!(quick.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn settings_expose_notify_as_a_process_only_key_and_refuse_unapproved_proposals()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = fixture(vec![("ROSTER_NOTIFY", Value::string("all"))])?;
        let effective = json(session.dispatch_line("/settings --json").await?)?;
        assert_eq!(effective.get("notify"), Some(&Value::string("all")));
        assert!(output(session.dispatch_line("/settings").await?)?.contains("| Notify: all\n"));
        let detail = json(
            session
                .dispatch_line("/settings explain notify --json")
                .await?,
        )?;
        assert_eq!(detail.get("key"), Some(&Value::string("notify")));
        assert_eq!(detail.get("canonicalKey"), Some(&Value::string("notify")));
        assert_eq!(detail.get("value"), Some(&Value::string("all")));
        assert_eq!(detail.get("type"), Some(&Value::string("string")));
        assert_eq!(
            detail.get("scope"),
            Some(&Value::string("session (process only)"))
        );
        assert_eq!(
            detail.get("setter"),
            Some(&Value::string(
                "/notify off|attention|all; /settings set notify VALUE"
            ))
        );
        assert_eq!(
            detail.get("permission"),
            Some(&Value::string("none for this setting"))
        );
        assert_eq!(
            detail.get("permissionRequired"),
            Some(&Value::Boolean(false))
        );
        let human = output(session.dispatch_line("/settings explain notify").await?)?;
        assert!(human.contains("Effective value: all\n"));
        assert!(human.contains("Scope: session (process only)\n"));
        assert!(human.contains("Permission required: no\n"));
        assert!(model_read_only_command("/settings explain notify --json"));
        for command in ["/notify off", "/notify test", "/settings set notify off"] {
            assert!(!model_read_only_command(command), "{command}");
        }

        assert_eq!(
            output(session.dispatch_line("/settings set notify off").await?)?,
            "Config notify set for this process.\n"
        );
        assert_eq!(session.notify, NotifyMode::Off);
        assert_eq!(
            json(session.dispatch_line("/settings --json").await?)?.get("notify"),
            Some(&Value::string("off"))
        );
        assert_eq!(
            output(
                session
                    .dispatch_line("/config set notify Attention")
                    .await?
            )?,
            "Config notify set for this process.\n"
        );
        assert_eq!(session.notify, NotifyMode::Attention);
        for command in [
            "/settings set notify loud",
            "/settings set notify on",
            "/settings set notify ALL.pem",
        ] {
            let error = session
                .dispatch_line(command)
                .await
                .err()
                .ok_or("invalid notify setting accepted")?;
            assert_eq!(error.name, "TypeError", "{command}");
        }
        assert_eq!(session.notify, NotifyMode::Attention);

        let config = session
            .private_settings_root()?
            .join(".roster")
            .join("config.yml");
        for command in [
            "/settings propose notify off",
            "/settings propose notify all",
        ] {
            assert!(!model_read_only_command(command), "{command}");
        }
        session.handle_permissions_command("deny Tool(settings:notify) --scope session")?;
        let error = session
            .dispatch_line("/settings propose notify off")
            .await
            .err()
            .ok_or("notify proposal bypassed denial")?;
        assert_eq!(error.name, "PermissionDenied");
        let error = session
            .propose_setting("propose notify off", ProposalSource::Model)
            .await
            .err()
            .ok_or("model notify proposal accepted")?;
        assert_eq!(error.name, "PermissionDenied");
        assert_eq!(session.notify, NotifyMode::Attention);
        assert!(!config.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn notify_is_catalogued_in_the_session_group_and_help()
    -> Result<(), Box<dyn std::error::Error>> {
        let page = commands()
            .iter()
            .find(|page| page.name == "notify")
            .ok_or("notify is not catalogued")?;
        assert_eq!(page.group, "Session");
        assert_eq!(
            page.usage,
            "/notify [status|attention|all|off|test] [--json]"
        );
        assert_eq!(page.example, "/notify all");
        assert!(page.flags.iter().any(|flag| flag.starts_with("--json")));
        assert_eq!(canonical_command("notify"), "notify");
        assert_eq!(complete_command("/no").0, ["/notify"]);
        let help = format_help("notify").ok_or("notify has no help page")?;
        assert!(help.starts_with("Usage: /notify [status|attention|all|off|test] [--json]\n"));
        assert!(help.contains("Example: /notify all\n"));
        let session_group = format_help("Session").ok_or("Session group has no help")?;
        assert!(session_group.contains("\n  /notify [status|attention|all|off|test] [--json]\n"));
        let (root, mut session) = fixture(Vec::new())?;
        assert_eq!(output(session.dispatch_line("/help notify").await?)?, help);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
