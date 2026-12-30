use std::fmt::{self, Write};
use std::path::{Path, PathBuf};

use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use base64::Engine;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use zeroize::Zeroizing;

use crate::json::Value;
use crate::text::Text;
use crate::{Error, config, paths};

mod platform;

pub const MAX_SECRET_BYTES: usize = 65_536;
pub const MAX_ENVELOPE_BYTES: usize = MAX_SECRET_BYTES.div_ceil(3) * 4 + 256;
pub const MAX_DIRECTORY_ENTRIES: usize = 4_096;
pub const MAX_PATH_COMPONENTS: usize = 256;
pub const MAX_PATH_UNITS: usize = 32_766;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultError {
    Name,
    AppCredential,
    Value,
    PrivateKey,
    Directory,
    Containment,
    Linked,
    Ownership,
    Permissions,
    Changed,
    MissingKey,
    KeySize,
    Envelope,
    InvalidEntry,
    ForbiddenEntry,
    Limit,
    Random,
    Io,
    Read,
    Write,
    List,
    Cleanup,
    Unsupported,
}

impl VaultError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Name => "ROSTER_VAULT_NAME",
            Self::AppCredential => "ROSTER_VAULT_APP_CREDENTIAL",
            Self::Value => "ROSTER_VAULT_VALUE",
            Self::PrivateKey => "ROSTER_VAULT_PRIVATE_KEY",
            Self::Directory => "ROSTER_VAULT_DIRECTORY",
            Self::Containment => "ROSTER_VAULT_CONTAINMENT",
            Self::Linked => "ROSTER_VAULT_LINKED",
            Self::Ownership => "ROSTER_VAULT_OWNERSHIP",
            Self::Permissions => "ROSTER_VAULT_PERMISSIONS",
            Self::Changed => "ROSTER_VAULT_CHANGED",
            Self::MissingKey => "ROSTER_VAULT_MISSING_KEY",
            Self::KeySize => "ROSTER_VAULT_KEY_SIZE",
            Self::Envelope => "ROSTER_VAULT_AUTHENTICATION",
            Self::InvalidEntry => "ROSTER_VAULT_ENTRY",
            Self::ForbiddenEntry => "ROSTER_VAULT_FORBIDDEN_ENTRY",
            Self::Limit => "ROSTER_VAULT_LIMIT",
            Self::Random => "ROSTER_VAULT_RANDOM",
            Self::Io => "ROSTER_VAULT_IO",
            Self::Read => "ROSTER_VAULT_READ",
            Self::Write => "ROSTER_VAULT_WRITE",
            Self::List => "ROSTER_VAULT_LIST",
            Self::Cleanup => "ROSTER_VAULT_CLEANUP",
            Self::Unsupported => "ROSTER_VAULT_UNSUPPORTED",
        }
    }
}

impl fmt::Display for VaultError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Name => "Secret names must be 1-64 ASCII letters, digits or underscores, starting with a letter or underscore.",
            Self::AppCredential => "GitHub App credentials cannot be stored in the LLM vault.",
            Self::Value => "A secret must be a non-empty string.",
            Self::PrivateKey => "PEM private keys must not be stored in the LLM vault.",
            Self::Directory => "The vault directory must be a non-empty, bounded filesystem path.",
            Self::Containment => "The file vault must be outside a Git worktree, with no symbolic links or reparse points in its path.",
            Self::Linked => "Vault files must be regular files with one link, not symbolic links or reparse points. The vault location must be a directory, not a symbolic link.",
            Self::Ownership => "The file vault contains an object not owned by the effective OS user; preserve it and choose an owned vault.",
            Self::Permissions => "Unable to secure or verify owner-only vault permissions; preserve the vault and check filesystem ACL support and access.",
            Self::Changed => "The file vault path or file identity changed during the operation; preserve it and retry only after resolving the path change.",
            Self::MissingKey => "The vault key is missing; restore it before reading or writing existing entries.",
            Self::KeySize => "The vault key must contain 32 bytes; preserve it and restore the original complete key.",
            Self::Envelope => "The vault entry is invalid or could not be authenticated; preserve the entry and its original key.",
            Self::InvalidEntry => "The vault contains an invalid entry; preserve it for explicit recovery.",
            Self::ForbiddenEntry => "The vault contains a forbidden GitHub App entry.",
            Self::Limit => "The file vault exceeds a bounded input limit; preserve it and consult the documented vault limits.",
            Self::Random => "The operating system could not provide cryptographic randomness; this operation did not publish a secret entry. Preserve any existing vault key.",
            Self::Io => "Unable to read, list or write the file vault. Check its location and permissions.",
            Self::Read => "Unable to read the file vault. Check its location and permissions.",
            Self::Write => "Unable to write the file vault. Check its location and permissions.",
            Self::List => "Unable to list the file vault. Check its location and permissions.",
            Self::Cleanup => "Unable to remove an owned incomplete vault write; preserve the vault for explicit recovery.",
            Self::Unsupported => "Native secure vault operations are unavailable on this platform or filesystem; no weaker provider was substituted.",
        })
    }
}

impl std::error::Error for VaultError {}

impl From<VaultError> for Error {
    fn from(error: VaultError) -> Self {
        let name = if matches!(
            error,
            VaultError::Name
                | VaultError::AppCredential
                | VaultError::Value
                | VaultError::PrivateKey
                | VaultError::Directory
        ) {
            "TypeError"
        } else {
            "VaultError"
        };
        Self::new(name, error.to_string()).coded(error.code())
    }
}

pub fn validate_secret_name(name: &Text) -> Result<(), VaultError> {
    if !crate::llm::redact::valid_secret_identifier(name) {
        return Err(VaultError::Name);
    }
    if !crate::llm::redact::valid_secret_name(name) {
        return Err(VaultError::AppCredential);
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), VaultError> {
    if name.len() > 64 {
        return Err(VaultError::Name);
    }
    validate_secret_name(&Text::from(name))
}

fn validate_value(value: &str) -> Result<(), VaultError> {
    if value.is_empty() {
        return Err(VaultError::Value);
    }
    if value.len() > MAX_SECRET_BYTES {
        return Err(VaultError::Limit);
    }
    let private_key = regex_lite::Regex::new(r"(?i)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")
        .map_err(|_| VaultError::Unsupported)?;
    if private_key.is_match(value) {
        return Err(VaultError::PrivateKey);
    }
    Ok(())
}

fn random<const N: usize>() -> Result<[u8; N], VaultError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| VaultError::Random)?;
    Ok(bytes)
}

fn hexadecimal(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let _ = write!(&mut encoded, "{byte:02x}");
    }
    encoded
}

fn entry_name(name: &str) -> String {
    format!("{}.json", hexadecimal(name.as_bytes()))
}

fn entry_secret_name(filename: &str) -> Result<Option<String>, VaultError> {
    let Some(encoded) = filename.strip_suffix(".json") else {
        return Ok(None);
    };
    if !(2..=128).contains(&encoded.len())
        || encoded.len() % 2 != 0
        || !encoded
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(VaultError::InvalidEntry);
    }
    let bytes = encoded
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|text| u8::from_str_radix(text, 16).ok())
                .ok_or(VaultError::InvalidEntry)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let name = String::from_utf8(bytes).map_err(|_| VaultError::InvalidEntry)?;
    validate_secret_name(&Text::from(name.as_str())).map_err(|error| {
        if error == VaultError::AppCredential {
            VaultError::ForbiddenEntry
        } else {
            VaultError::InvalidEntry
        }
    })?;
    Ok(Some(name))
}

fn base64() -> GeneralPurpose {
    GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    )
}

fn encrypt(name: &str, value: &str, key: &[u8], iv: &[u8; 12]) -> Result<Vec<u8>, VaultError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| VaultError::KeySize)?;
    let mut ciphertext = Zeroizing::new(value.as_bytes().to_vec());
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(iv), name.as_bytes(), &mut ciphertext)
        .map_err(|_| VaultError::Envelope)?;
    Ok(format!(
        "{{\"version\":1,\"iv\":\"{}\",\"tag\":\"{}\",\"ciphertext\":\"{}\"}}",
        base64().encode(iv),
        base64().encode(tag),
        base64().encode(&*ciphertext),
    )
    .into_bytes())
}

fn decrypt(name: &str, stored: &[u8], key: &[u8]) -> Result<String, VaultError> {
    let entry: serde_json::Value =
        serde_json::from_slice(stored).map_err(|_| VaultError::Envelope)?;
    if entry.get("version").and_then(serde_json::Value::as_f64) != Some(1.0) {
        return Err(VaultError::Envelope);
    }
    let decode = |field| {
        let value = entry
            .get(field)
            .and_then(serde_json::Value::as_str)
            .ok_or(VaultError::Envelope)?;
        base64().decode(value).map_err(|_| VaultError::Envelope)
    };
    let iv = decode("iv")?;
    let tag = decode("tag")?;
    let mut ciphertext = Zeroizing::new(decode("ciphertext")?);
    if iv.len() != 12 || tag.len() != 16 {
        return Err(VaultError::Envelope);
    }
    if ciphertext.len() > MAX_SECRET_BYTES {
        return Err(VaultError::Limit);
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| VaultError::KeySize)?;
    cipher
        .decrypt_in_place_detached(
            Nonce::from_slice(&iv),
            name.as_bytes(),
            &mut ciphertext,
            Tag::from_slice(&tag),
        )
        .map_err(|_| VaultError::Envelope)?;
    let value = std::str::from_utf8(&ciphertext).map_err(|_| VaultError::Envelope)?;
    Ok(value.to_owned())
}

pub struct FileVault {
    directory: PathBuf,
}

impl FileVault {
    pub fn new(directory: impl AsRef<Path>) -> Result<Self, VaultError> {
        let path = directory.as_ref();
        let text = path.to_str().ok_or(VaultError::Directory)?;
        if text.encode_utf16().take(MAX_PATH_UNITS + 1).count() > MAX_PATH_UNITS
            || text.encode_utf16().all(crate::text::is_space)
        {
            return Err(VaultError::Directory);
        }
        let directory = paths::absolute(path).map_err(|_| VaultError::Directory)?;
        if directory.file_name().is_none()
            || directory.components().count() > MAX_PATH_COMPONENTS
            || directory
                .to_str()
                .ok_or(VaultError::Directory)?
                .encode_utf16()
                .count()
                > MAX_PATH_UNITS
        {
            return Err(VaultError::Directory);
        }
        Ok(Self { directory })
    }

    pub fn from_environment(environment: &Value) -> Result<Self, Error> {
        let user_profile = config::environment_value(environment, "USERPROFILE")?;
        let unix_home = config::environment_value(environment, "HOME")?;
        let primary_home = if cfg!(windows) {
            user_profile.or(unix_home)
        } else {
            unix_home.or(user_profile)
        };
        let overridden_test_home = config::environment_value(environment, "USERPROFILE")?
            .zip(config::environment_value(environment, "HOME")?)
            .filter(|(u, h)| u == h)
            .map(|(u, _)| u);
        let home = match (
            overridden_test_home,
            config::environment_value(environment, "ROSTER_MACHINE_HOME")?,
        ) {
            (Some(test_home), Some(machine_home)) if test_home != machine_home => test_home,
            (_, Some(v)) => v,
            (_, None) => primary_home.ok_or_else(|| Error::from(VaultError::Directory))?,
        }
        .to_utf8()
        .map_err(|_| Error::from(VaultError::Directory))?;
        Self::new(Path::new(&home).join(".roster").join("vault")).map_err(Error::from)
    }

    fn names(directory: &platform::Directory) -> Result<Vec<String>, VaultError> {
        let mut names = Vec::new();
        for filename in directory.entries()? {
            if let Some(name) = entry_secret_name(&filename)? {
                directory
                    .inspect(&filename)
                    .map_err(|error| {
                        if error == VaultError::Linked {
                            VaultError::InvalidEntry
                        } else {
                            error
                        }
                    })?
                    .ok_or(VaultError::Changed)?;
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn provider_account(&self) -> Result<String, VaultError> {
        let normalized = self.directory.to_string_lossy().replace('\\', "/");
        let normalized = if cfg!(windows) {
            normalized.to_ascii_lowercase()
        } else {
            normalized
        };
        let hash = crate::identity::sha256_hex(normalized.as_bytes());
        Ok(format!(
            "vault-{}",
            hash.get(..16).ok_or(VaultError::Directory)?
        ))
    }

    fn provider_marker(
        &self,
        directory: &platform::Directory,
    ) -> Result<Option<String>, VaultError> {
        let Some(marker) = directory.read(".provider", 64)? else {
            return Ok(None);
        };
        let account = self.provider_account()?;
        if marker.as_slice() != format!("os-credential:{account}\n").as_bytes() {
            return Err(VaultError::InvalidEntry);
        }
        Ok(Some(account))
    }

    pub fn storage_status(&self) -> Result<String, VaultError> {
        let Some(directory) = platform::Directory::prepare(&self.directory, false)? else {
            return Ok("Vault: empty; no key configured.\n".to_owned());
        };
        let count = Self::names(&directory)?.len();
        let provider = self.provider_marker(&directory)?.is_some();
        let key = directory.inspect(".key")?;
        if let Some(file) = &key
            && file.metadata().map_err(|_| VaultError::Io)?.len() != 32
        {
            return Err(VaultError::KeySize);
        }
        let storage = match (provider, key.is_some()) {
            (true, true) => "migration incomplete; both keys present. Retry vault secure",
            (true, false) => "OS credential store configured; availability not checked",
            (false, true) => "private file key; use vault secure for OS storage",
            (false, false) if count == 0 => "no key configured",
            (false, false) => return Err(VaultError::MissingKey),
        };
        directory.current()?;
        Ok(format!("Vault: {count} entries; {storage}.\n"))
    }

    fn key(
        &self,
        directory: &platform::Directory,
        create: bool,
    ) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        if let Some(account) = self.provider_marker(directory)? {
            let provider = crate::credential::Provider::native();
            let value = provider.get(&account).map_err(|_| VaultError::MissingKey)?;
            let value = value.ok_or(VaultError::MissingKey)?;
            return Self::decode_provider_key(&value);
        }
        let mut key = directory.read(".key", 33)?;
        if key.is_none() && create {
            if !Self::names(directory)?.is_empty() {
                key = directory.read(".key", 33)?;
                if key.is_none() {
                    return Err(VaultError::MissingKey);
                }
            } else {
                let mut generated = Zeroizing::new(vec![0; 32]);
                getrandom::fill(&mut generated).map_err(|_| VaultError::Random)?;
                directory.atomic(".key", &generated, true)?;
                key = directory.read(".key", 33)?;
            }
        }
        let key = key.ok_or(VaultError::MissingKey)?;
        if key.len() != 32 {
            return Err(VaultError::KeySize);
        }
        Ok(key)
    }

    pub fn secure(&self) -> Result<(), Error> {
        crate::state::secure::private_directory(&self.directory, true)?;
        let marker = self.directory.join(".provider");
        let mut gate = None;
        for _ in 0..20 {
            gate = crate::state::locks::Gate::try_acquire(&marker)?;
            if gate.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let gate = gate.ok_or_else(|| Error::type_error("Vault migration is busy in another Roster process; retry after it releases the lock."))?;
        let result = self.secure_inner();
        crate::state::locks::finish(result, gate.finish())
    }

    fn secure_inner(&self) -> Result<(), Error> {
        let provider = crate::credential::Provider::native();
        let status = provider.status()?;
        if !status.store {
            return Err(Error::type_error(format!(
                "OS credential storage is unavailable: {}",
                status.detail
            )));
        }
        crate::state::secure::private_directory(&self.directory, false)?;
        let marker = self.directory.join(".provider");
        let key_path = self.directory.join(".key");
        let account = self.provider_account()?;
        if marker.exists() {
            let saved = crate::state::secure::read(&marker, 64)?
                .ok_or_else(|| Error::type_error("Vault credential marker disappeared."))?;
            if crate::paths::file_information(&marker)?.links != 1 {
                return Err(Error::type_error(
                    "Vault credential marker must be single-link.",
                ));
            }
            if saved.bytes != format!("os-credential:{account}\n").as_bytes() {
                return Err(Error::type_error(
                    "Vault credential marker does not match this vault; preserve it and inspect the provider.",
                ));
            }
            let stored = provider.get(&account)?;
            let stored = stored.ok_or_else(|| Error::type_error("OS credential store no longer contains the vault master key; restore it before using the vault."))?;
            let decoded = Self::decode_provider_key(&stored).map_err(Error::from)?;
            if key_path.exists() {
                let file = crate::state::secure::read(&key_path, 33)?.ok_or_else(|| {
                    Error::type_error("Vault file key disappeared during migration.")
                })?;
                if file.bytes != decoded.as_slice() {
                    return Err(Error::type_error(
                        "OS credential key and file key differ; preserve both and inspect the vault.",
                    ));
                }
                std::fs::remove_file(&key_path).map_err(|error| {
                    crate::state::secure::io_error("Remove migrated vault key", &key_path, error)
                })?;
            }
            return Ok(());
        }
        let key = match crate::state::secure::read(&key_path, 33)? {
            Some(snapshot) => {
                if crate::paths::file_information(&key_path)?.links != 1 {
                    return Err(Error::type_error(
                        "Vault file key must be single-link before migration.",
                    ));
                }
                snapshot.bytes
            }
            None if self.list()?.is_empty() => {
                let mut generated = vec![0; 32];
                getrandom::fill(&mut generated).map_err(|_| VaultError::Random)?;
                generated
            }
            None => return Err(VaultError::MissingKey.into()),
        };
        if key.len() != 32 {
            return Err(VaultError::KeySize.into());
        }
        let encoded = key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        provider.set(&account, &encoded)?;
        let stored = provider.get(&account)?;
        if stored.as_deref() != Some(encoded.as_str()) {
            return Err(Error::type_error(
                "OS credential store did not round-trip the vault master key; file key was preserved.",
            ));
        }
        crate::state::files::atomic_write_bytes(
            &marker,
            format!("os-credential:{account}\n").as_bytes(),
            64,
        )?;
        crate::state::secure::sync_directory(&self.directory)?;
        if key_path.exists() {
            std::fs::remove_file(&key_path).map_err(|error| {
                crate::state::secure::io_error("Remove migrated vault key", &key_path, error)
            })?;
        }
        Ok(())
    }
    fn decode_provider_key(value: &str) -> Result<Zeroizing<Vec<u8>>, VaultError> {
        if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(VaultError::KeySize);
        }
        let mut key = Zeroizing::new(Vec::with_capacity(32));
        for pair in value.as_bytes().chunks_exact(2) {
            let text = std::str::from_utf8(pair).map_err(|_| VaultError::KeySize)?;
            key.push(u8::from_str_radix(text, 16).map_err(|_| VaultError::KeySize)?);
        }
        Ok(key)
    }

    pub fn get(&self, name: &str) -> Result<Option<String>, VaultError> {
        self.read_entry(name).map_err(|error| {
            if error == VaultError::Io {
                VaultError::Read
            } else {
                error
            }
        })
    }

    fn read_entry(&self, name: &str) -> Result<Option<String>, VaultError> {
        validate_name(name)?;
        let Some(directory) = platform::Directory::prepare(&self.directory, false)? else {
            return Ok(None);
        };
        let Some(stored) = directory.read(&entry_name(name), MAX_ENVELOPE_BYTES)? else {
            return Ok(None);
        };
        let key = self.key(&directory, false)?;
        let value = decrypt(name, &stored, &key)?;
        directory.current()?;
        Ok(Some(value))
    }

    pub fn set(&self, name: &str, value: &str) -> Result<(), VaultError> {
        self.write_entry(name, value).map_err(|error| {
            if error == VaultError::Io {
                VaultError::Write
            } else {
                error
            }
        })
    }

    fn write_entry(&self, name: &str, value: &str) -> Result<(), VaultError> {
        validate_name(name)?;
        validate_value(value)?;
        let directory =
            platform::Directory::prepare(&self.directory, true)?.ok_or(VaultError::Directory)?;
        let key = self.key(&directory, true)?;
        let stored = encrypt(name, value, &key, &random::<12>()?)?;
        directory.atomic(&entry_name(name), &stored, false)?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<String>, VaultError> {
        self.list_entries().map_err(|error| {
            if error == VaultError::Io {
                VaultError::List
            } else {
                error
            }
        })
    }

    fn list_entries(&self) -> Result<Vec<String>, VaultError> {
        let Some(directory) = platform::Directory::prepare(&self.directory, false)? else {
            return Ok(Vec::new());
        };
        let names = Self::names(&directory)?;
        directory.current()?;
        Ok(names)
    }
}

#[cfg(test)]
mod tests;
