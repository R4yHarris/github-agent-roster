use super::{Error, SettingKey, ShellAction, Value};

const USAGE: &str =
    "Use /settings list [GROUP|KEY] [--json], e.g. /settings list fleet. No setting was changed.";

fn keys() -> impl Iterator<Item = String> {
    crate::config::setting_names()
        .chain(
            crate::fleet::FIELDS
                .iter()
                .map(|field| format!("fleet.{field}")),
        )
        .chain(
            [
                "profile",
                "model",
                "hardware",
                "statusbar",
                "debug",
                "verbosity",
                "notify",
                "permissions.mode",
                "queue.count",
                "queue.paused",
                "steering",
                "route",
                "identity",
                "passkey",
                "vault",
            ]
            .into_iter()
            .map(str::to_owned),
        )
}

fn proposal(key: &str) -> Option<&'static str> {
    Some(match SettingKey::parse(key)? {
        SettingKey::Profile => "ID",
        SettingKey::Hardware => "ID:SKU",
        SettingKey::FleetLimit(_) => "ID:N",
        SettingKey::Model => "MODEL_ID",
        SettingKey::Effort => "l|m|h|x|none",
        SettingKey::Limit("seat.scope_expansion") => "0..16",
        SettingKey::Limit("llm.context_max") => "N (tokens; 0 unknown)",
        SettingKey::Limit("seat.max_attempts") => "1..16",
        SettingKey::Limit("seat.turn_budget" | "planner.turn_budget" | "llm.max_requests") => {
            "1..10000"
        }
        SettingKey::Limit(_) => "N (milliseconds)",
        SettingKey::ContextBudget => "N (characters)",
        SettingKey::Statusbar | SettingKey::Debug => "on|off",
        SettingKey::OpenShell | SettingKey::EvidenceWorkspace => "true|false",
        SettingKey::Verbosity => "quiet|normal|verbose",
        SettingKey::Notify => "off|attention|all",
        SettingKey::StartBase => "trunk|current",
        SettingKey::StartSync => "fetch|offline",
        _ => return None,
    })
}

fn route(key: &str) -> (&'static str, String) {
    if let Some(values) = proposal(key) {
        return ("approval", format!("/settings propose {key} {values}"));
    }
    let command = match key {
        "identity" => "/identity status; /identity setup --id ID --key PATH",
        "passkey" => "/passkey status; /passkey verify",
        "vault" => "/vault status; /vault secure; /vault set NAME (hidden input)",
        "route" => "/route status; /route on|off|auto",
        "llm.base_url" | "fleet.base_url" | "fleet.id" | "fleet.model" | "fleet.task_class" => {
            "/help fleet; /fleet add FLAGS or /fleet use ID"
        }
        "llm.effort_override" => "/settings propose effort l|m|h|x|none",
        "seat.id" | "seat.principal" => {
            return (
                "fixed",
                "Builtin coder identity; no role reassignment".to_owned(),
            );
        }
        "queue.count" => return ("read-only", "/queue list".to_owned()),
        "publish.enabled" | "reviewer.required" | "review.required" | "seat.tools"
        | "tools.internet" | "tools.run_test" => {
            return (
                "operator",
                "/settings path; operator-managed safeguards, not a permission grant".to_owned(),
            );
        }
        _ if key.ends_with(".api_key_env") => {
            "/auth status; bind the credential name privately and use /auth token NAME (hidden input)"
        }
        _ if key.starts_with("fleet.") => {
            return (
                "operator",
                "/fleet list; operator-managed private fleet.yml".to_owned(),
            );
        }
        _ => match SettingKey::parse(key).and_then(SettingKey::setter) {
            Some(setter) => setter,
            None => {
                return (
                    "operator",
                    "/settings path; operator-managed private config.yml".to_owned(),
                );
            }
        },
    };
    ("dedicated", command.to_owned())
}

pub(super) fn instructions() -> String {
    let proposals = keys()
        .filter_map(|key| proposal(&key).map(|values| format!("{key} {values}")))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Translate the user's settings request into exactly one line: propose KEY VALUE. Keys: {proposals}. Use one literal choice, N is a positive integer unless noted. Only use IDs, model names and hardware SKUs supplied by the user. For guidance or protected fields return guide KEY (config, fleet or session key). If unclear or unsupported return help TOPIC. Topics: settings, fleet, model, auth, identity, vault, passkey, permissions, directory, doctor, update, queue, agents, steer, session. No prose, shell commands, secrets or extra fields."
    )
}

pub(super) fn guide(key: &str) -> Result<ShellAction, Error> {
    if !keys().any(|name| name == key) {
        return Err(Error::type_error(USAGE));
    }
    let (access, command) = route(key);
    Ok(ShellAction::Continue(format!(
        "Setup guidance only; nothing changed.\n{key} [{access}]: {command}\n"
    )))
}

pub(super) fn list(args: &str) -> Result<ShellAction, Error> {
    let mut words = args.split_ascii_whitespace().skip(1);
    let (filter, json) = match (words.next(), words.next(), words.next()) {
        (None, None, None) => (None, false),
        (Some("--json"), None, None) => (None, true),
        (Some(key), flag @ (None | Some("--json")), None) => (Some(key), flag.is_some()),
        _ => return Err(Error::type_error(USAGE)),
    };
    let mut rows = Vec::new();
    let mut out = String::new();
    for key in keys()
        .filter(|key| filter.is_none_or(|name| key == name || key.split('.').next() == Some(name)))
    {
        let (access, command) = route(&key);
        if json {
            rows.push(Value::object(vec![
                ("key", Value::string(&key)),
                ("access", Value::string(access)),
                ("guidance", Value::string(&command)),
            ]));
        } else {
            out.push_str(&format!("  {key} [{access}]  {command}\n"));
        }
    }
    if rows.is_empty() && out.is_empty() {
        return Err(Error::type_error(USAGE));
    }
    Ok(ShellAction::Continue(if json {
        format!(
            "{}\n",
            Value::object(vec![("settings", Value::Array(rows))]).json()
        )
    } else {
        format!(
            "Settings guide (offline; no values)\n{out}Approval = one fresh decision. Dedicated commands enforce their own checks. Use /settings explain KEY for safe values.\n"
        )
    }))
}
