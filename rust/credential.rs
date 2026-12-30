use crate::Error;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

const MAX_OUTPUT: usize = 16 * 1024;
const RESOURCE: &str = "github-agent-roster";

const WINDOWS_STATUS: &str = r#"
$ErrorActionPreference='Stop'
try { [Windows.Security.Credentials.PasswordVault,Windows.Security.Credentials,ContentType=WindowsRuntime] | Out-Null; $store='available' } catch { $store='unavailable' }
try {
 Add-Type -AssemblyName System.Runtime.WindowsRuntime
 $op=[Windows.Security.Credentials.UI.UserConsentVerifier,Windows.Security.Credentials.UI,ContentType=WindowsRuntime]::CheckAvailabilityAsync()
 $method=[System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetGenericArguments().Count -eq 1 -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' } | Select-Object -First 1
 $generic=$method.MakeGenericMethod([Windows.Security.Credentials.UI.UserConsentVerifierAvailability])
 $task=$generic.Invoke($null,@($op))
 if($task.Wait(5000)){ $passkey=$task.GetAwaiter().GetResult().ToString() } else { $passkey='unavailable' }
} catch { $passkey='unavailable' }
Write-Output "store=$store"
Write-Output "passkey=$passkey"
"#;

const WINDOWS_GET: &str = r#"
$ErrorActionPreference='Stop'
$vault=[Windows.Security.Credentials.PasswordVault,Windows.Security.Credentials,ContentType=WindowsRuntime]::new()
$items=@($vault.RetrieveAll() | Where-Object { $_.Resource -eq $env:ROSTER_CREDENTIAL_RESOURCE -and $_.UserName -eq $env:ROSTER_CREDENTIAL_ACCOUNT })
if($items.Count -eq 0){ exit 3 }
$credential=$items[0]
$credential.RetrievePassword()
[Console]::Out.Write($credential.Password)
"#;

const WINDOWS_SET: &str = r#"
$ErrorActionPreference='Stop'
$vault=[Windows.Security.Credentials.PasswordVault,Windows.Security.Credentials,ContentType=WindowsRuntime]::new()
$value=[Console]::In.ReadToEnd()
if([string]::IsNullOrEmpty($value)){ throw 'Missing credential value' }
$items=@($vault.RetrieveAll() | Where-Object { $_.Resource -eq $env:ROSTER_CREDENTIAL_RESOURCE -and $_.UserName -eq $env:ROSTER_CREDENTIAL_ACCOUNT })
foreach($item in $items){ $vault.Remove($item) }
$credential=[Windows.Security.Credentials.PasswordCredential,Windows.Security.Credentials,ContentType=WindowsRuntime]::new($env:ROSTER_CREDENTIAL_RESOURCE,$env:ROSTER_CREDENTIAL_ACCOUNT,$value)
$vault.Add($credential)
"#;

const WINDOWS_DELETE: &str = r#"
$ErrorActionPreference='Stop'
$vault=[Windows.Security.Credentials.PasswordVault,Windows.Security.Credentials,ContentType=WindowsRuntime]::new()
$items=@($vault.RetrieveAll() | Where-Object { $_.Resource -eq $env:ROSTER_CREDENTIAL_RESOURCE -and $_.UserName -eq $env:ROSTER_CREDENTIAL_ACCOUNT })
if($items.Count -eq 0){ exit 3 }
foreach($item in $items){ $vault.Remove($item) }
"#;

const WINDOWS_VERIFY: &str = r#"
$ErrorActionPreference='Stop'
try {
 Add-Type -AssemblyName System.Runtime.WindowsRuntime
 $op=[Windows.Security.Credentials.UI.UserConsentVerifier,Windows.Security.Credentials.UI,ContentType=WindowsRuntime]::RequestVerificationAsync('Roster permission verification')
 $method=[System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object { $_.Name -eq 'AsTask' -and $_.GetGenericArguments().Count -eq 1 -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1' } | Select-Object -First 1
 $generic=$method.MakeGenericMethod([Windows.Security.Credentials.UI.UserConsentVerificationResult])
 $task=$generic.Invoke($null,@($op))
 if($task.Wait(30000)){ [Console]::Out.Write($task.GetAwaiter().GetResult().ToString()) } else { [Console]::Out.Write('Timeout') }
} catch { [Console]::Out.Write('Unavailable: ' + $_.Exception.Message) }
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub store: bool,
    pub passkey: bool,
    pub detail: String,
}

pub fn required(environment: &crate::json::Value) -> Result<bool, Error> {
    let Some(value) = environment.get("ROSTER_REQUIRE_PASSKEY") else {
        return Ok(false);
    };
    let value = value
        .as_string()
        .ok_or_else(|| Error::type_error("ROSTER_REQUIRE_PASSKEY must be true or false."))?
        .to_utf8()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "false" | "0" | "no" => Ok(false),
        "true" | "1" | "yes" => Ok(true),
        _ => Err(Error::type_error(
            "ROSTER_REQUIRE_PASSKEY must be true or false.",
        )),
    }
}

#[derive(Debug, Clone)]
pub struct Provider {
    program: PathBuf,
    verifier: Option<PathBuf>,
}

impl Provider {
    pub fn native() -> Self {
        let program = if cfg!(windows) {
            "powershell.exe"
        } else if cfg!(target_os = "macos") {
            "security"
        } else {
            "secret-tool"
        };
        let verifier = std::env::var_os("ROSTER_PASSKEY_COMMAND").map(PathBuf::from);
        Self {
            program: PathBuf::from(program),
            verifier,
        }
    }

    pub fn status(&self) -> Result<Status, Error> {
        if cfg!(windows) {
            let output = self.run(
                &["-NoProfile", "-NonInteractive", "-Command", WINDOWS_STATUS],
                None,
                None,
            )?;
            let text = String::from_utf8(output)
                .map_err(|_| Error::type_error("Credential provider returned non-UTF-8 status."))?;
            let field = |name: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(name))
                    .unwrap_or("unavailable")
                    .to_owned()
            };
            let store = field("store=") == "available";
            let hello = field("passkey=") == "Available";
            let passkey = if self.verifier.is_some() {
                self.verifier_available()
            } else {
                hello
            };
            return Ok(Status {
                store,
                passkey,
                detail: if self.verifier.is_some() {
                    "An operator verifier is selected instead of Windows Hello.".to_owned()
                } else if hello {
                    "Windows Hello is available; availability is not verification.".to_owned()
                } else {
                    "Windows Hello verification is unavailable.".to_owned()
                },
            });
        }
        if cfg!(target_os = "macos") {
            let available = self.run(&["list-keychains"], None, None).is_ok();
            return Ok(Status {
                store: available,
                passkey: self.verifier_available(),
                detail: if available {
                    "macOS Keychain is available; passkey verification requires an explicit operator verifier.".to_owned()
                } else {
                    "macOS Keychain is unavailable.".to_owned()
                },
            });
        }
        let available = self.run(&["--help"], None, None).is_ok();
        Ok(Status {
            store: available,
            passkey: self.verifier_available(),
            detail: if available {
                "Linux Secret Service is available; passkey verification requires an explicit operator verifier.".to_owned()
            } else {
                "Linux Secret Service is unavailable; install secret-tool or configure an explicit passkey verifier.".to_owned()
            },
        })
    }

    pub fn get(&self, account: &str) -> Result<Option<String>, Error> {
        validate_account(account)?;
        let output = if cfg!(windows) {
            self.run(
                &["-NoProfile", "-NonInteractive", "-Command", WINDOWS_GET],
                Some(account),
                None,
            )
        } else if cfg!(target_os = "macos") {
            self.run(
                &["find-generic-password", "-s", RESOURCE, "-a", account, "-w"],
                None,
                None,
            )
        } else {
            self.run(
                &["lookup", "service", RESOURCE, "account", account],
                None,
                None,
            )
        };
        match output {
            Ok(bytes) => {
                let value = String::from_utf8(bytes).map_err(|_| {
                    Error::type_error("Credential provider returned non-UTF-8 data.")
                })?;
                if value.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(decode(value.trim())?))
                }
            }
            Err(error) if error.code == Some("E_CREDENTIAL_MISSING") => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn set(&self, account: &str, value: &str) -> Result<(), Error> {
        validate_account(account)?;
        if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
            return Err(Error::type_error(
                "Credential values must be bounded, nonempty and free of controls.",
            ));
        }
        let encoded = encode(value);
        if cfg!(windows) {
            self.run(
                &["-NoProfile", "-NonInteractive", "-Command", WINDOWS_SET],
                Some(account),
                Some(&encoded),
            )?;
        } else if cfg!(target_os = "macos") {
            self.delete(account)?;
            let input = format!("add-generic-password -s {RESOURCE} -a {account} -w {encoded}\n");
            self.run(&["-i"], None, Some(&input))?;
        } else {
            self.run(
                &[
                    "store",
                    "--label=Roster credential",
                    "service",
                    RESOURCE,
                    "account",
                    account,
                ],
                None,
                Some(&encoded),
            )?;
        }
        Ok(())
    }

    pub fn delete(&self, account: &str) -> Result<(), Error> {
        validate_account(account)?;
        let result = if cfg!(windows) {
            self.run(
                &["-NoProfile", "-NonInteractive", "-Command", WINDOWS_DELETE],
                Some(account),
                None,
            )
        } else if cfg!(target_os = "macos") {
            self.run(
                &["delete-generic-password", "-s", RESOURCE, "-a", account],
                None,
                None,
            )
        } else {
            self.run(
                &["clear", "service", RESOURCE, "account", account],
                None,
                None,
            )
        };
        match result {
            Ok(_) => Ok(()),
            Err(error) if error.code == Some("E_CREDENTIAL_MISSING") => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub fn verify(&self) -> Result<(), Error> {
        if let Some(verifier) = &self.verifier {
            if !verifier.is_absolute() || !verifier.is_file() {
                return Err(Error::type_error(
                    "ROSTER_PASSKEY_COMMAND must name an existing absolute executable.",
                ));
            }
            let mut child = Command::new(verifier)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| {
                    Error::new(
                        "PasskeyError",
                        format!("Cannot start passkey verifier: {error}"),
                    )
                })?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        return if status.success() {
                            Ok(())
                        } else {
                            Err(Error::new(
                                "PasskeyDenied",
                                "Passkey verifier did not approve the request.",
                            ))
                        };
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(Error::new(
                            "PasskeyError",
                            format!("Cannot inspect passkey verifier: {error}"),
                        ));
                    }
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::new(
                        "PasskeyDenied",
                        "Passkey verifier timed out after 30 seconds.",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        if cfg!(windows) {
            let output = self.run(
                &["-NoProfile", "-NonInteractive", "-Command", WINDOWS_VERIFY],
                None,
                None,
            )?;
            let result = String::from_utf8(output)
                .map_err(|_| Error::type_error("Passkey verifier returned non-UTF-8 data."))?;
            if result.trim() == "Verified" {
                return Ok(());
            }
            return Err(Error::new(
                "PasskeyDenied",
                format!(
                    "Windows Hello verification was not completed: {}.",
                    result.trim()
                ),
            ));
        }
        Err(Error::type_error(
            "Passkey verification is unavailable. Configure an absolute ROSTER_PASSKEY_COMMAND or use the native OS credential store explicitly.",
        ))
    }

    fn verifier_available(&self) -> bool {
        self.verifier
            .as_ref()
            .is_some_and(|path| path.is_absolute() && path.is_file())
    }

    fn run(
        &self,
        args: &[&str],
        account: Option<&str>,
        input: Option<&str>,
    ) -> Result<Vec<u8>, Error> {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if input.is_some() {
            command.stdin(Stdio::piped());
        } else {
            command.stdin(Stdio::null());
        }
        if let Some(account) = account {
            command
                .env("ROSTER_CREDENTIAL_RESOURCE", RESOURCE)
                .env("ROSTER_CREDENTIAL_ACCOUNT", account);
        }
        let mut child = command.spawn().map_err(|error| {
            Error::new(
                "CredentialStoreError",
                format!("Cannot start {}: {error}", self.program.display()),
            )
        })?;
        if let Some(input) = input
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(input.as_bytes()).map_err(|error| {
                Error::new(
                    "CredentialStoreError",
                    format!("Cannot send credential input: {error}"),
                )
            })?;
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        if let Some(stream) = child.stdout.take() {
            stream
                .take((MAX_OUTPUT + 1) as u64)
                .read_to_end(&mut stdout)
                .map_err(|error| {
                    Error::new(
                        "CredentialStoreError",
                        format!("Cannot read credential provider: {error}"),
                    )
                })?;
        }
        if let Some(stream) = child.stderr.take() {
            stream
                .take((MAX_OUTPUT + 1) as u64)
                .read_to_end(&mut stderr)
                .map_err(|error| {
                    Error::new(
                        "CredentialStoreError",
                        format!("Cannot read credential provider error: {error}"),
                    )
                })?;
        }
        if stdout.len() > MAX_OUTPUT || stderr.len() > MAX_OUTPUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(
                "CredentialStoreError",
                "Credential provider exceeded its bounded output.",
            ));
        }
        let status = child.wait().map_err(|error| {
            Error::new(
                "CredentialStoreError",
                format!("Cannot wait for credential provider: {error}"),
            )
        })?;
        if status.success() {
            return Ok(stdout);
        }
        let detail = String::from_utf8_lossy(&stderr);
        if status.code() == Some(3)
            || (cfg!(target_os = "macos") && status.code() == Some(44))
            || (cfg!(target_os = "linux") && status.code() == Some(1) && detail.trim().is_empty())
        {
            return Err(Error::new("CredentialStoreError", "Credential not found.")
                .coded("E_CREDENTIAL_MISSING"));
        }
        let mut detail = detail.chars().take(512).collect::<String>();
        if let Some(input) = input {
            detail = detail.replace(input, "[REDACTED]");
        }
        Err(Error::new(
            "CredentialStoreError",
            format!(
                "Credential provider failed ({}): {}",
                status.code().unwrap_or(-1),
                detail.trim()
            ),
        ))
    }
}

fn validate_account(account: &str) -> Result<(), Error> {
    if account.is_empty()
        || account.len() > 64
        || !account
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(Error::type_error(
            "Credential account names must be bounded ASCII identifiers.",
        ));
    }
    Ok(())
}

fn encode(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn decode(value: &str) -> Result<String, Error> {
    if value.len() % 2 != 0 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Error::type_error(
            "Credential provider returned an invalid encoded value.",
        ));
    }
    let mut bytes = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks_exact(2) {
        let text = std::str::from_utf8(pair)
            .map_err(|_| Error::type_error("Credential provider returned invalid hex."))?;
        bytes.push(
            u8::from_str_radix(text, 16)
                .map_err(|_| Error::type_error("Credential provider returned invalid hex."))?,
        );
    }
    String::from_utf8(bytes)
        .map_err(|_| Error::type_error("Credential provider returned invalid UTF-8."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_accounts_are_bounded_and_native_provider_is_explicit() {
        assert!(validate_account("vault-master").is_ok());
        assert!(validate_account("../secret").is_err());
        assert!(validate_account("bad value").is_err());
        assert!(Provider::native().program.file_name().is_some());
    }

    #[test]
    fn passkey_requirement_is_explicit() -> Result<(), Error> {
        let environment = crate::json::Value::object(vec![(
            "ROSTER_REQUIRE_PASSKEY",
            crate::json::Value::string("true"),
        )]);
        assert!(required(&environment)?);
        let environment = crate::json::Value::object(vec![(
            "ROSTER_REQUIRE_PASSKEY",
            crate::json::Value::string("false"),
        )]);
        assert!(!required(&environment)?);
        let environment = crate::json::Value::object(vec![(
            "ROSTER_REQUIRE_PASSKEY",
            crate::json::Value::string("invalid"),
        )]);
        assert!(required(&environment).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_password_vault_round_trip_is_bounded() -> Result<(), Box<dyn std::error::Error>> {
        let provider = Provider::native();
        let status = provider.status()?;
        if !status.store {
            return Ok(());
        }
        let account = format!("proof-{}", crate::state::files::nonce()?);
        provider.set(&account, "roster-proof-value")?;
        assert_eq!(
            provider.get(&account)?.as_deref(),
            Some("roster-proof-value")
        );
        provider.delete(&account)?;
        assert!(provider.get(&account)?.is_none());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn vault_master_key_migrates_without_losing_entries() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = std::env::temp_dir().join(format!(
            "roster-vault-provider-{}",
            crate::state::files::nonce()?
        ));
        let directory = root.join("vault");
        let vault = crate::vault::FileVault::new(&directory)?;
        vault.set("PROOF", "fixture-value")?;
        let key = directory.join(".key");
        assert!(key.is_file());
        let provider = Provider::native();
        if !provider.status()?.store {
            std::fs::remove_dir_all(root)?;
            return Ok(());
        }
        let normalized = crate::paths::absolute(&directory)?
            .to_string_lossy()
            .replace('\\', "/");
        let normalized = if cfg!(windows) {
            normalized.to_ascii_lowercase()
        } else {
            normalized
        };
        let hash = crate::identity::sha256_hex(normalized.as_bytes());
        let account = format!("vault-{}", hash.get(..16).ok_or("missing hash prefix")?);
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            vault.secure()?;
            assert!(!key.exists());
            assert_eq!(vault.get("PROOF")?.as_deref(), Some("fixture-value"));
            vault.secure()?;
            Ok(())
        })();
        provider.delete(&account)?;
        std::fs::remove_dir_all(root)?;
        result
    }
}
