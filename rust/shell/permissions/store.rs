use crate::json::Value;
use crate::state::{files, locks, secure};
use crate::text::Text;
use crate::{Error, paths};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_GRANTS: usize = 256;
const MAX_TEXT: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) enum Scope {
    Session,
    Permanent,
}

impl Scope {
    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Permanent => "permanent",
        }
    }

    pub(in crate::shell) fn parse(value: &str) -> Option<Self> {
        match value {
            "session" => Some(Self::Session),
            "permanent" => Some(Self::Permanent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::shell) struct Grant {
    pub(in crate::shell) id: String,
    key: String,
    pub(in crate::shell) description: String,
    pub(in crate::shell) scope: Scope,
}

impl Grant {
    pub(in crate::shell) fn short_id(&self) -> &str {
        self.id.get(..12).unwrap_or(&self.id)
    }

    fn value(&self) -> Value {
        Value::object(vec![
            ("id", Value::string(&self.id)),
            ("key", Value::string(&self.key)),
            ("description", Value::string(&self.description)),
            ("scope", Value::string(self.scope.label())),
        ])
    }

    fn parse(value: &Value, scope: Scope) -> Result<Self, Error> {
        let field = |name: &str| -> Result<String, Error> {
            let text = value.get(name).and_then(Value::as_string).ok_or_else(|| {
                Error::type_error("Permission configuration contains an invalid grant.")
            })?;
            let text = text.to_utf8()?;
            if text.len() > MAX_TEXT || text.chars().any(char::is_control) {
                return Err(Error::type_error(
                    "Permission configuration contains invalid grant text.",
                ));
            }
            Ok(text)
        };
        let id = field("id")?;
        let key = field("key")?;
        let description = field("description")?;
        let parsed_scope = field("scope")?;
        if key.is_empty()
            || description.is_empty()
            || id != fingerprint(&key)
            || Scope::parse(&parsed_scope) != Some(scope)
        {
            return Err(Error::type_error(
                "Permission configuration has an invalid grant identity or scope.",
            ));
        }
        Ok(Self {
            id,
            key,
            description,
            scope,
        })
    }
}

pub(in crate::shell) struct PermissionStore {
    root: PathBuf,
    session_id: String,
    permanent: Vec<Grant>,
    session: Vec<Grant>,
}

impl PermissionStore {
    pub(in crate::shell) fn open(root: &Path, session_id: &str) -> Result<Self, Error> {
        if session_id.is_empty()
            || session_id.len() > 64
            || !session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(Error::type_error("Invalid permission session identity."));
        }
        let mut store = Self {
            root: root.to_path_buf(),
            session_id: session_id.to_owned(),
            permanent: Vec::new(),
            session: Vec::new(),
        };
        store.permanent = store.load(Scope::Permanent)?;
        store.session = store.load(Scope::Session)?;
        Ok(store)
    }

    pub(in crate::shell) fn session_id(&self) -> &str {
        &self.session_id
    }

    pub(in crate::shell) fn path(&self, scope: Scope) -> PathBuf {
        match scope {
            Scope::Permanent => self.root.join("permissions").join("permanent.json"),
            Scope::Session => self
                .root
                .join("permissions")
                .join(format!("session-{}.json", self.session_id)),
        }
    }

    pub(in crate::shell) fn grants(&self, scope: Scope) -> &[Grant] {
        match scope {
            Scope::Permanent => &self.permanent,
            Scope::Session => &self.session,
        }
    }

    pub(in crate::shell) fn matching(&self, key: &str) -> Option<&Grant> {
        self.permanent
            .iter()
            .chain(&self.session)
            .find(|grant| grant.key == key)
    }

    pub(in crate::shell) fn refresh(&mut self) -> Result<(), Error> {
        self.refresh_scope(Scope::Permanent)?;
        self.refresh_scope(Scope::Session)
    }

    fn refresh_scope(&mut self, scope: Scope) -> Result<(), Error> {
        let grants = self.load(scope)?;
        match scope {
            Scope::Permanent => self.permanent = grants,
            Scope::Session => self.session = grants,
        }
        Ok(())
    }

    fn gate(&self) -> Result<locks::Gate, Error> {
        let path = self.path(Scope::Permanent);
        let parent = path.parent().ok_or_else(|| {
            Error::type_error("Permission configuration requires a parent directory.")
        })?;
        secure::private_directory(parent, true)?;
        for _ in 0..20 {
            if let Some(gate) = locks::Gate::try_acquire(&path)? {
                return Ok(gate);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(Error::type_error(
            "Permission configuration is busy in another Roster process; retry after it releases the lock.",
        ))
    }

    pub(in crate::shell) fn record(
        &mut self,
        key: &str,
        description: &str,
        scope: Scope,
    ) -> Result<Grant, Error> {
        if key.is_empty() || key.len() > MAX_TEXT {
            return Err(Error::type_error(
                "Permission identity is empty or too large to record.",
            ));
        }
        let description = description
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>();
        if description.is_empty() || description.len() > MAX_TEXT {
            return Err(Error::type_error(
                "Permission description is empty or too large to record.",
            ));
        }
        let gate = self.gate()?;
        let result = (|| {
            self.refresh_scope(scope)?;
            let grants = match scope {
                Scope::Permanent => &mut self.permanent,
                Scope::Session => &mut self.session,
            };
            if let Some(existing) = grants.iter().find(|grant| grant.key == key) {
                return Ok(existing.clone());
            }
            if grants.len() >= MAX_GRANTS {
                return Err(Error::type_error(
                    "Permission configuration is full (256 grants); revoke a grant before recording another.",
                ));
            }
            let grant = Grant {
                id: fingerprint(key),
                key: key.to_owned(),
                description,
                scope,
            };
            grants.push(grant.clone());
            if let Err(error) = self.save(scope) {
                match scope {
                    Scope::Permanent => &mut self.permanent,
                    Scope::Session => &mut self.session,
                }
                .pop();
                return Err(error);
            }
            Ok(grant)
        })();
        locks::finish(result, gate.finish())
    }

    pub(in crate::shell) fn revoke(
        &mut self,
        prefix: &str,
        scope: Option<Scope>,
    ) -> Result<usize, Error> {
        if prefix.len() < 8 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::type_error(
                "Use at least 8 hexadecimal characters from a permission ID.",
            ));
        }
        let prefix = prefix.to_ascii_lowercase();
        let scopes = match scope {
            Some(scope) => vec![scope],
            None => vec![Scope::Session, Scope::Permanent],
        };
        let gate = self.gate()?;
        let result = (|| {
            for scope in &scopes {
                self.refresh_scope(*scope)?;
            }
            let matches = scopes
                .iter()
                .flat_map(|scope| {
                    self.grants(*scope)
                        .iter()
                        .filter(|grant| grant.id.starts_with(prefix.as_str()))
                        .map(|grant| grant.id.as_str())
                })
                .collect::<std::collections::BTreeSet<_>>();
            if matches.is_empty() {
                return Ok(0);
            }
            if matches.len() > 1 {
                return Err(Error::type_error(
                    "Permission ID prefix is ambiguous; use more characters.",
                ));
            }
            let mut removed = 0;
            for scope in scopes {
                let before = self.grants(scope).len();
                let retained = self
                    .grants(scope)
                    .iter()
                    .filter(|grant| !grant.id.starts_with(&prefix))
                    .cloned()
                    .collect::<Vec<_>>();
                if retained.len() != before {
                    let old = match scope {
                        Scope::Permanent => std::mem::replace(&mut self.permanent, retained),
                        Scope::Session => std::mem::replace(&mut self.session, retained),
                    };
                    if let Err(error) = self.save(scope) {
                        match scope {
                            Scope::Permanent => self.permanent = old,
                            Scope::Session => self.session = old,
                        }
                        return Err(error);
                    }
                    removed += before - self.grants(scope).len();
                }
            }
            Ok(removed)
        })();
        locks::finish(result, gate.finish())
    }

    pub(in crate::shell) fn clear(&mut self, scope: Option<Scope>) -> Result<usize, Error> {
        let scopes = match scope {
            Some(scope) => vec![scope],
            None => vec![Scope::Session, Scope::Permanent],
        };
        let gate = self.gate()?;
        let result = (|| {
            for scope in &scopes {
                self.refresh_scope(*scope)?;
            }
            let mut removed = 0;
            for scope in scopes {
                let old = match scope {
                    Scope::Permanent => std::mem::take(&mut self.permanent),
                    Scope::Session => std::mem::take(&mut self.session),
                };
                if !old.is_empty() {
                    if let Err(error) = self.save(scope) {
                        match scope {
                            Scope::Permanent => self.permanent = old,
                            Scope::Session => self.session = old,
                        }
                        return Err(error);
                    }
                    removed += old.len();
                }
            }
            Ok(removed)
        })();
        locks::finish(result, gate.finish())
    }

    fn load(&self, scope: Scope) -> Result<Vec<Grant>, Error> {
        let path = self.path(scope);
        if !secure::private_directory_if_present(path.parent().unwrap_or(&self.root))? {
            return Ok(Vec::new());
        }
        let Some(snapshot) = secure::read(&path, MAX_BYTES)? else {
            return Ok(Vec::new());
        };
        if paths::file_information(&path)?.links != 1 {
            return Err(secure::path_error(&path, "has multiple links"));
        }
        let value = crate::json::parse(&Text::from(
            String::from_utf8_lossy(&snapshot.bytes).as_ref(),
        ))?;
        if value.get("version").and_then(Value::as_number) != Some(1.0) {
            return Err(Error::type_error(
                "Unsupported permission configuration version.",
            ));
        }
        let Some(Value::Array(values)) = value.get("grants") else {
            return Err(Error::type_error(
                "Permission configuration requires a grants array.",
            ));
        };
        if values.len() > MAX_GRANTS {
            return Err(Error::type_error(
                "Permission configuration exceeds 256 grants.",
            ));
        }
        let mut grants = Vec::new();
        for value in values {
            let grant = Grant::parse(value, scope)?;
            if grants
                .iter()
                .any(|existing: &Grant| existing.id == grant.id)
            {
                return Err(Error::type_error(
                    "Permission configuration contains a duplicate grant.",
                ));
            }
            grants.push(grant);
        }
        Ok(grants)
    }

    fn save(&self, scope: Scope) -> Result<(), Error> {
        let path = self.path(scope);
        let parent = path.parent().ok_or_else(|| {
            Error::type_error("Permission configuration requires a parent directory.")
        })?;
        secure::private_directory(parent, true)?;
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            if secure::linked(&metadata)
                || !metadata.is_file()
                || paths::file_information(&path)?.links != 1
            {
                return Err(secure::path_error(
                    &path,
                    "is linked or not a regular single-link file",
                ));
            }
        } else if let Err(error) = fs::symlink_metadata(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                return Err(secure::io_error(
                    "Inspect permission configuration",
                    &path,
                    error,
                ));
            }
        }
        let value = Value::object(vec![
            ("version", Value::Number(1.0)),
            (
                "grants",
                Value::Array(self.grants(scope).iter().map(Grant::value).collect()),
            ),
        ]);
        let bytes = format!("{}\n", value.pretty());
        files::atomic_write_bytes(&path, bytes.as_bytes(), MAX_BYTES)?;
        secure::sync_directory(parent)
    }
}

fn fingerprint(key: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(key.as_bytes());
    format!("{:x}", digest.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<PathBuf, Error> {
        let root = std::env::temp_dir().join(format!("roster-permissions-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        Ok(root)
    }

    #[test]
    fn grants_are_exact_scoped_and_revocable() -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let mut first = PermissionStore::open(&root, "first")?;
        let session = first.record("workspace:copy:A->B", "copy A to B", Scope::Session)?;
        first.record("workspace:copy:A->C", "copy A to C", Scope::Permanent)?;
        assert_eq!(
            first
                .matching("workspace:copy:A->B")
                .ok_or("missing session grant")?
                .scope,
            Scope::Session
        );
        assert_eq!(
            first
                .matching("workspace:copy:A->C")
                .ok_or("missing permanent grant")?
                .scope,
            Scope::Permanent
        );
        assert!(first.matching("workspace:copy:A->D").is_none());
        let reopened = PermissionStore::open(&root, "second")?;
        assert!(reopened.matching("workspace:copy:A->B").is_none());
        assert_eq!(
            reopened
                .matching("workspace:copy:A->C")
                .ok_or("missing permanent grant")?
                .scope,
            Scope::Permanent
        );
        assert_eq!(
            first.revoke(
                session.id.get(..8).ok_or("missing ID prefix")?,
                Some(Scope::Session)
            )?,
            1
        );
        assert!(
            PermissionStore::open(&root, "first")?
                .matching("workspace:copy:A->B")
                .is_none()
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn invalid_configuration_fails_closed() -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        files::create_private_directories(&root.join("permissions"))?;
        fs::write(root.join("permissions").join("permanent.json"), b"{invalid")?;
        assert!(PermissionStore::open(&root, "first").is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn concurrent_stores_refresh_and_clear_each_scope() -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let mut first = PermissionStore::open(&root, "first")?;
        let mut second = PermissionStore::open(&root, "second")?;
        first.record("workspace:A", "A", Scope::Permanent)?;
        second.record("workspace:B", "B", Scope::Permanent)?;
        first.refresh()?;
        assert!(first.matching("workspace:A").is_some());
        assert!(first.matching("workspace:B").is_some());
        assert_eq!(first.clear(Some(Scope::Permanent))?, 2);
        second.refresh()?;
        assert!(second.matching("workspace:A").is_none());
        assert!(second.matching("workspace:B").is_none());
        second.record("workspace:C", "C", Scope::Session)?;
        second.record("workspace:D", "D", Scope::Permanent)?;
        assert_eq!(second.clear(None)?, 2);
        assert!(second.matching("workspace:C").is_none());
        assert!(second.matching("workspace:D").is_none());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
