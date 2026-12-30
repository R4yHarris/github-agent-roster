use crate::json::Value;
use crate::shell::{ShellAction, ShellSession, clean_display, nlp_agent_tool_definitions};
use crate::{Error, domain};

struct ToolPolicy {
    name: &'static str,
    access: &'static str,
    read_only_ask: &'static str,
    gate: &'static str,
}

const TOOL_POLICIES: &[ToolPolicy] = &[
    ToolPolicy {
        name: "list_dir",
        access: "read",
        read_only_ask: "yes",
        gate: "Read rules; paths outside the working directory ask",
    },
    ToolPolicy {
        name: "read_file",
        access: "read",
        read_only_ask: "yes",
        gate: "Read rules; paths outside the working directory ask",
    },
    ToolPolicy {
        name: "search_text",
        access: "read",
        read_only_ask: "yes",
        gate: "Read rules; paths outside the working directory ask",
    },
    ToolPolicy {
        name: "git_inspect",
        access: "read",
        read_only_ask: "yes",
        gate: "Git rules per operation",
    },
    ToolPolicy {
        name: "run_roster_command",
        access: "read",
        read_only_ask: "yes",
        gate: "Allow-listed read-only slash commands only",
    },
    ToolPolicy {
        name: "run_check",
        access: "execute",
        read_only_ask: "git_status only",
        gate: "Project checks ask per repository; cargo_test can be allowed permanently for one repository",
    },
    ToolPolicy {
        name: "write_file",
        access: "write",
        read_only_ask: "no",
        gate: "Write rules; protected paths refused; outside the working directory asks",
    },
    ToolPolicy {
        name: "edit_file",
        access: "write",
        read_only_ask: "no",
        gate: "Write rules; protected paths refused; outside the working directory asks",
    },
    ToolPolicy {
        name: "write_report",
        access: "write",
        read_only_ask: "report Asks only",
        gate: "Write rules; protected paths refused",
    },
    ToolPolicy {
        name: "workspace_action",
        access: "mixed",
        read_only_ask: "read and git_status only",
        gate: "One card per operation; elevation only on explicit operator request",
    },
    ToolPolicy {
        name: "manage_project_board",
        access: "github",
        read_only_ask: "list, view and status only",
        gate: "Changes ask per board action",
    },
    ToolPolicy {
        name: "start_sdlc_delivery",
        access: "delivery",
        read_only_ask: "no",
        gate: "Native planner, coder and reviewer seats in an isolated worktree; never publishes",
    },
];

const BOUNDARIES: &[&str] = &[
    "Deny rules always win; /permissions test ACTION TARGET previews a decision.",
    "A model cannot change settings, permissions, identity, vault, policy or workflows, and cannot publish.",
    "Unknown tools are refused.",
];

fn definitions() -> Vec<(String, String)> {
    let defined = nlp_agent_tool_definitions();
    domain::items(&defined)
        .map(|items| {
            items
                .iter()
                .filter_map(|tool| {
                    let function = tool.get("function")?;
                    Some((
                        clean_display(function.get("name"), ""),
                        clean_display(function.get("description"), ""),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

impl ShellSession {
    pub(super) fn command_tools(&mut self, raw_args: &str) -> Result<ShellAction, Error> {
        let json = match raw_args {
            "" => false,
            "--json" => true,
            _ => return Err(Error::type_error("Use /tools [--json].")),
        };
        let described = definitions();
        let mut rows = Vec::new();
        for policy in TOOL_POLICIES {
            let description = described
                .iter()
                .find(|(name, _)| name == policy.name)
                .map(|(_, description)| description.as_str())
                .unwrap_or_default();
            rows.push((policy, description));
        }
        if json {
            let tools = rows
                .iter()
                .map(|(policy, description)| {
                    Value::object(vec![
                        ("name", Value::string(policy.name)),
                        ("access", Value::string(policy.access)),
                        ("readOnlyAsk", Value::string(policy.read_only_ask)),
                        ("gate", Value::string(policy.gate)),
                        ("description", Value::string(description)),
                    ])
                })
                .collect();
            let boundaries = BOUNDARIES.iter().map(|line| Value::string(line)).collect();
            let mut result = Value::object(Vec::new());
            domain::put(&mut result, "tools", Value::Array(tools))?;
            domain::put(&mut result, "boundaries", Value::Array(boundaries))?;
            return Ok(ShellAction::Continue(format!("{}\n", result.json())));
        }
        let mut out = format!("Native model tools ({}).\n", rows.len());
        out.push_str("TOOL | ACCESS | READ-ONLY ASK | GATE\n");
        for (policy, _) in rows {
            out.push_str(&format!(
                "{} | {} | {} | {}\n",
                policy.name, policy.access, policy.read_only_ask, policy.gate
            ));
        }
        for line in BOUNDARIES {
            out.push_str(line);
            out.push('\n');
        }
        Ok(ShellAction::Continue(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;
    use std::collections::BTreeSet;
    use std::fs;

    fn session() -> Result<(std::path::PathBuf, ShellSession), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-tools-{}", files::nonce()?));
        let project = root.join("project");
        let installation = root.join("installation");
        let home = root.join("home");
        files::create_private_directories(&project.join(".git"))?;
        files::create_private_directories(&installation)?;
        files::create_private_directories(&home)?;
        let environment = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&home.to_string_lossy()),
        )]);
        let session = ShellSession::new(&project, &installation, &environment, false)?;
        Ok((root, session))
    }

    #[test]
    fn every_native_model_tool_has_exactly_one_policy_row() {
        let defined = definitions()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<BTreeSet<_>>();
        let described = TOOL_POLICIES
            .iter()
            .map(|policy| policy.name.to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(defined, described);
        assert_eq!(TOOL_POLICIES.len(), described.len());
        assert!(
            definitions()
                .iter()
                .all(|(_, description)| !description.is_empty())
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tools_lists_text_and_json_without_changing_anything()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, mut session) = session()?;
        let ShellAction::Continue(text) = session.dispatch_line("/tools").await? else {
            return Err("tools did not continue".into());
        };
        assert!(text.starts_with("Native model tools (12).\n"));
        for policy in TOOL_POLICIES {
            assert!(text.contains(&format!("{} | {} |", policy.name, policy.access)));
        }
        assert!(text.contains("cannot publish"));
        let ShellAction::Continue(json) = session.dispatch_line("/tools --json").await? else {
            return Err("tools did not continue".into());
        };
        let parsed = crate::json::parse(&crate::text::Text::from(json.trim()))?;
        let tools = parsed
            .get("tools")
            .and_then(domain::items)
            .ok_or("missing tools")?;
        assert_eq!(tools.len(), TOOL_POLICIES.len());
        assert!(tools.iter().all(|tool| {
            ["name", "access", "readOnlyAsk", "gate", "description"]
                .iter()
                .all(|key| !clean_display(tool.get(key), "").is_empty())
        }));
        assert_eq!(
            parsed
                .get("boundaries")
                .and_then(domain::items)
                .map(<[Value]>::len),
            Some(BOUNDARIES.len())
        );
        assert!(
            session
                .dispatch_line("/tools extra")
                .await
                .is_err_and(|error| error.message.contains("Use /tools [--json]."))
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
