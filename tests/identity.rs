use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn invoke(
    root: &Path,
    cwd: &Path,
    args: &[&str],
    input: Option<&str>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_roster"));
    command
        .current_dir(cwd)
        .env("ROSTER_MACHINE_HOME", root)
        .env("GITHUB_APP_ID", "")
        .env("GITHUB_APP_PRIVATE_KEY_PATH", "");
    if input.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(input) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        use std::io::Write;
        stdin.write_all(input.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn identity_cli_persists_only_external_key_paths_and_passkey_status_is_offline()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "roster-identity-cli-{}",
        github_agent_roster::state::files::nonce()?
    ));
    let project = root.join("project");
    let external = root.join("external");
    github_agent_roster::state::files::create_private_directories(&project)?;
    github_agent_roster::state::files::create_private_directories(&external)?;
    let key = external.join("app.pem");
    fs::write(&key, "fixture-key")?;
    let status = invoke(&root, &project, &["identity", "status"], None)?;
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(String::from_utf8_lossy(&status.stdout).contains("not configured"));
    assert!(root.join(".roster").join("app-identity.json").is_file());
    let setup = invoke(
        &root,
        &project,
        &[
            "identity",
            "setup",
            "--id",
            "42",
            "--key",
            &key.to_string_lossy(),
        ],
        None,
    )?;
    assert!(
        setup.status.success(),
        "{}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let status = invoke(&root, &project, &["auth", "app", "status"], None)?;
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let output = String::from_utf8_lossy(&status.stdout);
    assert!(output.contains("configured"));
    assert!(output.contains("42"), "{output}");
    assert!(!output.contains("fixture-key"));
    let duplicate = invoke(
        &root,
        &project,
        &[
            "identity",
            "setup",
            "--id",
            "43",
            "--key",
            &key.to_string_lossy(),
        ],
        None,
    )?;
    assert!(!duplicate.status.success());
    let clear = invoke(&root, &project, &["identity", "clear"], None)?;
    assert!(
        clear.status.success(),
        "{}",
        String::from_utf8_lossy(&clear.stderr)
    );
    assert!(key.is_file());
    let passkey = invoke(&root, &project, &["passkey", "status"], None)?;
    assert!(
        passkey.status.success(),
        "{}",
        String::from_utf8_lossy(&passkey.stderr)
    );
    assert!(String::from_utf8_lossy(&passkey.stdout).contains("Credential store:"));
    fs::remove_dir_all(root)?;
    Ok(())
}
