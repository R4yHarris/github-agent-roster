use crate::{Error, config, json::Value};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) struct Toolchain {
    pub(super) cargo: PathBuf,
    pub(super) toolchain: Option<String>,
    pub(super) warnings: Vec<String>,
    cargo_home: Option<PathBuf>,
    rustup_home: Option<PathBuf>,
    rustc: Option<PathBuf>,
}

#[derive(Clone)]
struct Installed {
    root: PathBuf,
    name: String,
    cargo: PathBuf,
    rustc: PathBuf,
}

fn env(environment: &Value, name: &str) -> Option<String> {
    config::environment_value(environment, name)
        .ok()
        .flatten()
        .and_then(|value| value.to_utf8().ok())
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
}

fn path_env(environment: &Value, name: &str) -> Option<PathBuf> {
    env(environment, name).map(PathBuf::from)
}

fn cargo_name() -> &'static str {
    if cfg!(windows) { "cargo.exe" } else { "cargo" }
}

fn rustc_name() -> &'static str {
    if cfg!(windows) { "rustc.exe" } else { "rustc" }
}

fn cargo_file(path: &Path) -> bool {
    path.is_file()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(cargo_name()))
}

fn rustc_file(path: &Path) -> bool {
    path.is_file()
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(rustc_name()))
}

fn push_unique(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.iter().any(|existing| same_path(existing, &path)) {
        paths.push(path);
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

fn host_triple() -> String {
    let arch = std::env::consts::ARCH;
    match std::env::consts::OS {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "macos" => format!("{arch}-apple-darwin"),
        "linux" => format!("{arch}-unknown-linux-gnu"),
        other => format!("{arch}-{other}"),
    }
}

fn installed(root: &Path) -> Vec<Installed> {
    let Ok(entries) = fs::read_dir(root.join("toolchains")) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let cargo = path.join("bin").join(cargo_name());
        let rustc = path.join("bin").join(rustc_name());
        if cargo_file(&cargo) && rustc_file(&rustc) {
            found.push(Installed {
                root: root.to_path_buf(),
                name,
                cargo,
                rustc,
            });
        }
    }
    found
}

fn rustup_from_cargo(cargo: &Path) -> Option<PathBuf> {
    let mut current = cargo.parent();
    while let Some(path) = current {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("toolchains"))
        {
            return path.parent().map(Path::to_path_buf);
        }
        current = path.parent();
    }
    let bin = cargo.parent()?;
    if !bin
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let cargo_home = bin.parent()?;
    if !cargo_home
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("cargo") || name == ".cargo")
    {
        return None;
    }
    let parent = cargo_home.parent()?;
    [parent.join(".rustup"), parent.join("rustup")]
        .into_iter()
        .find(|path| path.is_dir())
}

fn cargo_home_from_cargo(cargo: &Path) -> Option<PathBuf> {
    let bin = cargo.parent()?;
    if !bin
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
    {
        return None;
    }
    let home = bin.parent()?;
    if home
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("cargo") || name == ".cargo")
    {
        return Some(home.to_path_buf());
    }
    None
}

fn cargo_home_from_rustup(rustup: &Path) -> Option<PathBuf> {
    let parent = rustup.parent()?;
    [parent.join(".cargo"), parent.join("cargo")]
        .into_iter()
        .find(|path| {
            path.is_dir()
                && (path.join("bin").join(cargo_name()).is_file() || path.join("registry").is_dir())
        })
}

fn valid_cargo_home(path: &Path) -> bool {
    path.is_dir()
        && (path.join("bin").join(cargo_name()).is_file() || path.join("registry").is_dir())
}

fn default_toolchain(root: &Path) -> Option<String> {
    let settings = fs::read_to_string(root.join("settings.toml")).ok()?;
    for line in settings.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "default_toolchain" {
            let value = value.trim();
            let value = if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                value
                    .get(1..)?
                    .split_once(quote)
                    .map(|(value, _)| value)
                    .unwrap_or("")
            } else {
                value.split('#').next().unwrap_or("").trim()
            };
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn alias_match(name: &str, requested: &str) -> bool {
    if name == requested {
        return true;
    }
    if requested == "stable" || requested == "beta" || requested == "nightly" {
        return name == requested || name.starts_with(&format!("{requested}-"));
    }
    if requested.starts_with("stable-")
        || requested.starts_with("beta-")
        || requested.starts_with("nightly-")
    {
        return name.starts_with(requested);
    }
    false
}

fn version_score(name: &str) -> (u32, u32, u32) {
    let mut parts = name.split('-').next().unwrap_or("").split('.');
    let major = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let patch = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    (major, minor, patch)
}

fn choose(
    installed: &[Installed],
    requested: Option<&str>,
    default: Option<&str>,
) -> Option<Installed> {
    if let Some(requested) = requested {
        if let Some(found) = installed
            .iter()
            .find(|item| alias_match(&item.name, requested) && item.name.ends_with(&host_triple()))
        {
            return Some(found.clone());
        }
        if let Some(found) = installed
            .iter()
            .find(|item| alias_match(&item.name, requested))
        {
            return Some(found.clone());
        }
        default?;
    }
    if let Some(default) = default {
        if let Some(found) = installed
            .iter()
            .find(|item| alias_match(&item.name, default) && item.name.ends_with(&host_triple()))
        {
            return Some(found.clone());
        }
        if let Some(found) = installed
            .iter()
            .find(|item| alias_match(&item.name, default))
        {
            return Some(found.clone());
        }
    }
    let host = host_triple();
    let mut best: Option<&Installed> = None;
    for item in installed
        .iter()
        .filter(|item| item.name.ends_with(&host) || !item.name.contains('-'))
    {
        let score = |item: &Installed| {
            let stable = if item.name == "stable" || item.name == format!("stable-{host}") {
                2
            } else if item.name.starts_with("stable-") {
                1
            } else {
                0
            };
            (stable, version_score(&item.name))
        };
        if best.is_none_or(|previous| score(item) > score(previous)) {
            best = Some(item);
        }
    }
    best.cloned()
}

fn path_candidates(environment: &Value) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = env(environment, "PATH") {
        for directory in std::env::split_paths(&OsString::from(path)) {
            let cargo = directory.join(cargo_name());
            if cargo_file(&cargo) {
                push_unique(&mut candidates, cargo);
            }
        }
    }
    candidates
}

fn roots(environment: &Value, selected: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(path) = path_env(environment, "RUSTUP_HOME") {
        push_unique(&mut roots, path);
    }
    if let Some(path) = selected.and_then(rustup_from_cargo) {
        push_unique(&mut roots, path);
    }
    if let Some(path) =
        path_env(environment, "CARGO_HOME").and_then(|home| home.parent().map(Path::to_path_buf))
    {
        push_unique(&mut roots, path.join(".rustup"));
        push_unique(&mut roots, path.join("rustup"));
    }
    for candidate in path_candidates(environment) {
        if let Some(path) = rustup_from_cargo(&candidate) {
            push_unique(&mut roots, path);
        }
    }
    for key in ["USERPROFILE", "HOME"] {
        if let Some(home) = path_env(environment, key) {
            push_unique(&mut roots, home.join(".rustup"));
            push_unique(&mut roots, home.join("rustup"));
        }
    }
    if cfg!(windows) {
        for drive in b'C'..=b'Z' {
            let root = PathBuf::from(format!("{}:\\", drive as char));
            push_unique(&mut roots, root.join(".rustup"));
            push_unique(&mut roots, root.join("rustup"));
        }
    }
    roots
}

fn selected_real_cargo(selected: &Path, root: &Path) -> Option<Installed> {
    let name = selected.parent()?.parent()?.file_name()?.to_str()?;
    let rustc = selected.parent()?.join(rustc_name());
    if rustc_file(&rustc) && root.join("toolchains").join(name).is_dir() {
        Some(Installed {
            root: root.to_path_buf(),
            name: name.to_owned(),
            cargo: selected.to_path_buf(),
            rustc,
        })
    } else {
        None
    }
}

pub(super) fn resolve(environment: &Value) -> Result<Toolchain, Error> {
    let mut warnings = Vec::new();
    let selected = path_env(environment, "ROSTER_CARGO");
    if let Some(path) = &selected
        && !cargo_file(path)
    {
        warnings.push(format!(
            "Ignoring ROSTER_CARGO {} (not an installed Cargo executable).",
            path.display()
        ));
    }
    let selected = selected.filter(|path| cargo_file(path));
    let rustup_env = path_env(environment, "RUSTUP_HOME");
    let cargo_env = path_env(environment, "CARGO_HOME");
    if let Some(path) = &cargo_env
        && (!valid_cargo_home(path) || path.to_string_lossy().contains("session-state"))
    {
        warnings.push(format!(
            "Ignoring CARGO_HOME {} (not a persistent installed Cargo home).",
            path.display()
        ));
    }
    let requested = env(environment, "RUSTUP_TOOLCHAIN");
    let mut found = Vec::new();
    for root in roots(environment, selected.as_deref()) {
        let items = installed(&root);
        if !items.is_empty() {
            found.extend(items);
        } else if rustup_env
            .as_ref()
            .is_some_and(|path| same_path(path, &root))
        {
            warnings.push(format!(
                "Ignoring RUSTUP_HOME {} (no installed toolchains).",
                root.display()
            ));
        }
    }
    if let Some(path) = &selected
        && let Some(root) = rustup_from_cargo(path)
        && let Some(real) = selected_real_cargo(path, &root)
    {
        return Ok(build(real, cargo_env.as_deref(), warnings));
    }
    let root = rustup_env
        .clone()
        .filter(|path| installed(path).iter().any(|item| item.root == *path))
        .or_else(|| selected.as_deref().and_then(rustup_from_cargo))
        .or_else(|| found.first().map(|item| item.root.clone()));
    let default = root.as_ref().and_then(|root| default_toolchain(root));
    let chosen = if let Some(requested) = &requested {
        let exact = choose(&found, Some(requested), None);
        if exact.is_none() {
            warnings.push(format!(
                "Ignoring unavailable RUSTUP_TOOLCHAIN {requested}."
            ));
        }
        exact
    } else {
        None
    }
    .or_else(|| choose(&found, None, default.as_deref()));
    if let Some(chosen) = chosen {
        return Ok(build(chosen, cargo_env.as_deref(), warnings));
    }
    let mut candidates = Vec::new();
    if let Some(path) = selected {
        push_unique(&mut candidates, path);
    }
    for path in path_candidates(environment) {
        push_unique(&mut candidates, path);
    }
    for key in ["USERPROFILE", "HOME"] {
        if let Some(home) = path_env(environment, key) {
            push_unique(
                &mut candidates,
                home.join(".cargo").join("bin").join(cargo_name()),
            );
        }
    }
    if cfg!(windows) {
        for drive in b'C'..=b'Z' {
            push_unique(
                &mut candidates,
                PathBuf::from(format!("{}:\\.cargo\\bin\\{}", drive as char, cargo_name())),
            );
        }
    }
    for cargo in candidates {
        if !cargo_file(&cargo) {
            continue;
        }
        if cargo_home_from_cargo(&cargo).is_some() {
            continue;
        }
        let rustc = cargo
            .parent()
            .map(|dir| dir.join(rustc_name()))
            .filter(|path| rustc_file(path))
            .or_else(|| path_env(environment, "RUSTC").filter(|path| rustc_file(path)));
        if let Some(rustc) = rustc {
            return Ok(Toolchain {
                cargo_home: cargo_home_from_cargo(&cargo),
                rustup_home: None,
                toolchain: None,
                cargo,
                rustc: Some(rustc),
                warnings,
            });
        }
    }
    Err(Error::new(
        "UpdateToolchain",
        "No installed Cargo and rustc toolchain was found. Install Rust with rustup, or set ROSTER_CARGO to an absolute Cargo executable and RUSTUP_HOME to a directory containing toolchains. The previous Roster binary is unchanged.",
    ))
}

fn build(chosen: Installed, cargo_env: Option<&Path>, warnings: Vec<String>) -> Toolchain {
    let cargo_home = cargo_env
        .filter(|path| valid_cargo_home(path) && !path.to_string_lossy().contains("session-state"))
        .map(Path::to_path_buf)
        .or_else(|| cargo_home_from_rustup(&chosen.root))
        .or_else(|| {
            cargo_env
                .filter(|path| valid_cargo_home(path))
                .map(Path::to_path_buf)
        });
    Toolchain {
        cargo: chosen.cargo,
        rustc: Some(chosen.rustc),
        cargo_home,
        rustup_home: Some(chosen.root),
        toolchain: Some(chosen.name),
        warnings,
    }
}

fn flag_path(value: &str) -> Option<&str> {
    let rest = value
        .strip_prefix("dlltool=")
        .or_else(|| value.strip_prefix("linker="))?;
    let rest = rest.trim();
    if rest.starts_with('"') || rest.starts_with('\'') {
        let quote = rest.chars().next()?;
        return rest.get(1..)?.split_once(quote).map(|(path, _)| path);
    }
    Some(rest)
}

fn absolute_flag_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    Path::new(path).is_absolute()
        || bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
        || path.starts_with(r"\\")
}

fn rustflags(value: &str) -> (Option<String>, Vec<String>) {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for ch in value.chars() {
        if let Some(end) = quote {
            current.push(ch);
            if ch == end {
                quote = None;
            }
        } else if matches!(ch, '"' | '\'') {
            quote = Some(ch);
            current.push(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    let mut result = Vec::new();
    let mut warnings = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        let path = flag_path(token).or_else(|| token.strip_prefix("-C").and_then(flag_path));
        if path.is_none() && token == "-C" && index + 1 < tokens.len() {
            let next = &tokens[index + 1];
            if let Some(path) = flag_path(next) {
                if absolute_flag_path(path) && !Path::new(path).is_file() {
                    warnings.push(format!("Ignoring stale RUSTFLAGS path {path}."));
                    index += 2;
                    continue;
                }
            }
        }
        if let Some(path) = path
            && absolute_flag_path(path)
            && !Path::new(path).is_file()
        {
            warnings.push(format!("Ignoring stale RUSTFLAGS path {path}."));
            if result.last().is_some_and(|last| last == "-C") {
                result.pop();
            }
            index += 1;
            continue;
        }
        result.push(token.clone());
        index += 1;
    }
    (
        if result.is_empty() {
            None
        } else {
            Some(result.join(" "))
        },
        warnings,
    )
}

impl Toolchain {
    pub(super) fn configure(
        &self,
        command: &mut Command,
        environment: &Value,
    ) -> Result<(), Error> {
        if let Some(home) = &self.cargo_home {
            command.env("CARGO_HOME", home);
        } else {
            command.env_remove("CARGO_HOME");
        }
        if let Some(home) = &self.rustup_home {
            command.env("RUSTUP_HOME", home);
        } else {
            command.env_remove("RUSTUP_HOME");
        }
        if let Some(name) = &self.toolchain {
            command.env("RUSTUP_TOOLCHAIN", name);
        } else {
            command.env_remove("RUSTUP_TOOLCHAIN");
        }
        if let Some(rustc) = &self.rustc {
            command.env("RUSTC", rustc);
        } else {
            command.env_remove("RUSTC");
        }
        command.env("RUSTUP_AUTO_INSTALL", "0");
        let mut paths = Vec::new();
        if let Some(bin) = self.cargo.parent() {
            push_unique(&mut paths, bin.to_path_buf());
        }
        if let Some(home) = &self.cargo_home {
            push_unique(&mut paths, home.join("bin"));
        }
        if let Some(path) = env(environment, "PATH") {
            for dir in std::env::split_paths(&OsString::from(path)) {
                push_unique(&mut paths, dir);
            }
        }
        if !paths.is_empty() {
            let joined = std::env::join_paths(paths)
                .map_err(|e| Error::new("UpdateToolchain", e.to_string()))?;
            command.env("PATH", joined);
        }
        if let Some(value) = env(environment, "RUSTFLAGS") {
            let (clean, warnings) = rustflags(&value);
            if let Some(clean) = clean {
                command.env("RUSTFLAGS", clean);
            } else {
                command.env_remove("RUSTFLAGS");
            }
            for warning in warnings {
                eprintln!("Update toolchain: {warning}");
            }
        } else {
            command.env_remove("RUSTFLAGS");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::files;

    fn fixture() -> Result<PathBuf, Error> {
        let root =
            std::env::temp_dir().join(format!("roster-update-toolchain-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        Ok(root)
    }

    fn fake_toolchain(root: &Path, name: &str) -> Result<PathBuf, Error> {
        let bin = root.join("toolchains").join(name).join("bin");
        files::create_private_directories(&bin)?;
        fs::write(bin.join(cargo_name()), b"cargo")
            .map_err(|e| Error::new("Error", e.to_string()))?;
        fs::write(bin.join(rustc_name()), b"rustc")
            .map_err(|e| Error::new("Error", e.to_string()))?;
        Ok(bin)
    }

    fn environment(fields: Vec<(&str, String)>) -> Value {
        Value::object(
            fields
                .into_iter()
                .map(|(key, value)| (key, Value::string(&value)))
                .collect(),
        )
    }

    #[test]
    fn real_toolchain_beats_stale_process_homes_and_proxy_default()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let drive = root.join("drive");
        let cargo_home = drive.join(".cargo");
        let rustup_home = drive.join(".rustup");
        files::create_private_directories(&cargo_home.join("bin"))?;
        fs::write(cargo_home.join("bin").join(cargo_name()), b"proxy")?;
        let name = format!("stable-{}", host_triple());
        let bin = fake_toolchain(&rustup_home, &name)?;
        let stale = root.join("stale");
        files::create_private_directories(&stale)?;
        let env = environment(vec![
            (
                "ROSTER_CARGO",
                cargo_home
                    .join("bin")
                    .join(cargo_name())
                    .display()
                    .to_string(),
            ),
            ("CARGO_HOME", stale.display().to_string()),
            ("RUSTUP_HOME", stale.display().to_string()),
        ]);
        let resolved = resolve(&env)?;
        assert_eq!(resolved.cargo, bin.join(cargo_name()));
        assert_eq!(resolved.rustc, Some(bin.join(rustc_name())));
        assert_eq!(resolved.cargo_home, Some(cargo_home));
        assert_eq!(resolved.rustup_home.as_deref(), Some(rustup_home.as_path()));
        assert_eq!(resolved.toolchain.as_deref(), Some(name.as_str()));
        assert!(
            resolved
                .warnings
                .iter()
                .any(|warning| warning.contains("CARGO_HOME"))
        );
        assert!(
            resolved
                .warnings
                .iter()
                .any(|warning| warning.contains("RUSTUP_HOME"))
        );
        assert_eq!(default_toolchain(&rustup_home), None);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn configured_default_and_invalid_override_are_distinguished()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let rustup = root.join(".rustup");
        let stable = format!("stable-{}", host_triple());
        let explicit = format!("1.85.0-{}", host_triple());
        fake_toolchain(&rustup, &stable)?;
        let bin = fake_toolchain(&rustup, &explicit)?;
        fs::write(
            rustup.join("settings.toml"),
            format!("\n[profile]\nname = \"default\"\n\ndefault_toolchain = \"{explicit}\"\n"),
        )?;
        assert_eq!(
            default_toolchain(&rustup).as_deref(),
            Some(explicit.as_str())
        );
        assert_eq!(
            choose(&installed(&rustup), None, Some(&explicit)).map(|item| item.name),
            Some(explicit.clone())
        );
        let env = environment(vec![
            ("RUSTUP_HOME", rustup.display().to_string()),
            ("RUSTUP_TOOLCHAIN", "missing-toolchain".to_owned()),
        ]);
        assert_eq!(
            super::env(&env, "RUSTUP_TOOLCHAIN"),
            Some("missing-toolchain".to_owned())
        );
        let resolved = resolve(&env)?;
        assert_eq!(
            resolved.cargo,
            bin.join(cargo_name()),
            "toolchain={:?} warnings={:?}",
            resolved.toolchain,
            resolved.warnings
        );
        assert!(
            resolved
                .warnings
                .iter()
                .any(|warning| warning.contains("missing-toolchain"))
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn explicit_toolchain_and_missing_proxy_are_recovered_without_global_mutation()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = fixture()?;
        let rustup = root.join(".rustup");
        let stable = format!("stable-{}", host_triple());
        let explicit = format!("1.85.0-{}", host_triple());
        fake_toolchain(&rustup, &stable)?;
        let bin = fake_toolchain(&rustup, &explicit)?;
        let env = environment(vec![
            (
                "ROSTER_CARGO",
                root.join("missing")
                    .join(cargo_name())
                    .display()
                    .to_string(),
            ),
            ("RUSTUP_HOME", rustup.display().to_string()),
            ("RUSTUP_TOOLCHAIN", explicit.clone()),
        ]);
        let resolved = resolve(&env)?;
        assert_eq!(resolved.cargo, bin.join(cargo_name()));
        assert_eq!(resolved.toolchain.as_deref(), Some(explicit.as_str()));
        assert!(
            resolved
                .warnings
                .iter()
                .any(|warning| warning.contains("ROSTER_CARGO"))
        );
        let mut command = Command::new(&resolved.cargo);
        resolved.configure(&mut command, &env)?;
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "RUSTUP_TOOLCHAIN"
                    && value == Some(std::ffi::OsStr::new(&explicit)))
        );
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "RUSTUP_AUTO_INSTALL"
                    && value == Some(std::ffi::OsStr::new("0")))
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn stale_flags_are_removed_but_other_flags_survive() {
        let value = "-C dlltool=C:\\missing\\session-state\\dlltool.exe -Lnative=D:/valid";
        let (clean, warnings) = rustflags(value);
        assert_eq!(clean.as_deref(), Some("-Lnative=D:/valid"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("dlltool"));
    }
}
