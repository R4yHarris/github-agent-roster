use crate::json::Value;
use crate::shell::{ShellAction, ShellSession};
use crate::text::{Text, trim};
use crate::{Error, MAX_SAFE_INTEGER, arguments, domain};

pub const SHELL_EVALUATION_USAGE: &str = "Use /eval SESSION accept|reject|rework 1-5 y|n --minutes N --note \"what should have been done differently, and how the model performed\".";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellEvaluation {
    pub values: [String; 4],
    pub minutes: u64,
    pub comment: String,
    pub idempotent: bool,
}

pub fn parse_shell_evaluation_args(text: &str) -> Result<ShellEvaluation, Error> {
    let usage = || Error::type_error(SHELL_EVALUATION_USAGE);
    let args = arguments::split(&Text::from(text), SHELL_EVALUATION_USAGE)?
        .into_iter()
        .map(|arg| arg.to_utf8())
        .collect::<Result<Vec<_>, _>>()?;
    if args.len() < 4 || args[0].is_empty() || args[0].starts_with('-') {
        return Err(usage());
    }
    if !["accept", "reject", "rework"].contains(&args[1].as_str()) {
        return Err(usage());
    }
    if !matches!(args[2].as_str(), "1" | "2" | "3" | "4" | "5") {
        return Err(usage());
    }
    if !matches!(args[3].as_str(), "y" | "n") {
        return Err(usage());
    }
    let mut minutes = None;
    let mut note: Option<String> = None;
    let mut index = 4;
    while index < args.len() {
        let Some(flag) = args.get(index) else {
            return Err(usage());
        };
        let Some(value) = args.get(index + 1).filter(|val| !val.starts_with("--")) else {
            return Err(usage());
        };
        match flag.as_str() {
            "--minutes" if minutes.is_none() => {
                let valid = value == "0"
                    || (!value.is_empty()
                        && !value.starts_with('0')
                        && value.bytes().all(|b| b.is_ascii_digit()));
                let parsed = valid
                    .then(|| value.parse::<u64>().ok())
                    .flatten()
                    .filter(|n| *n <= MAX_SAFE_INTEGER)
                    .ok_or_else(usage)?;
                minutes = Some(parsed);
            }
            "--note" if note.is_none() => {
                note = Some(value.clone());
            }
            _ => return Err(usage()),
        }
        index += 2;
    }
    let minutes = minutes.ok_or_else(usage)?;
    if matches!(args[1].as_str(), "reject" | "rework")
        && note
            .as_deref()
            .is_none_or(|n| trim(&Text::from(n).0).is_empty())
    {
        return Err(Error::type_error(
            "A reject or rework requires --note before any evaluation is written.",
        ));
    }
    Ok(ShellEvaluation {
        values: [
            args[0].clone(),
            args[1].clone(),
            args[2].clone(),
            args[3].clone(),
        ],
        minutes,
        comment: note.unwrap_or_default(),
        idempotent: true,
    })
}

impl ShellSession {
    pub(super) async fn command_stats(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let root = self.current_root();
        let source = crate::cancel::CancellationSource::default();
        let token = source.token();
        let mut opts = crate::metrics::Options::default();
        let mut json_flag = false;
        if !raw_args.is_empty() {
            if raw_args.starts_with('-') {
                for word in raw_args.split_whitespace() {
                    match word {
                        "--delivery" => opts.delivery = true,
                        "--json" => json_flag = true,
                        _ => {
                            return Err(Error::type_error(
                                "Use /stats [REF] | /stats --delivery [--json].",
                            ));
                        }
                    }
                }
            } else if raw_args.chars().any(char::is_whitespace) {
                return Err(Error::type_error("Use /stats [REF]."));
            } else {
                opts.reference = Some(raw_args.to_owned());
            }
        }
        let evidence = crate::metrics::load(&root, &self.environment, &opts, &token).await?;
        let out = if opts.delivery {
            let groups = evidence.delivery_groups()?;
            if json_flag {
                format!("{}\n", Value::Array(groups).pretty())
            } else {
                crate::learning::format_delivery_metrics(&groups)?
            }
        } else {
            let groups = evidence.groups()?;
            if json_flag {
                format!("{}\n", Value::Array(groups).pretty())
            } else {
                let mut table = crate::learning::format_metrics(&groups)?;
                let proposals = crate::metrics::list_failure_proposals(&root)?;
                table.push_str(&crate::learning::format_failure_proposals(&proposals)?);
                table
            }
        };
        Ok(ShellAction::Continue(out))
    }

    pub(super) fn command_learn(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args != "--recurring" {
            return Err(Error::type_error("Use /learn --recurring."));
        }
        let root = self.current_root();
        let res = crate::metrics::propose_recurring_failures(
            &self.installation,
            &root,
            &self.environment,
        )?;
        Ok(ShellAction::Continue(format!(
            "Recurring failures: {} draft proposals created; {} existing drafts preserved. Human review required.\n",
            res.created.len(),
            res.existing.len()
        )))
    }

    pub(super) async fn command_recommend(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let mut task_class = "feat".to_owned();
        let mut difficulty = 2_u8;
        if !raw_args.is_empty() {
            let words = raw_args.split_whitespace().collect::<Vec<_>>();
            if !crate::learning::TASK_CLASSES.contains(&words[0]) {
                return Err(Error::type_error(
                    "Use /recommend [feat|fix|docs|test] [--difficulty 1-5].",
                ));
            }
            task_class = words[0].to_owned();
            if words.len() == 3 && words[1] == "--difficulty" {
                difficulty = words[2]
                    .parse::<u8>()
                    .ok()
                    .filter(|d| (1..=5).contains(d))
                    .ok_or_else(|| {
                        Error::type_error("Use /recommend [feat|fix|docs|test] [--difficulty 1-5].")
                    })?;
            } else if words.len() != 1 {
                return Err(Error::type_error(
                    "Use /recommend [feat|fix|docs|test] [--difficulty 1-5].",
                ));
            }
        }
        let root = self.current_root();
        let source = crate::cancel::CancellationSource::default();
        let evidence = crate::metrics::load(
            &root,
            &self.environment,
            &crate::metrics::Options::default(),
            &source.token(),
        )
        .await?;
        let rec = evidence.recommendation(&task_class, Some(difficulty))?;
        let out = crate::learning::format_recommendation(
            rec.as_ref(),
            &task_class,
            &self.config,
            &self.environment,
        )?;
        Ok(ShellAction::Continue(out))
    }

    pub(super) async fn command_eval(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if domain::truthy(self.environment.get("ROSTER_SEAT").unwrap_or(&Value::Null)) {
            return Err(Error::new(
                "Error",
                "AI-Eval is human-only; an agent seat cannot record an evaluation.",
            ));
        }
        let parsed = parse_shell_evaluation_args(raw_args)?;
        let flags = vec![
            parsed.values[0].clone(),
            parsed.values[1].clone(),
            parsed.values[2].clone(),
            parsed.values[3].clone(),
            "--local".to_owned(),
            "--minutes".to_owned(),
            parsed.minutes.to_string(),
            "--comment".to_owned(),
            parsed.comment,
        ];
        let decision = crate::evaluation::Decision::parse(&flags)?;
        let root = self.current_root();
        let source = crate::cancel::CancellationSource::default();
        let recorded =
            crate::evaluation::record(&root, &self.environment, &decision, &source.token()).await?;
        Ok(ShellAction::Continue(recorded.format()))
    }

    pub(super) fn command_log(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        if raw_args == "debug" {
            if !self.debug.enabled() {
                return Err(Error::new(
                    "Error",
                    "Debug logging is off. Use /debug on before /log debug.",
                ));
            }
            let tail = self.debug.tail(50)?;
            let out = match tail {
                Some((_, lines)) if !lines.is_empty() => format!("{}\n", lines.join("\n")),
                _ => "No debug events recorded in this process.\n".to_owned(),
            };
            return Ok(ShellAction::Continue(out));
        }
        let issue = crate::start::parse_issue_number(raw_args)
            .map_err(|_| Error::type_error("Use /log N."))?;
        let root = self.current_root();
        let api_key_env = self.api_key_env();
        let logs = crate::diagnostics::read_issue_logs(
            &root,
            issue,
            Some(&self.environment),
            api_key_env.as_deref(),
            50,
        )?;
        if logs.is_empty() {
            return Ok(ShellAction::Continue(format!(
                "No local run logs for issue #{issue}.\n"
            )));
        }
        let mut out = String::new();
        for log in logs {
            out.push_str(&format!(
                "{}\n{}\n",
                log.path.display(),
                log.lines.join("\n")
            ));
        }
        Ok(ShellAction::Continue(out))
    }
}
