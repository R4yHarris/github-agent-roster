use crate::json::Value;
use crate::state::{files, locks, secure};
use crate::text::Text;
use crate::{Error, config, domain, paths};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 4096;
const MAX_KEY_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity {
    pub app_id: Option<String>,
    pub private_key_path: Option<PathBuf>,
}

impl AppIdentity {
    fn empty() -> Self {
        Self {
            app_id: None,
            private_key_path: None,
        }
    }

    fn configured(&self) -> bool {
        self.app_id.is_some() && self.private_key_path.is_some()
    }

    fn value(&self) -> Value {
        Value::object(vec![
            ("version", Value::Number(1.0)),
            (
                "app_id",
                self.app_id.as_deref().map_or(Value::Null, Value::string),
            ),
            (
                "private_key_path",
                self.private_key_path
                    .as_ref()
                    .map_or(Value::Null, |path| Value::string(&path.to_string_lossy())),
            ),
        ])
    }
}

pub fn path(environment: &Value) -> Result<Option<PathBuf>, Error> {
    Ok(config::machine_config_root(Some(environment))?
        .map(|root| root.join(".roster").join("app-identity.json")))
}

pub fn ensure(environment: &Value) -> Result<Option<PathBuf>, Error> {
    let Some(path) = path(environment)? else {
        return Ok(None);
    };
    let parent = path.parent().ok_or_else(|| {
        Error::type_error("App identity configuration requires a parent directory.")
    })?;
    secure::private_directory(parent, true)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if secure::linked(&metadata)
                || !metadata.is_file()
                || paths::file_information(&path)?.links != 1
            {
                return Err(secure::path_error(
                    &path,
                    "is linked or not a regular single-link file",
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let gate = gate(&path)?;
            let result = (|| {
                if path.exists() {
                    return Ok(());
                }
                files::atomic_write_bytes(
                    &path,
                    format!("{}\n", AppIdentity::empty().value().pretty()).as_bytes(),
                    MAX_BYTES,
                )?;
                secure::sync_directory(parent)
            })();
            locks::finish(result, gate.finish())?;
        }
        Err(error) => {
            return Err(secure::io_error(
                "Inspect App identity configuration",
                &path,
                error,
            ));
        }
    }
    Ok(Some(path))
}

fn load(environment: &Value) -> Result<AppIdentity, Error> {
    let Some(path) = path(environment)? else {
        return Ok(AppIdentity::empty());
    };
    let parent = path.parent().ok_or_else(|| {
        Error::type_error("App identity configuration requires a parent directory.")
    })?;
    if !secure::private_directory_if_present(parent)? {
        return Ok(AppIdentity::empty());
    }
    let Some(snapshot) = secure::read(&path, MAX_BYTES)? else {
        return Ok(AppIdentity::empty());
    };
    if paths::file_information(&path)?.links != 1 {
        return Err(secure::path_error(&path, "has multiple links"));
    }
    let text = std::str::from_utf8(&snapshot.bytes)
        .map_err(|_| Error::type_error("App identity configuration must be UTF-8."))?;
    let value = crate::json::parse(&Text::from(text))?;
    if value.get("version").and_then(Value::as_number) != Some(1.0) {
        return Err(Error::type_error(
            "Unsupported App identity configuration version.",
        ));
    }
    let field = |name: &str| -> Result<Option<String>, Error> {
        match value.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => {
                let value = text.to_utf8()?;
                if value.trim().is_empty()
                    || value.len() > 1024
                    || value.chars().any(char::is_control)
                {
                    return Err(Error::type_error(
                        "App identity fields must be bounded nonempty strings.",
                    ));
                }
                Ok(Some(value))
            }
            _ => Err(Error::type_error(
                "App identity fields must be strings or null.",
            )),
        }
    };
    let app_id = field("app_id")?;
    let private_key_path = field("private_key_path")?.map(PathBuf::from);
    if app_id.is_some() != private_key_path.is_some() {
        return Err(Error::type_error(
            "App identity configuration requires both app_id and private_key_path; run roster identity clear to reset it.",
        ));
    }
    let identity = AppIdentity {
        app_id,
        private_key_path,
    };
    validate(&identity)?;
    Ok(identity)
}

pub fn resolve(environment: &Value) -> Result<Option<(AppIdentity, &'static str)>, Error> {
    let field = |name: &str| -> Result<Option<String>, Error> {
        Ok(environment
            .get(name)
            .and_then(Value::as_string)
            .and_then(|value| value.to_utf8().ok())
            .filter(|value| !value.trim().is_empty()))
    };
    let app_id = field("GITHUB_APP_ID")?;
    let key = field("GITHUB_APP_PRIVATE_KEY_PATH")?;
    if app_id.is_some() || key.is_some() {
        if app_id.is_none() || key.is_none() {
            return Ok(None);
        }
        let identity = AppIdentity {
            app_id,
            private_key_path: key.map(PathBuf::from),
        };
        validate(&identity)?;
        return Ok(Some((identity, "environment")));
    }
    let identity = load(environment)?;
    if identity.configured() {
        Ok(Some((identity, "machine")))
    } else {
        Ok(None)
    }
}

pub fn status(environment: &Value, cwd: &Path) -> Result<Value, Error> {
    let path = ensure(environment)?;
    let resolved = resolve(environment);
    let mut result = Value::object(vec![
        ("configured", Value::Boolean(false)),
        ("envPresent", Value::Boolean(false)),
        ("keyFileExists", Value::Boolean(false)),
        ("authenticated", Value::Boolean(false)),
    ]);
    if let Some(path) = path {
        domain::put(&mut result, "path", Value::string(&path.to_string_lossy()))?;
    }
    let (identity, source) = match resolved {
        Ok(Some(value)) => value,
        Ok(None) => {
            let present = ["GITHUB_APP_ID", "GITHUB_APP_PRIVATE_KEY_PATH"]
                .iter()
                .filter(|name| {
                    environment
                        .get(name)
                        .and_then(Value::as_string)
                        .and_then(|value| value.to_utf8().ok())
                        .is_some_and(|value| !value.trim().is_empty())
                })
                .count();
            if present == 1 {
                domain::put(
                    &mut result,
                    "keyWarning",
                    Value::string(
                        "Complete GITHUB_APP_ID and GITHUB_APP_PRIVATE_KEY_PATH together; Roster never mixes environment and machine identity fields.",
                    ),
                )?;
            }
            return Ok(result);
        }
        Err(error) => {
            domain::put(&mut result, "keyWarning", Value::string(&error.message))?;
            return Ok(result);
        }
    };
    domain::put(&mut result, "configured", Value::Boolean(true))?;
    domain::put(&mut result, "source", Value::string(source))?;
    domain::put(
        &mut result,
        "envPresent",
        Value::Boolean(source == "environment"),
    )?;
    if let Some(id) = identity.app_id {
        domain::put(&mut result, "appId", Value::string(&id))?;
    }
    if let Some(key) = identity.private_key_path {
        domain::put(
            &mut result,
            "privateKeyPath",
            Value::string(&key.to_string_lossy()),
        )?;
        let installation = config::default_installation_root(environment)?;
        match validate_key(&key, cwd, Some(&installation)) {
            Ok(()) => domain::put(&mut result, "keyFileExists", Value::Boolean(true))?,
            Err(error) => domain::put(&mut result, "keyWarning", Value::string(&error.message))?,
        }
    }
    Ok(result)
}

pub fn readiness(environment: &Value, cwd: &Path) -> Result<&'static str, Error> {
    let status = status(environment, cwd)?;
    if status.get("keyWarning").is_some() {
        return Ok("blocked; check /identity status");
    }
    if status.get("configured") != Some(&Value::Boolean(true)) {
        return Ok("not configured; use /identity setup --id ID --key PATH");
    }
    if crate::github::validate_app_configuration(environment).is_err() {
        return Ok("configured; check the App adapter with /doctor (ROSTER_NODE20)");
    }
    Ok(if domain::is_text(status.get("source"), "machine") {
        "configured (machine); authentication not verified"
    } else {
        "configured (environment); authentication not verified"
    })
}

pub fn setup(
    environment: &Value,
    cwd: &Path,
    installation: &Path,
    app_id: &str,
    key: &Path,
    replace: bool,
) -> Result<PathBuf, Error> {
    let Some(path) = ensure(environment)? else {
        return Err(Error::type_error(
            "App identity setup requires a machine home; set ROSTER_MACHINE_HOME or HOME/USERPROFILE.",
        ));
    };
    if !key.is_absolute() {
        return Err(Error::type_error(
            "GitHub App private-key path must be absolute.",
        ));
    }
    let identity = AppIdentity {
        app_id: Some(app_id.to_owned()),
        private_key_path: Some(paths::absolute(key)?),
    };
    validate(&identity)?;
    if let Some(key) = &identity.private_key_path {
        validate_key(key, cwd, Some(installation))?;
    }
    let gate = gate(&path)?;
    let result = (|| {
        let current = load(environment)?;
        if current.configured() && !replace {
            return Err(Error::type_error(
                "App identity is already configured. Use --replace to explicitly change it.",
            ));
        }
        save(&path, &identity)?;
        Ok(path.clone())
    })();
    locks::finish(result, gate.finish())
}

pub fn clear(environment: &Value) -> Result<PathBuf, Error> {
    let Some(path) = ensure(environment)? else {
        return Err(Error::type_error(
            "App identity clearing requires a machine home.",
        ));
    };
    let gate = gate(&path)?;
    let result = (|| {
        save(&path, &AppIdentity::empty())?;
        Ok(path.clone())
    })();
    locks::finish(result, gate.finish())
}

fn gate(path: &Path) -> Result<locks::Gate, Error> {
    for _ in 0..20 {
        if let Some(gate) = locks::Gate::try_acquire(path)? {
            return Ok(gate);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Err(Error::type_error(
        "App identity configuration is busy; retry after the other Roster process releases it.",
    ))
}

fn save(path: &Path, identity: &AppIdentity) -> Result<(), Error> {
    let parent = path.parent().ok_or_else(|| {
        Error::type_error("App identity configuration requires a parent directory.")
    })?;
    secure::private_directory(parent, true)?;
    files::atomic_write_bytes(
        path,
        format!("{}\n", identity.value().pretty()).as_bytes(),
        MAX_BYTES,
    )?;
    secure::sync_directory(parent)
}

fn validate(identity: &AppIdentity) -> Result<(), Error> {
    if let Some(id) = &identity.app_id
        && (id.is_empty()
            || id.len() > 20
            || id.starts_with('0')
            || !id.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(Error::type_error(
            "GitHub App ID must be a bounded positive numeric identifier.",
        )
        .coded("ROSTER_GITHUB_APP"));
    }
    if let Some(path) = &identity.private_key_path
        && (!path.is_absolute() || path.to_string_lossy().chars().any(char::is_control))
    {
        return Err(Error::type_error(
            "GitHub App private-key path must be absolute and free of controls.",
        )
        .coded("ROSTER_GITHUB_APP"));
    }
    Ok(())
}

fn validate_key(path: &Path, cwd: &Path, installation: Option<&Path>) -> Result<(), Error> {
    secure::check_components(path)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| secure::io_error("Inspect App private key", path, error))?;
    if secure::linked(&metadata) || !metadata.is_file() || paths::file_information(path)?.links != 1
    {
        return Err(Error::type_error(
            "App private key must be a regular single-link file outside repositories.",
        ));
    }
    if metadata.len() == 0 || metadata.len() > MAX_KEY_BYTES {
        return Err(Error::type_error(
            "App private key must be nonempty and bounded to 64 KiB.",
        ));
    }
    let project = paths::resolve_project_root(cwd)?;
    if (project
        .join(".git")
        .try_exists()
        .map_err(|error| secure::io_error("Inspect project", &project, error))?
        && within(&project, path)?)
        || if let Some(root) = installation {
            within(root, path)?
        } else {
            false
        }
    {
        return Err(Error::type_error(
            "App private key must stay outside the repository and installation checkout.",
        ));
    }
    Ok(())
}

fn within(root: &Path, path: &Path) -> Result<bool, Error> {
    let normalize = |path: &Path| -> Result<String, Error> {
        let value = paths::absolute(path)?.to_string_lossy().replace('\\', "/");
        Ok(if cfg!(windows) {
            value.to_ascii_lowercase()
        } else {
            value
        })
    };
    let root = normalize(root)?;
    let path = normalize(path)?;
    Ok(path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/'))))
}

pub fn format_status(status: &Value) -> Result<String, Error> {
    let field = |name: &str| {
        status
            .get(name)
            .and_then(Value::as_string)
            .and_then(|value| value.to_utf8().ok())
            .unwrap_or_else(|| "-".to_owned())
    };
    let configured = status.get("configured") == Some(&Value::Boolean(true));
    let exists = status.get("keyFileExists") == Some(&Value::Boolean(true));
    let mut lines = vec![
        format!(
            "GitHub App identity: {}",
            if configured {
                "configured"
            } else {
                "not configured"
            }
        ),
        format!("Source: {}", field("source")),
        format!("App ID: {}", field("appId")),
        format!("Private-key path: {}", field("privateKeyPath")),
        format!("Key file: {}", if exists { "present" } else { "missing" }),
        "Authenticated: not verified (offline status only).".to_owned(),
        format!("Machine state: {}", field("path")),
        "Use roster identity setup --id ID --key PATH, or /identity setup --id ID --key PATH."
            .to_owned(),
    ];
    if let Some(warning) = status.get("keyWarning").and_then(Value::as_string) {
        lines.push(format!("Warning: {}", warning.to_utf8()?));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_state_is_private_explicit_and_atomic() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-app-identity-{}", files::nonce()?));
        let project = root.join("project");
        let external = root.join("external");
        files::create_private_directories(&project)?;
        files::create_private_directories(&external)?;
        let key = external.join("app.pem");
        fs::write(&key, "fixture")?;
        let environment = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.to_string_lossy()),
        )]);
        assert!(ensure(&environment)?.is_some());
        assert!(resolve(&environment)?.is_none());
        assert!(readiness(&environment, &root)?.contains("not configured"));
        let path = setup(&environment, &project, &project, "42", &key, false)?;
        assert!(readiness(&environment, &root)?.starts_with("configured"));
        assert!(validate_key(&key, &root, Some(&external)).is_err());
        fs::create_dir(project.join(".git"))?;
        let internal = project.join("inside.pem");
        fs::write(&internal, "fixture")?;
        assert!(validate_key(&internal, &project, None).is_err());
        assert!(path.is_file());
        assert_eq!(
            resolve(&environment)?.map(|(identity, _)| identity.app_id),
            Some(Some("42".to_owned()))
        );
        assert!(setup(&environment, &project, &project, "43", &key, false).is_err());
        setup(&environment, &project, &project, "43", &key, true)?;
        let onboarding = crate::onboard::check_app_identity(&project, Some(&environment))?;
        assert_eq!(onboarding.get("configured"), Some(&Value::Boolean(true)));
        assert!(crate::onboard::format_app_identity(&onboarding)?.contains("configured (machine)"));
        assert!(
            setup(
                &environment,
                &project,
                &project,
                "44",
                &project.join("inside.pem"),
                true
            )
            .is_err()
        );
        clear(&environment)?;
        assert!(resolve(&environment)?.is_none());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
