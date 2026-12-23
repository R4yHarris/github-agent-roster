use crate::json::Value;
use crate::state::redaction;
use crate::text::Text;
use crate::{Error, MAX_SAFE_INTEGER, config, domain, settings};
use std::path::{Path, PathBuf};

pub(super) fn endpoint_host(base_url: &str) -> Option<String> {
    let url = url::Url::parse(base_url).ok()?;
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

pub fn private_config_path(installation: &Path, cwd: &Path) -> Result<PathBuf, Error> {
    let env_val = crate::ask::environment_value_from_process();
    Ok(
        config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?
            .join(".roster")
            .join("config.yml"),
    )
}

pub fn public_config(
    installation: &Path,
    cwd: &Path,
    env: Option<&Value>,
) -> Result<String, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let file = config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?
        .join(".roster")
        .join("config.yml");
    let (cfg, is_defaults) = match settings::read_config_file(&file) {
        Ok(source) => (config::parse(&source)?, false),
        Err(error) if error.code == Some("ENOENT") => (config::defaults()?, true),
        Err(error) => return Err(error),
    };
    let formatted = config::format(cfg.as_value())?;
    let api_key_env = cfg
        .as_value()
        .get("llm")
        .and_then(|l| l.get("api_key_env"))
        .and_then(Value::as_string)
        .cloned()
        .unwrap_or_else(|| Text::from("ROSTER_API_KEY"));
    let redaction_cfg = redaction::Config {
        environment: env_val,
        api_key_env,
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let redacted = redaction::evidence(&formatted, &redaction_cfg).to_utf8()?;
    let pem_re = regex_lite::Regex::new(r#"(?i)"(?:\\.|[^"\\])*\.pem(?:\\.|[^"\\])*""#)
        .map_err(|error| Error::new("Error", error.to_string()))?;
    let safe_text = pem_re.replace_all(&redacted, "\"[redacted PEM path]\"");
    let prefix = if is_defaults {
        "Private config has not been written; showing installed defaults.\n"
    } else {
        ""
    };
    Ok(format!("{prefix}{safe_text}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSettingValue {
    Text(String),
    Boolean(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigSetting {
    pub field: &'static str,
    pub value: ConfigSettingValue,
}

pub fn config_setting(
    key: &str,
    value: &str,
    env: Option<&Value>,
    api_key_env: Option<&str>,
) -> Result<ConfigSetting, Error> {
    let env_val = env
        .cloned()
        .unwrap_or_else(crate::ask::environment_value_from_process);
    let redaction_cfg = redaction::Config {
        environment: env_val,
        api_key_env: api_key_env.map_or_else(|| Text::from("ROSTER_API_KEY"), Text::from),
        ..redaction::Config::default()
    };
    redaction_cfg.validate()?;
    let redacted = redaction::evidence(&Text::from(value), &redaction_cfg).to_utf8()?;
    let secret_or_policy_re = regex_lite::Regex::new(r"(?i)\.pem\b|\bagent-policy\b")
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if secret_or_policy_re.is_match(value) || redacted != value {
        return Err(Error::type_error(
            "Config set refuses secrets, PEM paths, endpoints, and policy.",
        ));
    }
    if matches!(key, "openshell.enabled" | "openshell_enabled") {
        if !["on", "off", "true", "false"].contains(&value) {
            return Err(Error::type_error(
                "Config openshell.enabled must be true or false.",
            ));
        }
        return Ok(ConfigSetting {
            field: "openshell.enabled",
            value: ConfigSettingValue::Boolean(matches!(value, "on" | "true")),
        });
    }
    if matches!(key, "openshell.runtime_path" | "openshell.prover_path") {
        crate::openshell::validate_local_path_arg(value, key)?;
        return Ok(ConfigSetting {
            field: if key == "openshell.runtime_path" {
                "openshell.runtime_path"
            } else {
                "openshell.prover_path"
            },
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if key == "openshell.gateway_url" {
        let parsed = config::base_url(&Text::from(value), "openshell.gateway_url")?;
        if let Some(host) = parsed.host_str() {
            if crate::openshell::is_forbidden_metadata_host(host) {
                return Err(Error::type_error(
                    "openshell.gateway_url denies cloud metadata endpoints.",
                ));
            }
        }
        return Ok(ConfigSetting {
            field: "openshell.gateway_url",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if key == "openshell.sandbox_image" {
        if value.trim().is_empty()
            || value.starts_with('-')
            || value.bytes().any(|b| matches!(b, 0..=32 | 127))
        {
            return Err(Error::type_error(
                "openshell.sandbox_image must be a valid image reference without whitespace.",
            ));
        }
        return Ok(ConfigSetting {
            field: "openshell.sandbox_image",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    let forbidden_re = regex_lite::Regex::new(r"(?i)\.pem\b|https?://|\bagent-policy\b")
        .map_err(|error| Error::new("Error", error.to_string()))?;
    if forbidden_re.is_match(value) {
        return Err(Error::type_error(
            "Config set refuses secrets, PEM paths, endpoints, and policy.",
        ));
    }
    if matches!(key, "effort" | "llm.effort") {
        if !["l", "m", "h", "x", "none"].contains(&value) {
            return Err(Error::type_error(
                "Config effort must be l, m, h, x, or none.",
            ));
        }
        return Ok(ConfigSetting {
            field: "effort",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if matches!(
        key,
        "context"
            | "context-budget"
            | "context_budget"
            | "context.budget"
            | "context_chars"
            | "seat.context_chars"
    ) {
        let valid = !value.is_empty()
            && !value.starts_with('0')
            && value.bytes().all(|b| b.is_ascii_digit())
            && value
                .parse::<u64>()
                .ok()
                .is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n));
        if !valid {
            return Err(Error::type_error(
                "Config context budget must be a positive safe integer.",
            ));
        }
        return Ok(ConfigSetting {
            field: "context_budget",
            value: ConfigSettingValue::Text(value.to_owned()),
        });
    }
    if matches!(key, "statusbar" | "debug") {
        if !["on", "off", "true", "false"].contains(&value) {
            return Err(Error::type_error(
                "Config session toggle must be on or off.",
            ));
        }
        let field = if key == "statusbar" {
            "statusbar"
        } else {
            "debug"
        };
        return Ok(ConfigSetting {
            field,
            value: ConfigSettingValue::Boolean(matches!(value, "on" | "true")),
        });
    }
    Err(Error::type_error(
        "Config set allows only effort, context budget, statusbar, and debug.",
    ))
}

pub async fn set_config_value(
    installation: &Path,
    cwd: &Path,
    field: &str,
    value: &str,
    token: Option<&crate::cancel::CancellationToken>,
) -> Result<Value, Error> {
    let env_val = crate::ask::environment_value_from_process();
    let root = config::resolve_config_root_with_env(installation, cwd, Some(&env_val))?;
    let previous = settings::read_private_file(&root, settings::Name::Config)?;
    let mut cfg = match &previous {
        Some(src) => config::parse(src)?.as_value().clone(),
        None => config::load(installation, cwd, &env_val)?
            .config
            .as_value()
            .clone(),
    };
    match field {
        "model" => {
            let mut llm = cfg
                .get("llm")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut llm, "model", Value::string(value))?;
            domain::put(&mut cfg, "llm", llm)?;
        }
        "effort" => {
            let mut llm = cfg
                .get("llm")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut llm, "effort", Value::string(value))?;
            domain::put(&mut llm, "effort_override", Value::string(value))?;
            domain::put(&mut cfg, "llm", llm)?;
        }
        "context_budget" => {
            let budget = value
                .parse::<u64>()
                .ok()
                .filter(|n| (1..=MAX_SAFE_INTEGER).contains(n))
                .ok_or_else(|| {
                    Error::type_error("Config context budget must be a positive safe integer.")
                })?;
            let mut seat = cfg
                .get("seat")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(&mut seat, "context_chars", Value::Number(budget as f64))?;
            domain::put(&mut cfg, "seat", seat)?;
            if let Some(mut ctx) = cfg.get("context").cloned() {
                domain::put(&mut ctx, "budget", Value::Number(budget as f64))?;
                domain::put(&mut cfg, "context", ctx)?;
            }
        }
        "openshell.enabled" => {
            let mut openshell = cfg
                .get("openshell")
                .cloned()
                .unwrap_or_else(|| Value::object(Vec::new()));
            domain::put(
                &mut openshell,
                "enabled",
                Value::Boolean(matches!(value, "true" | "on")),
            )?;
            domain::put(&mut cfg, "openshell", openshell)?;
        }
        "openshell.runtime_path"
        | "openshell.prover_path"
        | "openshell.gateway_url"
        | "openshell.sandbox_image" => {
            let subkey = field.strip_prefix("openshell.").unwrap_or(field);
            let mut openshell = cfg
                .get("openshell")
                .cloned()
                .unwrap_or_else(|| Value::object(vec![("enabled", Value::Boolean(false))]));
            if openshell.get("enabled").is_none() {
                domain::put(&mut openshell, "enabled", Value::Boolean(false))?;
            }
            domain::put(&mut openshell, subkey, Value::string(value))?;
            domain::put(&mut cfg, "openshell", openshell)?;
        }
        _ => {
            return Err(Error::type_error(
                "Unsupported private configuration setting",
            ));
        }
    }
    let formatted = config::format(&cfg)?;
    let validated = config::parse(&formatted)?.as_value().clone();
    if root.join(".git").exists() || root.join(".gitignore").exists() {
        settings::ensure_private_files_ignored(&root, &[settings::Name::Config], token).await?;
    }
    settings::write_private_documents(
        &root,
        &[settings::Document {
            name: settings::Name::Config,
            source: formatted,
            expected_source: Some(previous),
        }],
    )?;
    Ok(validated)
}
