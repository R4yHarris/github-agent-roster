use crate::json::Value;
use crate::state::{files, secure};
use crate::{Error, config, paths};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

mod toolchain;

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

    if before_full != remote_full {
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

    let home = config::environment_value(
        environment,
        if cfg!(windows) { "USERPROFILE" } else { "HOME" },
    )
    .ok()
    .flatten()
    .and_then(|t| t.to_utf8().ok())
    .map(PathBuf::from)
    .or_else(|| {
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
    })
    .unwrap_or_else(|| install_dir.clone());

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

    let roster_home = config::machine_config_root(Some(environment))?
        .unwrap_or_else(|| home.clone())
        .join(".roster");
    let targets = if cfg!(windows) {
        vec![
            roster_home.join("bin").join("roster.exe"),
            home.join(".dotnet").join("tools").join("roster.exe"),
        ]
    } else {
        vec![
            home.join(".local").join("bin").join("roster"),
            roster_home.join("bin").join("roster"),
        ]
    };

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

    let primary = &targets[0];
    if before_full == remote_full {
        Ok(format!(
            "Roster is up to date at {remote_short}; verified and refreshed binary at {}.\n",
            primary.display()
        ))
    } else {
        Ok(format!(
            "Updated Roster {before_short} -> {remote_short} and installed {}.\n",
            primary.display()
        ))
    }
}

fn install_binary(source: &Path, destination: &Path) -> Result<(), Error> {
    let parent = destination
        .parent()
        .ok_or_else(|| Error::type_error("Missing binary directory"))?;
    secure::check_components(destination)?;
    let failure = |e| secure::io_error("Install binary", destination, e);
    fs::create_dir_all(parent).map_err(failure)?;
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
            if fs::remove_file(&backup).is_err() {
                eprintln!(
                    "Previous binary still in use; remove {} after exiting.",
                    backup.display()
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
        let env = Value::object(vec![(
            "ROSTER_MACHINE_HOME",
            Value::string(&root.display().to_string()),
        )]);
        let mut session = ShellSession::new(&root, &install, &env, false)?;
        let current = session.dispatch_line("/update --check").await?;
        assert!(matches!(current, ShellAction::Continue(s) if s.contains("Roster is up to date")));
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
}
