use crate::{Error, cancel::CancellationToken};
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) fn validate(command: &[String]) -> Result<(), Error> {
    if command.is_empty()
        || command
            .iter()
            .any(|arg| arg.chars().any(|ch| ch.is_control()))
    {
        return Err(Error::type_error(
            "Supply one command without control characters.",
        ));
    }
    if command[0].eq_ignore_ascii_case("sudo") {
        return Err(Error::type_error(
            "Supply the command without a nested sudo.",
        ));
    }
    let executable = command[0]
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&command[0])
        .to_ascii_lowercase();
    if matches!(
        executable.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "cmd"
            | "cmd.exe"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
            | "pwsh.exe"
            | "python"
            | "python3"
            | "python.exe"
            | "node"
            | "node.exe"
            | "ruby"
            | "perl"
            | "dd"
            | "mkfs"
            | "fdisk"
            | "parted"
            | "diskpart"
            | "diskpart.exe"
            | "format"
            | "format.exe"
    ) {
        return Err(Error::type_error(
            "Elevation accepts direct OS commands, not shell/script interpreters or disk-destructive tools. Use /fs for guarded file actions.",
        ));
    }
    let joined = command.join(" ").to_ascii_lowercase();
    if joined.contains("agent-policy.yml")
        || joined.contains(".github/workflows")
        || joined.contains(r".github\workflows")
        || joined.contains("vendor/github-agent-contracts")
        || joined.contains(r"vendor\github-agent-contracts")
        || joined.contains("git push")
        || joined.contains("git commit")
        || joined.contains("git merge")
        || joined.contains("git reset --hard")
        || joined.contains("git clean -fd")
        || joined.contains("format c:")
        || joined.contains("rm -rf /")
        || joined.contains("rm -rf ~")
        || joined.contains("remove-item -recurse c:\\")
        || joined.contains(".env")
        || joined.contains(".pem")
        || joined.contains(".key")
        || joined.contains(".pfx")
    {
        return Err(Error::type_error(
            "Elevation cannot edit protected policy/workflows/vendor, publish Git changes, or perform destructive root operations.",
        ));
    }
    Ok(())
}

pub(super) fn run(
    executable: &Path,
    args: &[String],
    token: &CancellationToken,
) -> Result<String, Error> {
    token.check()?;
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("sudo");
        command
            .arg("-p")
            .arg("Roster elevation (operator approval required): ")
            .arg("--")
            .arg(executable)
            .args(args);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let arg_string = args
            .iter()
            .map(|arg| windows_argument(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let script = format!(
            "$ErrorActionPreference='Stop'; $p=Start-Process -FilePath '{}' -ArgumentList '{}' -Verb RunAs -Wait -PassThru; exit $p.ExitCode",
            executable.to_string_lossy().replace('\'', "''"),
            arg_string.replace('\'', "''"),
        );
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
        command
    };
    command.stdin(Stdio::inherit());
    let output = command.output().map_err(|e| {
        Error::new(
            "ElevationError",
            format!("Cannot start OS elevation: {e}. Use the native administrator/sudo prompt."),
        )
    })?;
    token.check()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(Error::new(
            "ElevationDenied",
            format!(
                "OS elevation failed ({}). {}. No fallback or automatic retry was attempted.",
                output.status,
                if detail.is_empty() {
                    "The operator may have declined UAC/sudo or the command failed"
                } else {
                    detail
                }
            ),
        ));
    }
    let mut result = String::new();
    if !stdout.trim().is_empty() {
        result.push_str(stdout.trim());
        result.push('\n');
    }
    if !stderr.trim().is_empty() {
        result.push_str(stderr.trim());
        result.push('\n');
    }
    if result.is_empty() {
        #[cfg(windows)]
        result.push_str("Elevated process exited successfully (exit 0); its output is shown in the separate OS console.\n");
        #[cfg(not(windows))]
        result.push_str("Elevated process exited successfully (exit 0).\n");
    }
    Ok(result)
}

#[cfg(windows)]
fn windows_argument(argument: &str) -> String {
    let mut result = String::from("\"");
    let mut slashes = 0;
    for ch in argument.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        if ch == '"' {
            result.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
            result.push('"');
        } else {
            result.extend(std::iter::repeat_n('\\', slashes));
            result.push(ch);
        }
        slashes = 0;
    }
    result.extend(std::iter::repeat_n('\\', slashes * 2));
    result.push('"');
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevation_refuses_protected_and_publishing_commands() {
        assert!(validate(&["git".to_owned(), "push".to_owned()]).is_err());
        assert!(validate(&["icacls".to_owned(), ".github/workflows/ci.yml".to_owned()]).is_err());
        assert!(validate(&["whoami".to_owned(), "/groups".to_owned()]).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn windows_arguments_preserve_quotes_spaces_and_trailing_slashes() {
        assert_eq!(
            windows_argument("C:\\Program Files\\Roster"),
            "\"C:\\Program Files\\Roster\""
        );
        assert_eq!(windows_argument("a\"b"), "\"a\\\"b\"");
        assert_eq!(windows_argument("C:\\path\\"), "\"C:\\path\\\\\"");
    }
}
