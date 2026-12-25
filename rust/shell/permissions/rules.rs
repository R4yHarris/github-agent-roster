use super::policy::{
    Action, Decision, Effect, Kind, Scope, hard_deny, pattern_matches, safe_read_only_git,
};
use crate::json::Value;
use crate::state::{files, locks, secure};
use crate::text::Text;
use crate::{Error, paths};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 256 * 1024;
const MAX_RULES: usize = 256;
const MAX_DIRECTORIES: usize = 64;
const MAX_PATTERN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::shell) struct Rule {
    pub(in crate::shell) id: String,
    pub(in crate::shell) effect: Effect,
    pub(in crate::shell) kind: Kind,
    pub(in crate::shell) pattern: String,
    pub(in crate::shell) scope: Scope,
}

impl Rule {
    pub(in crate::shell) fn short_id(&self) -> &str {
        self.id.get(..12).unwrap_or(&self.id)
    }

    pub(in crate::shell) fn parse(effect: Effect, raw: &str, scope: Scope) -> Result<Self, Error> {
        let raw = raw.trim().trim_matches(['"', '\'']).trim();
        let (kind, pattern) = if let Some((kind, tail)) = raw.split_once('(') {
            let pattern = tail.strip_suffix(')').ok_or_else(|| {
                Error::type_error(
                    "Permission rules use Kind(pattern), for example Shell(git status*).",
                )
            })?;
            (kind.trim(), pattern.trim())
        } else if let Some((kind, pattern)) = ["fs:read:", "fs:write:", "fs:delete:", "cmd:host:"]
            .iter()
            .find_map(|prefix| {
                raw.get(..prefix.len())
                    .filter(|head| head.eq_ignore_ascii_case(prefix))
                    .and_then(|_| raw.get(prefix.len()..))
                    .map(|pattern| (prefix.trim_end_matches(':'), pattern))
            })
        {
            (kind, pattern.trim())
        } else if let Some((kind, pattern)) = raw
            .split_once(':')
            .filter(|(kind, _)| Kind::parse(kind).is_some())
        {
            (kind, pattern.trim())
        } else {
            (raw, "*")
        };
        let kind = Kind::parse(kind).ok_or_else(|| Error::type_error("Unknown permission rule kind. Use Read, Write, Delete, Shell, Git, Network, Mcp or Tool."))?;
        let pattern = pattern.trim_matches(['"', '\'']);
        if pattern.is_empty()
            || pattern.len() > MAX_PATTERN
            || pattern.chars().any(char::is_control)
        {
            return Err(Error::type_error(
                "Permission patterns must be nonempty, bounded to 512 bytes and free of controls.",
            ));
        }
        if kind.path()
            && Path::new(pattern)
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        {
            return Err(Error::type_error(
                "Permission path patterns cannot traverse parent directories.",
            ));
        }
        if effect == Effect::Allow
            && pattern == "*"
            && matches!(
                kind,
                Kind::Shell
                    | Kind::Write
                    | Kind::Delete
                    | Kind::Git
                    | Kind::Network
                    | Kind::Mcp
                    | Kind::Tool
            )
        {
            return Err(Error::type_error(
                "Blanket allow rules are refused for mutating, shell, network and MCP tools; name an exact target.",
            ));
        }
        if effect == Effect::Allow
            && matches!(kind, Kind::Write | Kind::Delete)
            && broad_pattern(pattern)
        {
            return Err(Error::type_error(
                "Refusing broad write/delete rules for roots, drives, homes or system directories; name a bounded child path.",
            ));
        }
        let id = fingerprint(&format!(
            "rule|{}|{}|{}|{}",
            scope.label(),
            effect.label(),
            kind.label(),
            pattern
        ));
        Ok(Self {
            id,
            effect,
            kind,
            pattern: pattern.to_owned(),
            scope,
        })
    }

    fn value(&self) -> Value {
        Value::object(vec![
            ("id", Value::string(&self.id)),
            ("effect", Value::string(self.effect.label())),
            ("kind", Value::string(self.kind.label())),
            ("pattern", Value::string(&self.pattern)),
            ("scope", Value::string(self.scope.label())),
        ])
    }

    fn from_value(value: &Value, scope: Scope) -> Result<Self, Error> {
        let field = |name: &str| -> Result<String, Error> {
            value
                .get(name)
                .and_then(Value::as_string)
                .ok_or_else(|| Error::type_error("Invalid permission rule configuration."))?
                .to_utf8()
        };
        let effect = Effect::parse(&field("effect")?)
            .ok_or_else(|| Error::type_error("Invalid permission rule effect."))?;
        let kind = Kind::parse(&field("kind")?)
            .ok_or_else(|| Error::type_error("Invalid permission rule kind."))?;
        let pattern = field("pattern")?;
        let actual_scope = Scope::parse(&field("scope")?)
            .ok_or_else(|| Error::type_error("Invalid permission rule scope."))?;
        let rule = Self::parse(
            effect,
            &format!("{}({pattern})", kind.label()),
            actual_scope,
        )?;
        if rule.id != field("id")? || actual_scope != scope {
            return Err(Error::type_error(
                "Permission rule identity or scope does not match its configuration.",
            ));
        }
        Ok(rule)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::shell) enum Access {
    Read,
    Write,
}

impl Access {
    pub(in crate::shell) fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "read" | "read-only" | "ro" => Some(Self::Read),
            "write" | "read-write" | "rw" => Some(Self::Write),
            _ => None,
        }
    }

    pub(in crate::shell) fn label(self) -> &'static str {
        match self {
            Self::Read => "read-only",
            Self::Write => "read-write",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::shell) struct Directory {
    pub(in crate::shell) id: String,
    pub(in crate::shell) path: PathBuf,
    pub(in crate::shell) access: Access,
    pub(in crate::shell) scope: Scope,
}

impl Directory {
    pub(in crate::shell) fn short_id(&self) -> &str {
        self.id.get(..12).unwrap_or(&self.id)
    }

    fn value(&self) -> Value {
        Value::object(vec![
            ("id", Value::string(&self.id)),
            ("path", Value::string(&self.path.to_string_lossy())),
            ("access", Value::string(self.access.label())),
            ("scope", Value::string(self.scope.label())),
        ])
    }

    fn from_value(value: &Value, scope: Scope) -> Result<Self, Error> {
        let field = |name: &str| -> Result<String, Error> {
            value
                .get(name)
                .and_then(Value::as_string)
                .ok_or_else(|| Error::type_error("Invalid directory grant configuration."))?
                .to_utf8()
        };
        let path = PathBuf::from(field("path")?);
        let access = Access::parse(&field("access")?)
            .ok_or_else(|| Error::type_error("Invalid directory grant access."))?;
        let actual_scope = Scope::parse(&field("scope")?)
            .ok_or_else(|| Error::type_error("Invalid directory grant scope."))?;
        let id = field("id")?;
        if !path.is_absolute()
            || actual_scope != scope
            || id
                != fingerprint(&format!(
                    "directory|{}|{}|{}",
                    scope.label(),
                    access.label(),
                    path.display()
                ))
        {
            return Err(Error::type_error(
                "Directory grant identity or scope does not match its configuration.",
            ));
        }
        Ok(Self {
            id,
            path,
            access,
            scope,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct Data {
    rules: Vec<Rule>,
    directories: Vec<Directory>,
}

pub(in crate::shell) struct RuleStore {
    machine: PathBuf,
    project: PathBuf,
    workspace: PathBuf,
    session_id: String,
    session: Data,
    project_data: Data,
    machine_data: Data,
}

impl RuleStore {
    pub(in crate::shell) fn open(
        machine: &Path,
        project: &Path,
        workspace: &Path,
        session_id: &str,
    ) -> Result<Self, Error> {
        if session_id.is_empty()
            || session_id.len() > 64
            || !session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(Error::type_error(
                "Invalid permission rule session identity.",
            ));
        }
        let mut store = Self {
            machine: machine.to_path_buf(),
            project: project.to_path_buf(),
            workspace: workspace.to_path_buf(),
            session_id: session_id.to_owned(),
            session: Data::default(),
            project_data: Data::default(),
            machine_data: Data::default(),
        };
        store.refresh()?;
        Ok(store)
    }

    pub(in crate::shell) fn project(&self) -> &Path {
        &self.project
    }
    pub(in crate::shell) fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(in crate::shell) fn path(&self, scope: Scope) -> PathBuf {
        match scope {
            Scope::Session => self
                .machine
                .join("permissions")
                .join(format!("session-{}-rules.json", self.session_id)),
            Scope::Project => self
                .project
                .join(".roster")
                .join("permissions")
                .join("rules-project.json"),
            Scope::Machine => self.machine.join("permissions").join("rules-machine.json"),
        }
    }

    fn data(&self, scope: Scope) -> &Data {
        match scope {
            Scope::Session => &self.session,
            Scope::Project => &self.project_data,
            Scope::Machine => &self.machine_data,
        }
    }

    fn data_mut(&mut self, scope: Scope) -> &mut Data {
        match scope {
            Scope::Session => &mut self.session,
            Scope::Project => &mut self.project_data,
            Scope::Machine => &mut self.machine_data,
        }
    }

    pub(in crate::shell) fn rules(&self, scope: Scope) -> &[Rule] {
        &self.data(scope).rules
    }
    pub(in crate::shell) fn directories(&self, scope: Scope) -> &[Directory] {
        &self.data(scope).directories
    }

    pub(in crate::shell) fn refresh(&mut self) -> Result<(), Error> {
        for scope in [Scope::Session, Scope::Project, Scope::Machine] {
            self.refresh_scope(scope)?;
        }
        Ok(())
    }

    fn refresh_scope(&mut self, scope: Scope) -> Result<(), Error> {
        let data = self.load(scope)?;
        *self.data_mut(scope) = data;
        Ok(())
    }

    fn gate(&self, scope: Scope) -> Result<locks::Gate, Error> {
        let path = self.path(scope);
        let parent = path
            .parent()
            .ok_or_else(|| Error::type_error("Permission rule configuration requires a parent."))?;
        secure::private_directory(parent, true)?;
        for _ in 0..20 {
            if let Some(gate) = locks::Gate::try_acquire(&path)? {
                return Ok(gate);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(Error::type_error(
            "Permission rules are busy in another Roster process; retry after it releases the lock.",
        ))
    }

    pub(in crate::shell) fn add_rule(&mut self, rule: Rule) -> Result<Rule, Error> {
        let scope = rule.scope;
        let gate = self.gate(scope)?;
        let result = (|| {
            self.refresh_scope(scope)?;
            if let Some(existing) = self
                .data(scope)
                .rules
                .iter()
                .find(|existing| existing.id == rule.id)
            {
                return Ok(existing.clone());
            }
            if self.data(scope).rules.len() >= MAX_RULES {
                return Err(Error::type_error(
                    "Permission rule configuration is full (256 rules); remove one first.",
                ));
            }
            self.data_mut(scope).rules.push(rule.clone());
            if let Err(error) = self.save(scope) {
                self.data_mut(scope).rules.pop();
                return Err(error);
            }
            Ok(rule)
        })();
        locks::finish(result, gate.finish())
    }

    pub(in crate::shell) fn add_directory(
        &mut self,
        path: &Path,
        access: Access,
        scope: Scope,
    ) -> Result<Directory, Error> {
        let path = paths::absolute(path)?;
        secure::check_components(&path)?;
        if cfg!(windows) {
            let raw = path
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            let unc = raw.strip_prefix("\\\\?\\unc\\");
            if unc.is_some_and(|value| {
                !value.starts_with("wsl.localhost\\") && !value.starts_with("wsl$\\")
            }) || (unc.is_none()
                && raw.starts_with("\\\\")
                && !raw.starts_with("\\\\wsl.localhost\\")
                && !raw.starts_with("\\\\wsl$\\"))
            {
                return Err(Error::type_error(
                    "Directory grants accept local drives and WSL shares only, not network UNC shares.",
                ));
            }
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| secure::io_error("Inspect directory grant", &path, e))?;
        if secure::linked(&metadata) || !metadata.is_dir() {
            return Err(Error::type_error(
                "Directory grants require an existing real directory.",
            ));
        }
        if hard_deny(&Action::path(Kind::Write, &path)).is_some() {
            return Err(Error::type_error(
                "Directory grants cannot authorize protected policy, workflow, vendor or secret paths.",
            ));
        }
        if access == Access::Write
            && (path.parent().is_none() || path.components().count() <= 1 || broad_directory(&path))
        {
            return Err(Error::type_error(
                "Refusing broad write grants for roots, drives, homes or system directories; grant a bounded child directory.",
            ));
        }
        let id = fingerprint(&format!(
            "directory|{}|{}|{}",
            scope.label(),
            access.label(),
            path.display()
        ));
        let grant = Directory {
            id,
            path,
            access,
            scope,
        };
        let gate = self.gate(scope)?;
        let result = (|| {
            self.refresh_scope(scope)?;
            if let Some(existing) = self
                .data(scope)
                .directories
                .iter()
                .find(|existing| existing.path == grant.path && existing.access == grant.access)
            {
                return Ok(existing.clone());
            }
            if self.data(scope).directories.len() >= MAX_DIRECTORIES {
                return Err(Error::type_error(
                    "Directory grant configuration is full (64 grants); remove one first.",
                ));
            }
            let old = self
                .data(scope)
                .directories
                .iter()
                .position(|existing| existing.path == grant.path)
                .map(|index| self.data_mut(scope).directories.remove(index));
            self.data_mut(scope).directories.push(grant.clone());
            if let Err(error) = self.save(scope) {
                self.data_mut(scope).directories.pop();
                if let Some(old) = old {
                    self.data_mut(scope).directories.push(old);
                }
                return Err(error);
            }
            Ok(grant)
        })();
        locks::finish(result, gate.finish())
    }

    pub(in crate::shell) fn remove(&mut self, prefix: &str) -> Result<usize, Error> {
        self.remove_matching(prefix, None)
    }

    pub(in crate::shell) fn remove_scoped(
        &mut self,
        scope: Scope,
        prefix: &str,
    ) -> Result<usize, Error> {
        self.remove_matching(prefix, Some(scope))
    }

    fn remove_matching(&mut self, prefix: &str, selected: Option<Scope>) -> Result<usize, Error> {
        if prefix.len() < 8 || !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::type_error(
                "Use at least 8 hexadecimal characters from a rule or directory ID.",
            ));
        }
        let prefix = prefix.to_ascii_lowercase();
        if let Some(scope) = selected {
            self.refresh_scope(scope)?;
        } else {
            self.refresh()?;
        }
        let scopes = [Scope::Session, Scope::Project, Scope::Machine];
        let matches = scopes
            .iter()
            .filter(|scope| selected.is_none_or(|selected| selected == **scope))
            .flat_map(|scope| {
                self.data(*scope)
                    .rules
                    .iter()
                    .map(|rule| rule.id.as_str())
                    .chain(
                        self.data(*scope)
                            .directories
                            .iter()
                            .map(|directory| directory.id.as_str()),
                    )
            })
            .filter(|id| id.starts_with(&prefix))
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
        for scope in scopes
            .into_iter()
            .filter(|scope| selected.is_none_or(|selected| selected == *scope))
        {
            let gate = self.gate(scope)?;
            let result = (|| {
                self.refresh_scope(scope)?;
                let before = self.data(scope).rules.len() + self.data(scope).directories.len();
                let old = self.data(scope).clone();
                self.data_mut(scope)
                    .rules
                    .retain(|rule| !rule.id.starts_with(&prefix));
                self.data_mut(scope)
                    .directories
                    .retain(|directory| !directory.id.starts_with(&prefix));
                let after = self.data(scope).rules.len() + self.data(scope).directories.len();
                if before != after
                    && let Err(error) = self.save(scope)
                {
                    *self.data_mut(scope) = old;
                    return Err(error);
                }
                Ok(before - after)
            })();
            removed += locks::finish(result, gate.finish())?;
        }
        Ok(removed)
    }

    pub(in crate::shell) fn clear(&mut self, scope: Scope) -> Result<usize, Error> {
        let gate = self.gate(scope)?;
        let result = (|| {
            self.refresh_scope(scope)?;
            let old = std::mem::take(self.data_mut(scope));
            let count = old.rules.len() + old.directories.len();
            if count > 0
                && let Err(error) = self.save(scope)
            {
                *self.data_mut(scope) = old;
                return Err(error);
            }
            Ok(count)
        })();
        locks::finish(result, gate.finish())
    }

    pub(in crate::shell) fn evaluate(&self, action: &Action) -> Decision {
        if let Some(reason) = hard_deny(action) {
            return Decision::new(Effect::Deny, "managed policy", reason);
        }
        for effect in [Effect::Deny, Effect::Ask, Effect::Allow] {
            for scope in [Scope::Session, Scope::Project, Scope::Machine] {
                if let Some(rule) = self.data(scope).rules.iter().find(|rule| {
                    rule.effect == effect
                        && rule.kind == action.kind
                        && pattern_matches(
                            rule.kind,
                            &rule.pattern,
                            &action.target,
                            &self.workspace,
                            effect,
                        )
                }) {
                    return Decision::new(
                        effect,
                        format!("{} rule {}", scope.label(), rule.short_id()),
                        format!("matched {}({})", rule.kind.label(), rule.pattern),
                    )
                    .with_id(rule.id.clone());
                }
            }
        }
        if action.kind.path() && matches!(action.kind, Kind::Read | Kind::Write) {
            let target = if Path::new(&action.target).is_absolute() {
                PathBuf::from(&action.target)
            } else {
                self.workspace.join(&action.target)
            };
            for scope in [Scope::Session, Scope::Project, Scope::Machine] {
                if let Some(grant) = self.data(scope).directories.iter().find(|grant| {
                    within(&grant.path, &target)
                        && (action.kind == Kind::Read || grant.access == Access::Write)
                }) {
                    return Decision::new(
                        Effect::Allow,
                        format!("{} directory {}", scope.label(), grant.short_id()),
                        format!(
                            "{} access to {}",
                            grant.access.label(),
                            grant.path.display()
                        ),
                    )
                    .with_id(grant.id.clone());
                }
            }
            if action.kind == Kind::Read
                && (within(&self.workspace, &target) || within(&self.project, &target))
            {
                return Decision::new(
                    Effect::Allow,
                    "workspace default",
                    "read inside the active project",
                );
            }
        }
        if action.kind == Kind::Git && safe_read_only_git(&action.target) {
            return Decision::new(
                Effect::Allow,
                "read-only default",
                "Git inspection is read-only",
            );
        }
        Decision::new(
            Effect::Ask,
            "default",
            "no rule grants this action; operator approval is required",
        )
    }

    fn load(&self, scope: Scope) -> Result<Data, Error> {
        let path = self.path(scope);
        if !secure::private_directory_if_present(path.parent().unwrap_or(&self.machine))? {
            return Ok(Data::default());
        }
        let Some(snapshot) = secure::read(&path, MAX_BYTES)? else {
            return Ok(Data::default());
        };
        if paths::file_information(&path)?.links != 1 {
            return Err(secure::path_error(&path, "has multiple links"));
        }
        let text = std::str::from_utf8(&snapshot.bytes)
            .map_err(|_| Error::type_error("Permission rule configuration must be UTF-8."))?;
        let value = crate::json::parse(&Text::from(text))?;
        if value.get("version").and_then(Value::as_number) != Some(1.0) {
            return Err(Error::type_error(
                "Unsupported permission rule configuration version.",
            ));
        }
        let rules = match value.get("rules") {
            Some(Value::Array(rules)) => rules.as_slice(),
            None => &[],
            _ => {
                return Err(Error::type_error(
                    "Permission rule configuration requires a rules array.",
                ));
            }
        };
        let directories = match value.get("directories") {
            Some(Value::Array(directories)) => directories.as_slice(),
            None => &[],
            _ => {
                return Err(Error::type_error(
                    "Permission rule configuration requires a directories array.",
                ));
            }
        };
        if rules.len() > MAX_RULES || directories.len() > MAX_DIRECTORIES {
            return Err(Error::type_error(
                "Permission rule configuration exceeds its bounded entries.",
            ));
        }
        let rules = rules
            .iter()
            .map(|value| Rule::from_value(value, scope))
            .collect::<Result<Vec<_>, _>>()?;
        let directories = directories
            .iter()
            .map(|value| Directory::from_value(value, scope))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Data { rules, directories })
    }

    fn save(&self, scope: Scope) -> Result<(), Error> {
        let path = self.path(scope);
        let parent = path
            .parent()
            .ok_or_else(|| Error::type_error("Permission rule configuration requires a parent."))?;
        secure::private_directory(parent, true)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata)
                if secure::linked(&metadata)
                    || !metadata.is_file()
                    || paths::file_information(&path)?.links != 1 =>
            {
                return Err(secure::path_error(
                    &path,
                    "is linked or not a regular single-link file",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(secure::io_error(
                    "Inspect permission rule configuration",
                    &path,
                    error,
                ));
            }
        }
        let data = self.data(scope);
        let value = Value::object(vec![
            ("version", Value::Number(1.0)),
            (
                "rules",
                Value::Array(data.rules.iter().map(Rule::value).collect()),
            ),
            (
                "directories",
                Value::Array(data.directories.iter().map(Directory::value).collect()),
            ),
        ]);
        files::atomic_write_bytes(&path, format!("{}\n", value.pretty()).as_bytes(), MAX_BYTES)?;
        secure::sync_directory(parent)
    }
}

pub(super) fn within(root: &Path, path: &Path) -> bool {
    let normalize = |path: &Path| {
        let raw = paths::absolute(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/");
        if cfg!(windows) {
            raw.to_ascii_lowercase()
        } else {
            raw
        }
    };
    let root = normalize(root);
    let path = normalize(path);
    path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
}

fn broad_directory(path: &Path) -> bool {
    let normalized = path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "/" | "/home"
            | "/users"
            | "/tmp"
            | "/var"
            | "/usr"
            | "/etc"
            | "/mnt"
            | "/media"
            | "/volumes"
            | "c:/windows"
            | "c:/program files"
            | "c:/program files (x86)"
            | "c:/users"
    ) || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .is_some_and(|home| Path::new(&home) == path)
}

fn broad_pattern(pattern: &str) -> bool {
    let trimmed = pattern.trim_end_matches('*');
    let path = PathBuf::from(trimmed);
    if cfg!(windows) && trimmed.len() == 2 && trimmed.as_bytes().get(1) == Some(&b':') {
        return true;
    }
    path.is_absolute()
        && (path.parent().is_none() || path.components().count() <= 1 || broad_directory(&path))
}

fn fingerprint(value: &str) -> String {
    crate::identity::sha256_hex(value.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<PathBuf, Error> {
        let root = std::env::temp_dir().join(format!("roster-rules-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        Ok(root)
    }

    #[test]
    fn rule_precedence_and_scopes_are_explicit() -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let project = root.join("project");
        files::create_private_directories(&project)?;
        let mut store = RuleStore::open(&root, &project, &project, "first")?;
        store.add_rule(Rule::parse(
            Effect::Allow,
            "Shell(git status*)",
            Scope::Session,
        )?)?;
        store.add_rule(Rule::parse(
            Effect::Ask,
            "Shell(git status*)",
            Scope::Project,
        )?)?;
        assert_eq!(
            store
                .evaluate(&Action::new(Kind::Shell, "git status --short"))
                .effect,
            Effect::Ask
        );
        store.add_rule(Rule::parse(
            Effect::Deny,
            "Shell(git status*)",
            Scope::Machine,
        )?)?;
        assert_eq!(
            store
                .evaluate(&Action::new(Kind::Shell, "git status --short"))
                .effect,
            Effect::Deny
        );
        let mut restarted = RuleStore::open(&root, &project, &project, "second")?;
        assert_eq!(
            restarted
                .evaluate(&Action::new(Kind::Shell, "git status"))
                .effect,
            Effect::Deny
        );
        assert_eq!(restarted.clear(Scope::Machine)?, 1);
        assert_eq!(
            restarted
                .evaluate(&Action::new(Kind::Shell, "git status"))
                .effect,
            Effect::Ask
        );
        let project_rule = restarted
            .rules(Scope::Project)
            .first()
            .ok_or("missing project rule")?
            .short_id()
            .to_owned();
        assert_eq!(restarted.remove_scoped(Scope::Machine, &project_rule)?, 0);
        assert_eq!(restarted.remove_scoped(Scope::Project, &project_rule)?, 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn directory_grants_are_bounded_and_revocable() -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let project = root.join("project");
        let external = root.join("external");
        files::create_private_directories(&project)?;
        files::create_private_directories(&external)?;
        let mut store = RuleStore::open(&root, &project, &project, "first")?;
        let grant = store.add_directory(&external, Access::Read, Scope::Session)?;
        assert_eq!(
            store
                .evaluate(&Action::path(Kind::Read, &external.join("file")))
                .effect,
            Effect::Allow
        );
        assert_eq!(
            store
                .evaluate(&Action::path(Kind::Write, &external.join("file")))
                .effect,
            Effect::Ask
        );
        assert_eq!(
            store.remove(grant.id.get(..8).ok_or("missing ID prefix")?)?,
            1
        );
        assert_eq!(
            store
                .evaluate(&Action::path(Kind::Read, &external.join("file")))
                .effect,
            Effect::Ask
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rules_match_linked_workspace_paths_and_reject_blanket_allows()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let project = root.join("canonical");
        let workspace = root.join("linked-worktree");
        files::create_private_directories(&project)?;
        files::create_private_directories(&workspace)?;
        let mut store = RuleStore::open(&root, &project, &workspace, "first")?;
        store.add_rule(Rule::parse(Effect::Allow, "Read(src/**)", Scope::Project)?)?;
        assert_eq!(
            store
                .evaluate(&Action::path(
                    Kind::Read,
                    &workspace.join("src").join("lib.rs")
                ))
                .effect,
            Effect::Allow
        );
        assert!(Rule::parse(Effect::Allow, "Shell(*)", Scope::Session).is_err());
        assert!(Rule::parse(Effect::Allow, "Write(*)", Scope::Session).is_err());
        assert!(Rule::parse(Effect::Deny, "Shell(*)", Scope::Session).is_ok());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
