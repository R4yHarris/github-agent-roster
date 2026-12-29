use crate::json::Value;
use crate::state::{files, secure};
use crate::{Error, config, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

pub(crate) mod toolchain;

fn update_home(environment: &Value) -> Option<PathBuf> {
    let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    match config::environment_value(environment, key) {
        Ok(Some(value)) => value
            .to_utf8()
            .ok()
            .filter(|value| !value.trim().is_empty() && Path::new(value).is_absolute())
            .map(PathBuf::from),
        Ok(None) => std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute()),
        Err(_) => None,
    }
}

fn binary_targets(environment: &Value, fallback: Option<&Path>) -> Result<Vec<PathBuf>, Error> {
    let configured_home = update_home(environment);
    let home = configured_home
        .clone()
        .or_else(|| fallback.map(Path::to_path_buf));
    let explicit_machine = config::environment_value(environment, "ROSTER_MACHINE_HOME")?.is_some();
    let machine = if explicit_machine || configured_home.is_some() {
        config::machine_config_root(Some(environment))?
    } else {
        None
    }
    .or_else(|| home.clone());
    let mut targets = Vec::new();
    if cfg!(windows) {
        if let Some(machine) = machine {
            targets.push(machine.join(".roster").join("bin").join("roster.exe"));
        }
        if let Some(home) = home {
            targets.push(home.join(".dotnet").join("tools").join("roster.exe"));
        }
    } else {
        if let Some(home) = &home {
            targets.push(home.join(".local").join("bin").join("roster"));
        }
        if let Some(machine) = machine {
            targets.push(machine.join(".roster").join("bin").join("roster"));
        }
    }
    Ok(targets)
}

pub fn cleanup_update_backups(environment: &Value) -> Result<(), Error> {
    #[cfg(windows)]
    for target in binary_targets(environment, None)? {
        if let Some(parent) = target.parent() {
            cleanup_backup_files(parent)?;
        }
    }
    #[cfg(not(windows))]
    let _ = environment;
    Ok(())
}

pub fn run_self_update(
    installation: &Path,
    environment: &Value,
    check_only: bool,
) -> Result<String, Error> {
    let install_dir =
        if installation.join("Cargo.toml").is_file() && installation.join(".git").exists() {
            installation.to_path_buf()
        } else {
            config::default_installation_root(environment)?
        };
    if !install_dir.join("Cargo.toml").is_file() || !install_dir.join(".git").exists() {
        return Err(Error::new(
            "Error",
            format!(
                "Roster installation directory {} is not a complete Git source checkout; run install.sh or install.ps1 first.",
                install_dir.display()
            ),
        ));
    }
    if let Err(error) = cleanup_update_backups(environment) {
        eprintln!(
            "Automatic Roster backup cleanup is deferred: {}. Roster will retry.",
            error.message
        );
    }
    let git_bin = config::environment_value(environment, "ROSTER_GIT")
        .ok()
        .flatten()
        .and_then(|t| t.to_utf8().ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "git".to_owned());

    let run_git = |dir: &Path, args: &[&str]| -> Result<String, Error> {
        let mut cmd = StdCommand::new(&git_bin);
        if let Some(git_dir) = paths::wsl_worktree_git_dir(dir) {
            cmd.env("GIT_DIR", git_dir).env("GIT_WORK_TREE", dir);
        }
        let out = cmd
            .arg("-c")
            .arg("core.autocrlf=false")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .map_err(|e| Error::new("Error", format!("git {}: {e}", args.join(" "))))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(Error::new(
                "Error",
                if stderr.is_empty() {
                    format!("git {} failed", args.join(" "))
                } else {
                    stderr
                },
            ));
        }
        String::from_utf8(out.stdout)
            .map(|s| s.trim().to_owned())
            .map_err(|e| Error::new("Error", e.to_string()))
    };

    let before_full = run_git(&install_dir, &["rev-parse", "HEAD"])?;
    let before_short = run_git(&install_dir, &["rev-parse", "--short", "HEAD"])?;

    if !check_only
        && (!install_dir.join(".git").is_dir()
            || run_git(&install_dir, &["branch", "--show-current"])? != "main"
            || !run_git(
                &install_dir,
                &["status", "--porcelain", "--ignore-submodules=none"],
            )?
            .is_empty())
    {
        return Err(Error::type_error(
            "Update requires a clean, standalone main checkout. Preserve your changes and run the installer in a separate directory.",
        ));
    }
    eprintln!(
        "Checking origin/main for {}-{}...",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    run_git(&install_dir, &["fetch", "--prune", "origin", "main"]).map_err(|_| Error::new(
        "UpdateError", "Cannot check origin/main. Check connectivity and the installation remote, then retry. No update applied."
    ))?;
    let target_ref = "FETCH_HEAD";
    let remote_full = run_git(&install_dir, &["rev-parse", target_ref])?;
    let remote_short = run_git(&install_dir, &["rev-parse", "--short", target_ref])?;

    if check_only && before_full == remote_full {
        if let Some(installed) = crate::shell::installed_revision(environment)?
            && installed != remote_full
        {
            return Ok(format!(
                "Update available: installed revision {installed:.7} differs from the current source {remote_short}. Run `roster update` or `/update` to rebuild and install.\n"
            ));
        }
        return Ok(format!(
            "Roster is up to date at {before_short} (source checkout: {}). Run `roster update` to rebuild the executable.\n",
            install_dir.display()
        ));
    }
    run_git(
        &install_dir,
        &["merge-base", "--is-ancestor", &before_full, &remote_full],
    )
    .map_err(|_| {
        Error::new(
            "UpdateError",
            "Cannot fast-forward this checkout to origin/main. Preserve any local commits; nothing reset.",
        )
    })?;
    if check_only {
        let behind = run_git(
            &install_dir,
            &["rev-list", "--count", &format!("HEAD..{remote_full}")],
        )?;
        return Ok(format!(
            "Update available: {before_short} -> {remote_short} ({behind} commit(s) behind origin/main). Run `roster update` or `/update` to install.\n"
        ));
    }

    crate::app_identity::ensure(environment)?;
    if before_full != remote_full {
        if crate::shell::installed_revision(environment)?.is_none() {
            crate::shell::record_installed_revision(environment, &install_dir)?;
        }
        run_git(&install_dir, &["merge", "--ff-only", &remote_full])?;
    }
    eprintln!("Checking pinned contracts...");
    run_git(
        &install_dir,
        &["submodule", "update", "--init", "--recursive"],
    )?;
    let contracts = paths::resolve_contracts_path(&install_dir, &install_dir, None)?;
    if contracts != install_dir.join("vendor").join("github-agent-contracts")
        || run_git(&contracts, &["rev-parse", "HEAD"])?
            != run_git(
                &install_dir,
                &["rev-parse", "HEAD:vendor/github-agent-contracts"],
            )?
    {
        return Err(Error::new(
            "UpdateError",
            "The required contracts submodule does not match the installation pin.",
        ));
    }

    let cargo = toolchain::resolve(environment)?;
    for warning in &cargo.warnings {
        eprintln!("Update toolchain: {warning}");
    }
    eprintln!(
        "Building locked release {remote_short} with {}{} (the first build may take several minutes)...",
        cargo.cargo.display(),
        cargo
            .toolchain
            .as_ref()
            .map(|name| format!(" ({name})"))
            .unwrap_or_default()
    );
    let mut build_cmd = StdCommand::new(&cargo.cargo);
    cargo.configure(&mut build_cmd, environment)?;
    build_cmd
        .current_dir(&install_dir)
        .args(["build", "--release", "--locked", "--target-dir", "target"])
        .stderr(std::process::Stdio::inherit());
    let build_out = build_cmd
        .output()
        .map_err(|e| Error::new("Error", format!("cargo build failed: {e}")))?;
    if !build_out.status.success() {
        return Err(Error::new(
            "Error",
            format!(
                "Build failed using {}. The previous binary is unchanged. Resolve the Cargo error and run roster update again.",
                cargo.cargo.display()
            ),
        ));
    }

    let built_bin = install_dir
        .join("target")
        .join("release")
        .join(if cfg!(windows) {
            "roster.exe"
        } else {
            "roster"
        });
    if !built_bin.is_file() {
        return Err(Error::new(
            "Error",
            format!(
                "Expected release binary at {} was not produced",
                built_bin.display()
            ),
        ));
    }

    let targets = binary_targets(environment, Some(&install_dir))?;
    if targets.is_empty() {
        return Err(Error::type_error(
            "Cannot resolve an installed Roster binary destination.",
        ));
    }

    if !StdCommand::new(&built_bin)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"roster "))
    {
        return Err(Error::new(
            "UpdateError",
            "New binary failed its version check; previous binaries were preserved.",
        ));
    }
    for dest in &targets {
        install_binary(&built_bin, dest)?;
    }

    let primary = targets
        .first()
        .ok_or_else(|| Error::type_error("Missing installed binary destination."))?;
    let mut report = if before_full == remote_full {
        format!(
            "Roster is up to date at {remote_short}; verified and refreshed binary at {}.\n",
            primary.display()
        )
    } else {
        format!(
            "Updated Roster {before_short} -> {remote_short} and installed {}.\n",
            primary.display()
        )
    };
    if let Err(error) = crate::shell::record_installed_revision(environment, &install_dir) {
        report.push_str(&format!(
            "Warning: could not record the installed revision: {}. Retry after resolving the private state.\n",
            error.message
        ));
    }
    report.push_str(&format!(
        "Pinned contracts verified. GitHub App: {}.\n",
        crate::app_identity::readiness(environment, &install_dir)?
    ));
    Ok(report)
}

fn install_binary(source: &Path, destination: &Path) -> Result<(), Error> {
    let parent = destination
        .parent()
        .ok_or_else(|| Error::type_error("Missing binary directory"))?;
    secure::check_components(destination)?;
    let failure = |e| secure::io_error("Install binary", destination, e);
    fs::create_dir_all(parent).map_err(failure)?;
    #[cfg(windows)]
    if let Err(error) = cleanup_backup_files(parent) {
        eprintln!(
            "Automatic Roster backup cleanup is deferred: {}. Roster will retry.",
            error.message
        );
    }
    let nonce = files::nonce()?;
    let staged = parent.join(format!("roster.{nonce}.new"));
    let mut input = fs::File::open(source).map_err(failure)?;
    let mut output = fs::File::create_new(&staged).map_err(failure)?;
    let result = (|| {
        std::io::copy(&mut input, &mut output).map_err(failure)?;
        output.sync_all().map_err(failure)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output
                .set_permissions(fs::Permissions::from_mode(0o755))
                .map_err(failure)?;
        }
        drop(output);
        #[cfg(windows)]
        if destination.is_file() {
            let backup = parent.join(format!("roster.exe.{nonce}.old"));
            fs::rename(destination, &backup).map_err(failure)?;
            if let Err(e) = fs::rename(&staged, destination) {
                fs::rename(&backup, destination).map_err(|restore| {
                    secure::io_error("Restore old executable from", &backup, restore)
                })?;
                return Err(failure(e));
            }
            if let Err(error) = remove_backup(&backup) {
                eprintln!(
                    "Automatic Roster backup cleanup is deferred: {}. Roster will retry.",
                    error.message
                );
            }
            return Ok(());
        }
        fs::rename(&staged, destination).map_err(failure)
    })();
    if result.is_err() {
        if let Err(e) = fs::remove_file(&staged) {
            eprintln!("Could not clean up {}: {e}", staged.display());
        }
    }
    result
}

#[cfg(windows)]
fn backup_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some(nonce) = name
        .strip_prefix("roster.exe.")
        .and_then(|name| name.strip_suffix(".old"))
    else {
        return false;
    };
    nonce.len() == 16 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(windows)]
fn backup_in_use(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(windows)]
fn remove_backup(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || backup_in_use(&error) => {
            Ok(())
        }
        Err(error) => Err(secure::io_error(
            "Clean previous Roster binary",
            path,
            error,
        )),
    }
}

#[cfg(windows)]
fn pe_file(path: &Path) -> Result<bool, Error> {
    use std::io::Read;
    secure::check_components(path)?;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) if backup_in_use(&error) => return Ok(false),
        Err(error) => return Err(secure::io_error("Inspect Roster binary", path, error)),
    };
    if secure::linked(&metadata) || !metadata.is_file() {
        return Ok(false);
    }
    match paths::file_information(path) {
        Ok(information) if information.links == 1 => {}
        Ok(_) => {
            return Err(Error::type_error(
                "A Roster binary is hard-linked; automatic backup cleanup refused it.",
            ));
        }
        Err(error) if matches!(error.code, Some("EACCES" | "EBUSY")) => return Ok(false),
        Err(error) => return Err(error),
    }
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if backup_in_use(&error) => return Ok(false),
        Err(error) => return Err(secure::io_error("Open Roster binary", path, error)),
    };
    let mut header = [0; 2];
    match file.read_exact(&mut header) {
        Ok(()) => Ok(header == *b"MZ"),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) if backup_in_use(&error) => Ok(false),
        Err(error) => Err(secure::io_error("Read Roster binary", path, error)),
    }
}

#[cfg(windows)]
fn cleanup_backup_files(parent: &Path) -> Result<(), Error> {
    secure::check_components(parent)?;
    if !pe_file(&parent.join("roster.exe"))? {
        return Ok(());
    }
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(secure::io_error(
                "Read Roster binary directory",
                parent,
                error,
            ));
        }
    };
    let mut count = 0;
    for entry in entries {
        count += 1;
        if count > 4096 {
            return Err(Error::type_error(
                "Roster binary directory exceeds 4096 entries; automatic backup cleanup is deferred.",
            ));
        }
        let entry =
            entry.map_err(|error| secure::io_error("Read Roster binary entry", parent, error))?;
        if !backup_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        if pe_file(&path)? {
            remove_backup(&path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{ShellAction, ShellSession};

    #[tokio::test(flavor = "current_thread")]
    async fn shell_update_check_distinguishes_current_behind_and_local_commits()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-update-{}", files::nonce()?));
        let install = root.join("installation");
        files::create_private_directories(&install)?;
        fs::write(install.join("Cargo.toml"), "")?;
        let git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
            let output = StdCommand::new("git")
                .current_dir(&install)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=disabled",
                ])
                .args(args)
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        git(&["init", "--quiet", "-b", "main"])?;
        git(&["commit", "--allow-empty", "-m", "base"])?;
        git(&["remote", "add", "origin", "."])?;
        let env = Value::object(vec![
            (
                "ROSTER_MACHINE_HOME",
                Value::string(&root.display().to_string()),
            ),
            (
                "USERPROFILE",
                Value::string(&root.join("home").display().to_string()),
            ),
        ]);
        #[cfg(windows)]
        let stale = {
            let bin = root.join(".roster").join("bin");
            files::create_private_directories(&bin)?;
            fs::write(bin.join("roster.exe"), b"MZcurrent")?;
            let stale = bin.join("roster.exe.0123456789abcdef.old");
            fs::write(&stale, b"MZold")?;
            stale
        };
        let mut session = ShellSession::new(&root, &install, &env, false)?;
        let current = session.dispatch_line("/update --check").await?;
        assert!(matches!(current, ShellAction::Continue(s) if s.contains("Roster is up to date")));
        crate::shell::record_installed_revision(&env, &install)?;
        #[cfg(windows)]
        assert!(!stale.exists());
        git(&["switch", "-c", "local"])?;
        git(&["commit", "--allow-empty", "-m", "local change"])?;
        let error = session
            .dispatch_line("/update --check")
            .await
            .err()
            .ok_or("Accepted local commits")?;
        assert!(error.message.contains("Cannot fast-forward"));
        git(&["switch", "--detach", "main"])?;
        git(&["branch", "-f", "main", "local"])?;
        let behind = session.dispatch_line("/update --check").await?;
        assert!(
            matches!(behind, ShellAction::Continue(s) if s.contains("Update available:") && s.contains("1 commit(s) behind"))
        );
        git(&["switch", "main"])?;
        let rebuild = session.dispatch_line("/update --check").await?;
        assert!(
            matches!(rebuild, ShellAction::Continue(s) if s.contains("installed revision") && s.contains("rebuild and install"))
        );
        crate::shell::record_installed_revision(&env, &install)?;
        let current = session.dispatch_line("/update --check").await?;
        assert!(matches!(current, ShellAction::Continue(s) if s.contains("Roster is up to date")));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn update_replaces_only_its_executable_and_preserves_it_on_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-replace-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        let src = root.join("build");
        let dest = root.join("roster");
        fs::write(&dest, "previous")?;
        fs::write(root.join("other.old"), "unrelated")?;
        assert!(install_binary(&src, &dest).is_err());
        assert_eq!(fs::read(&dest)?, b"previous");
        fs::write(&src, "new")?;
        install_binary(&src, &dest)?;
        assert_eq!(fs::read(&dest)?, b"new");
        assert_eq!(fs::read(root.join("other.old"))?, b"unrelated");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_removes_only_owned_pe_backups_from_both_update_targets()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("roster-backups-{}", files::nonce()?));
        let machine = root.join("machine");
        let home = root.join("home");
        let primary = machine.join(".roster").join("bin");
        let secondary = home.join(".dotnet").join("tools");
        files::create_private_directories(&primary)?;
        files::create_private_directories(&secondary)?;
        let old = primary.join("roster.exe.0123456789abcdef.old");
        let secondary_old = secondary.join("roster.exe.fedcba9876543210.old");
        let unrelated = primary.join("other.old");
        let invalid = primary.join("roster.exe.not-a-nonce.old");
        let non_pe = primary.join("roster.exe.1111111111111111.old");
        fs::write(&old, b"MZold")?;
        fs::write(&secondary_old, b"MZolder")?;
        fs::write(&unrelated, b"MZunrelated")?;
        fs::write(&invalid, b"MZinvalid")?;
        fs::write(&non_pe, b"not an executable")?;
        cleanup_backup_files(&primary)?;
        assert!(old.is_file());
        fs::write(primary.join("roster.exe"), b"MZcurrent")?;
        fs::write(secondary.join("roster.exe"), b"MZcurrent")?;
        let environment = Value::object(vec![
            (
                "ROSTER_MACHINE_HOME",
                Value::string(&machine.to_string_lossy()),
            ),
            ("USERPROFILE", Value::string(&home.to_string_lossy())),
        ]);
        cleanup_update_backups(&environment)?;
        assert!(!old.exists());
        assert!(!secondary_old.exists());
        assert!(unrelated.is_file());
        assert!(invalid.is_file());
        assert!(non_pe.is_file());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_refuses_relative_home_targets() -> Result<(), Error> {
        let environment = Value::object(vec![("USERPROFILE", Value::string("relative-home"))]);
        assert!(update_home(&environment).is_none());
        assert!(binary_targets(&environment, None)?.is_empty());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn running_executable_backup_is_deferred_then_cleaned_after_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        use std::process::Stdio;

        let root = std::env::temp_dir().join(format!("roster-running-backup-{}", files::nonce()?));
        files::create_private_directories(&root)?;
        let executable = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
        let destination = root.join("roster.exe");
        fs::copy(executable, &destination)?;
        let source = root.join("new.exe");
        fs::write(&source, b"MZnew")?;
        let mut child = StdCommand::new(&destination)
            .arg("/q")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut input = child.stdin.take().ok_or("fixture stdin missing")?;
        std::thread::sleep(std::time::Duration::from_millis(200));
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            if !pe_file(&destination)? {
                return Err("running executable could not be identified".into());
            }
            install_binary(&source, &destination)?;
            if fs::read(&destination)? != b"MZnew" {
                return Err("replacement did not install".into());
            }
            let backups = fs::read_dir(&root)?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.file_name().is_some_and(backup_name))
                .collect::<Vec<_>>();
            if backups.len() != 1 || !backups[0].is_file() {
                return Err("running backup was not preserved".into());
            }
            cleanup_backup_files(&root)?;
            if !backups[0].is_file() {
                return Err("running backup was removed before process exit".into());
            }
            input.write_all(b"exit\r\n")?;
            drop(input);
            if !child.wait()?.success() {
                return Err("fixture process did not exit cleanly".into());
            }
            cleanup_backup_files(&root)?;
            if backups[0].exists() {
                return Err("released backup was not cleaned automatically".into());
            }
            Ok(())
        })();
        if child.try_wait()?.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        result?;
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
