//! Rails-style encrypted secrets vault (`secrets.enc` + `master.key`) using
//! `XChaCha20-Poly1305` AEAD, plus `rgr secrets` CLI operations, mruby file
//! guard checks, and `code_eval` output redaction.

use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rgr_mruby::{Context, HostModule, RuntimeError, Value, args, sys};
use rgr_std::register_doc;
use zeroize::Zeroize;

use crate::config;

const SECRETS_RB_SOURCE: &str = include_str!("../mrblib/secrets.rb");
const SECRETS_RBS: &str = include_str!("../sig/secrets.rbs");

const WIRE_PREFIX: &str = "rgr-secrets-v1:";
const WIRE_AAD: &[u8] = b"rgr-secrets-v1";
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 24;
const MIN_REDACT_LEN: usize = 6;

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Default plaintext template encrypted into a freshly initialized `.rgr/secrets.enc`.
pub(crate) const SECRETS_PLAINTEXT_TEMPLATE: &str = "\
# rgr encrypted secrets (KEY=VALUE format).
# Edit via `rgr secrets unlock` -> edit `.rgr/.secrets.unlocked` -> `rgr secrets lock`,
# or directly via `rgr secrets set KEY VALUE`.
#
# Tip: Store your shared API key once globally with:
#   rgr secrets --global set DEEPSEEK_API_KEY sk-...

DEEPSEEK_API_KEY=
";

/// Master key filename (32 bytes encoded as 64 lowercase hex characters).
pub(crate) const MASTER_KEY_FILE: &str = "master.key";
/// Encrypted secrets vault filename (safe to commit to git).
pub(crate) const SECRETS_ENC_FILE: &str = "secrets.enc";
/// Temporary decrypted editing file created by `rgr secrets unlock` and removed by `lock`.
pub(crate) const SECRETS_UNLOCKED_FILE: &str = ".secrets.unlocked";

/// 256-bit symmetric key for `XChaCha20-Poly1305` secrets encryption.
///
/// Key bytes are automatically wiped via [`Zeroize`] when dropped.
#[derive(PartialEq, Eq)]
pub(crate) struct MasterKey([u8; KEY_BYTES]);

impl Drop for MasterKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([REDACTED])")
    }
}

impl MasterKey {
    /// Generate a fresh cryptographically random 256-bit key.
    ///
    /// # Errors
    /// Returns an error string if OS CSPRNG generation fails.
    pub(crate) fn generate() -> Result<Self, String> {
        let mut bytes = [0u8; KEY_BYTES];
        getrandom::fill(&mut bytes).map_err(|e| format!("failed to generate master key: {e}"))?;
        Ok(Self(bytes))
    }

    /// Parse a 64-character hex-encoded 256-bit master key.
    ///
    /// # Errors
    /// Returns an error string if the input is not 64 valid hex characters.
    pub(crate) fn from_hex(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.len() != KEY_BYTES * 2 {
            return Err(format!(
                "invalid master key length: expected {} hex characters, got {}",
                KEY_BYTES * 2,
                trimmed.len()
            ));
        }
        let mut bytes = [0u8; KEY_BYTES];
        let (chunks, _) = trimmed.as_bytes().as_chunks::<2>();
        for (idx, &[hi_b, lo_b]) in chunks.iter().enumerate() {
            let hi = decode_hex_nibble(hi_b)
                .ok_or_else(|| "invalid hex character in master key".to_owned())?;
            let lo = decode_hex_nibble(lo_b)
                .ok_or_else(|| "invalid hex character in master key".to_owned())?;
            bytes[idx] = (hi << 4) | lo;
        }
        Ok(Self(bytes))
    }

    /// Encode this key as 64 lowercase hexadecimal characters.
    #[must_use]
    pub(crate) fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(KEY_BYTES * 2);
        for &b in &self.0 {
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
        out
    }

    /// Encrypt UTF-8 plaintext into the versioned `secrets.enc` wire format.
    ///
    /// # Errors
    /// Returns an error string if nonce generation or AEAD encryption fails.
    pub(crate) fn encrypt(&self, plaintext: &str) -> Result<String, String> {
        let mut nonce_bytes = [0u8; NONCE_BYTES];
        getrandom::fill(&mut nonce_bytes)
            .map_err(|e| format!("failed to generate encryption nonce: {e}"))?;

        let cipher = XChaCha20Poly1305::new((&self.0).into());
        let nonce = XNonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: WIRE_AAD,
                },
            )
            .map_err(|_| "failed to encrypt secrets payload".to_owned())?;

        let mut packed = Vec::with_capacity(NONCE_BYTES + ciphertext.len());
        packed.extend_from_slice(&nonce_bytes);
        packed.extend_from_slice(&ciphertext);
        let encoded = BASE64.encode(&packed);

        Ok(format!(
            "# rgr encrypted secrets (XChaCha20-Poly1305) — safe to commit to git.\n\
             # Edit with `rgr secrets unlock` -> edit -> `rgr secrets lock`, or `rgr secrets set KEY VALUE`.\n\
             {WIRE_PREFIX}{encoded}\n"
        ))
    }

    /// Decrypt a `secrets.enc` wire document back into UTF-8 plaintext.
    ///
    /// # Errors
    /// Returns an error string if the wire format is malformed, authentication
    /// fails (wrong master key or tampered ciphertext), or the plaintext is not UTF-8.
    pub(crate) fn decrypt(&self, document: &str) -> Result<String, String> {
        let payload_line = document
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .ok_or_else(|| "encrypted secrets file is empty".to_owned())?;

        let encoded = payload_line
            .strip_prefix(WIRE_PREFIX)
            .ok_or_else(|| format!("unsupported secrets file header (expected `{WIRE_PREFIX}`)"))?;

        let packed = BASE64
            .decode(encoded.trim())
            .map_err(|e| format!("invalid base64 in secrets file: {e}"))?;
        if packed.len() <= NONCE_BYTES {
            return Err("truncated encrypted secrets payload".to_owned());
        }

        let (nonce_bytes, ciphertext) = packed.split_at(NONCE_BYTES);
        let cipher = XChaCha20Poly1305::new((&self.0).into());
        let nonce = XNonce::from_slice(nonce_bytes);
        let plaintext = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: WIRE_AAD,
                },
            )
            .map_err(|_| {
                "failed to decrypt secrets (wrong master.key or tampered secrets.enc)".to_owned()
            })?;

        String::from_utf8(plaintext)
            .map_err(|e| format!("decrypted secrets are not valid UTF-8: {e}"))
    }
}

/// Target vault scope for `rgr secrets` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VaultScope {
    /// Current project's `.rgr/` directory.
    Project,
    /// User's global `~/.config/rgr/` directory.
    Global,
}

/// Where the active master key was resolved from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MasterKeySource {
    /// Provided via `RGR_MASTER_KEY` environment variable.
    EnvVar,
    /// Loaded from `<project>/.rgr/master.key`.
    ProjectFile(PathBuf),
    /// Loaded from `~/.config/rgr/master.key`.
    GlobalFile(PathBuf),
}

impl fmt::Display for MasterKeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnvVar => f.write_str("environment variable `RGR_MASTER_KEY`"),
            Self::ProjectFile(p) | Self::GlobalFile(p) => write!(f, "`{}`", p.display()),
        }
    }
}

/// Resolved master key together with its source location.
#[derive(Debug)]
pub(crate) struct ResolvedMasterKey {
    pub(crate) key: MasterKey,
    pub(crate) source: MasterKeySource,
}

/// Outcome of initializing `<rgr_dir>/secrets.enc` during `rgr init`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InitSecretsOutcome {
    /// Wrote a freshly encrypted `secrets.enc` (and optionally generated a new global `master.key`).
    Created {
        key_source: MasterKeySource,
        key_created: bool,
    },
    /// Preserved an existing `secrets.enc` without generating a mismatched `master.key`.
    Kept { key_source: Option<MasterKeySource> },
}

/// CLI subcommands under `rgr secrets`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SecretsCommand {
    List {
        scope: Option<VaultScope>,
    },
    Set {
        scope: VaultScope,
        key: String,
        value: Option<String>,
    },
    Unset {
        scope: VaultScope,
        key: String,
    },
    Unlock {
        scope: VaultScope,
        force: bool,
    },
    Lock {
        scope: VaultScope,
    },
    Key,
}

/// Return `<dir>/secrets.enc`.
#[must_use]
pub(crate) fn secrets_enc_path(dir: &Path) -> PathBuf {
    dir.join(SECRETS_ENC_FILE)
}

/// Return `<dir>/.secrets.unlocked`.
#[must_use]
pub(crate) fn secrets_unlocked_path(dir: &Path) -> PathBuf {
    dir.join(SECRETS_UNLOCKED_FILE)
}

/// Return `<dir>/master.key`.
#[must_use]
pub(crate) fn master_key_path(dir: &Path) -> PathBuf {
    dir.join(MASTER_KEY_FILE)
}

fn env_master_key() -> Option<String> {
    env::var("RGR_MASTER_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Resolve an existing master key across `RGR_MASTER_KEY` > `<rgr_dir>/master.key` > `~/.config/rgr/master.key`.
///
/// Pass `rgr_dir = None` when resolving for the global vault (`~/.config/rgr/secrets.enc`)
/// so a project-local `.rgr/master.key` never shadows the user's global key.
///
/// # Errors
/// Returns an error string if a key source exists but is unreadable or malformed.
pub(crate) fn find_master_key(rgr_dir: Option<&Path>) -> Result<Option<ResolvedMasterKey>, String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    find_master_key_with_sources(env_key.as_deref(), rgr_dir, global_dir.as_deref())
}

fn find_master_key_with_sources(
    env_key: Option<&str>,
    rgr_dir: Option<&Path>,
    global_dir: Option<&Path>,
) -> Result<Option<ResolvedMasterKey>, String> {
    if let Some(raw) = env_key.map(str::trim).filter(|s| !s.is_empty()) {
        let key = MasterKey::from_hex(raw)
            .map_err(|e| format!("invalid `RGR_MASTER_KEY` environment variable: {e}"))?;
        return Ok(Some(ResolvedMasterKey {
            key,
            source: MasterKeySource::EnvVar,
        }));
    }

    if let Some(dir) = rgr_dir {
        let project_key = master_key_path(dir);
        if let Some(raw) = read_optional_file(&project_key)? {
            let key = MasterKey::from_hex(&raw)
                .map_err(|e| format!("invalid master key in `{}`: {e}", project_key.display()))?;
            return Ok(Some(ResolvedMasterKey {
                key,
                source: MasterKeySource::ProjectFile(project_key),
            }));
        }
    }

    if let Some(dir) = global_dir {
        let global_key = master_key_path(dir);
        if let Some(raw) = read_optional_file(&global_key)? {
            let key = MasterKey::from_hex(&raw)
                .map_err(|e| format!("invalid master key in `{}`: {e}", global_key.display()))?;
            return Ok(Some(ResolvedMasterKey {
                key,
                source: MasterKeySource::GlobalFile(global_key),
            }));
        }
    }

    Ok(None)
}

/// Resolve an existing master key or generate `~/.config/rgr/master.key` (`0600`) when none exists.
///
/// Returns `(resolved_key, created_new)`.
///
/// # Errors
/// Returns an error string if resolving fails, no global config directory is available,
/// or writing the new key fails.
pub(crate) fn ensure_master_key(
    rgr_dir: Option<&Path>,
) -> Result<(ResolvedMasterKey, bool), String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    ensure_master_key_with_sources(env_key.as_deref(), rgr_dir, global_dir.as_deref())
}

fn ensure_master_key_with_sources(
    env_key: Option<&str>,
    rgr_dir: Option<&Path>,
    global_dir: Option<&Path>,
) -> Result<(ResolvedMasterKey, bool), String> {
    if let Some(existing) = find_master_key_with_sources(env_key, rgr_dir, global_dir)? {
        return Ok((existing, false));
    }

    let global_dir = global_dir.ok_or_else(|| {
        "cannot determine global config directory for `master.key`; set `RGR_MASTER_KEY` or `RGR_CONFIG_DIR`".to_owned()
    })?;
    create_dir_private(global_dir)?;

    let key = MasterKey::generate()?;
    let key_path = master_key_path(global_dir);
    let content = format!("{}\n", key.to_hex());
    write_file_secret(&key_path, content.as_bytes())?;

    Ok((
        ResolvedMasterKey {
            key,
            source: MasterKeySource::GlobalFile(key_path),
        },
        true,
    ))
}

/// Load decrypted key-value entries from a single `secrets.enc` file.
///
/// Returns `Ok(None)` when the file does not exist.
///
/// # Errors
/// Returns an error string if the file exists but no master key is available,
/// or if reading/decryption fails.
pub(crate) fn load_vault_entries(
    vault_dir: &Path,
    project_key_dir: Option<&Path>,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    load_vault_entries_with_sources(
        vault_dir,
        env_key.as_deref(),
        project_key_dir,
        global_dir.as_deref(),
    )
}

fn load_vault_entries_with_sources(
    vault_dir: &Path,
    env_key: Option<&str>,
    project_key_dir: Option<&Path>,
    global_dir: Option<&Path>,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let enc_path = secrets_enc_path(vault_dir);
    let Some(doc) = read_optional_file(&enc_path)? else {
        return Ok(None);
    };
    let resolved =
        find_master_key_with_sources(env_key, project_key_dir, global_dir)?.ok_or_else(|| {
            format!(
                "cannot decrypt `{}`: no master key found (place your key in `~/.config/rgr/master.key` or set `RGR_MASTER_KEY`)",
                enc_path.display()
            )
        })?;
    let plaintext = resolved
        .key
        .decrypt(&doc)
        .map_err(|e| format!("`{}` (using {}): {e}", enc_path.display(), resolved.source))?;
    Ok(Some(config::parse_dotenv_str(&plaintext)))
}

/// Load merged decrypted secrets across global (`~/.config/rgr/secrets.enc`) and
/// project (`<rgr_dir>/secrets.enc`), with project keys overriding global keys.
///
/// Global secrets always decrypt using the global master key (`None` for project key
/// dir), while project secrets may use a project-local `.rgr/master.key` or fall back
/// to the global master key.
///
/// # Errors
/// Returns an error string if an existing `secrets.enc` cannot be decrypted.
pub(crate) fn load_merged_secrets(rgr_dir: &Path) -> Result<BTreeMap<String, String>, String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    load_merged_secrets_with_sources(rgr_dir, env_key.as_deref(), global_dir.as_deref())
}

fn load_merged_secrets_with_sources(
    rgr_dir: &Path,
    env_key: Option<&str>,
    global_dir: Option<&Path>,
) -> Result<BTreeMap<String, String>, String> {
    let mut merged = BTreeMap::new();
    if let Some(gdir) = global_dir
        && let Some(global_entries) =
            load_vault_entries_with_sources(gdir, env_key, None, Some(gdir))?
    {
        merged.extend(global_entries);
    }
    if let Some(project_entries) =
        load_vault_entries_with_sources(rgr_dir, env_key, Some(rgr_dir), global_dir)?
    {
        merged.extend(project_entries);
    }
    Ok(merged)
}

/// Serialize merged secrets from `secrets.enc` as JSON for the embedded Ruby VM.
///
/// # Errors
/// Returns an error string if decryption or JSON encoding fails.
pub(crate) fn load_merged_secrets_as_json(rgr_dir: &Path) -> Result<String, String> {
    let merged = load_merged_secrets(rgr_dir)?;
    serde_json::to_string(&merged).map_err(|e| format!("failed to encode secrets as JSON: {e}"))
}

/// Set or update a single secret key inside `<vault_dir>/secrets.enc`.
///
/// # Errors
/// Returns an error string if `key` is invalid, decrypting existing secrets fails,
/// or writing the updated ciphertext fails.
pub(crate) fn set_vault_key(
    vault_dir: &Path,
    project_key_dir: Option<&Path>,
    key: &str,
    value: &str,
) -> Result<PathBuf, String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    set_vault_key_with_sources(
        vault_dir,
        env_key.as_deref(),
        project_key_dir,
        global_dir.as_deref(),
        key,
        value,
    )
}

fn set_vault_key_with_sources(
    vault_dir: &Path,
    env_key: Option<&str>,
    project_key_dir: Option<&Path>,
    global_dir: Option<&Path>,
    key: &str,
    value: &str,
) -> Result<PathBuf, String> {
    validate_secret_key(key)?;
    fs::create_dir_all(vault_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", vault_dir.display()))?;

    let (resolved, _) = ensure_master_key_with_sources(env_key, project_key_dir, global_dir)?;
    let enc_path = secrets_enc_path(vault_dir);
    let current = match read_optional_file(&enc_path)? {
        Some(doc) => resolved.key.decrypt(&doc)?,
        None => SECRETS_PLAINTEXT_TEMPLATE.to_owned(),
    };

    let updated = upsert_kv_line(&current, key, value);
    let encrypted = resolved.key.encrypt(&updated)?;
    write_file_atomic(&enc_path, encrypted.as_bytes())?;
    Ok(enc_path)
}

/// Remove a secret key from `<vault_dir>/secrets.enc`.
///
/// Returns `Ok(true)` if the key existed and was removed, `Ok(false)` if not found.
///
/// # Errors
/// Returns an error string if `key` is invalid or decryption/encryption fails.
pub(crate) fn unset_vault_key(
    vault_dir: &Path,
    project_key_dir: Option<&Path>,
    key: &str,
) -> Result<bool, String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    unset_vault_key_with_sources(
        vault_dir,
        env_key.as_deref(),
        project_key_dir,
        global_dir.as_deref(),
        key,
    )
}

fn unset_vault_key_with_sources(
    vault_dir: &Path,
    env_key: Option<&str>,
    project_key_dir: Option<&Path>,
    global_dir: Option<&Path>,
    key: &str,
) -> Result<bool, String> {
    validate_secret_key(key)?;
    let enc_path = secrets_enc_path(vault_dir);
    let Some(doc) = read_optional_file(&enc_path)? else {
        return Ok(false);
    };
    let resolved =
        find_master_key_with_sources(env_key, project_key_dir, global_dir)?.ok_or_else(|| {
            format!(
                "cannot decrypt `{}`: no master key found",
                enc_path.display()
            )
        })?;
    let current = resolved.key.decrypt(&doc)?;
    let (updated, removed) = remove_kv_line(&current, key);
    if !removed {
        return Ok(false);
    }
    let encrypted = resolved.key.encrypt(&updated)?;
    write_file_atomic(&enc_path, encrypted.as_bytes())?;
    Ok(true)
}

/// Decrypt `<vault_dir>/secrets.enc` into `<vault_dir>/.secrets.unlocked` (`0600`)
/// so the user can edit it with any editor before running `rgr secrets lock`.
///
/// # Errors
/// Returns an error string if `.secrets.unlocked` already exists (without `force`),
/// or if reading/decrypting/writing fails.
pub(crate) fn unlock_vault(
    vault_dir: &Path,
    project_key_dir: Option<&Path>,
    force: bool,
) -> Result<PathBuf, String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    unlock_vault_with_sources(
        vault_dir,
        env_key.as_deref(),
        project_key_dir,
        global_dir.as_deref(),
        force,
    )
}

fn unlock_vault_with_sources(
    vault_dir: &Path,
    env_key: Option<&str>,
    project_key_dir: Option<&Path>,
    global_dir: Option<&Path>,
    force: bool,
) -> Result<PathBuf, String> {
    fs::create_dir_all(vault_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", vault_dir.display()))?;

    let unlocked_path = secrets_unlocked_path(vault_dir);
    if unlocked_path.exists() && !force {
        return Err(format!(
            "`{}` already exists; finish editing and run `rgr secrets lock` (or pass `--force` to overwrite)",
            unlocked_path.display()
        ));
    }

    let (resolved, _) = ensure_master_key_with_sources(env_key, project_key_dir, global_dir)?;
    let enc_path = secrets_enc_path(vault_dir);
    let plaintext = match read_optional_file(&enc_path)? {
        Some(doc) => resolved.key.decrypt(&doc)?,
        None => SECRETS_PLAINTEXT_TEMPLATE.to_owned(),
    };

    write_file_secret(&unlocked_path, plaintext.as_bytes())?;
    Ok(unlocked_path)
}

/// Re-encrypt `<vault_dir>/.secrets.unlocked` into `<vault_dir>/secrets.enc`,
/// then zero-overwrite and delete the plaintext file.
///
/// Returns `(enc_path, non_empty_key_count)`.
///
/// # Errors
/// Returns an error string if `.secrets.unlocked` does not exist or encryption fails.
pub(crate) fn lock_vault(
    vault_dir: &Path,
    project_key_dir: Option<&Path>,
) -> Result<(PathBuf, usize), String> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    lock_vault_with_sources(
        vault_dir,
        env_key.as_deref(),
        project_key_dir,
        global_dir.as_deref(),
    )
}

fn lock_vault_with_sources(
    vault_dir: &Path,
    env_key: Option<&str>,
    project_key_dir: Option<&Path>,
    global_dir: Option<&Path>,
) -> Result<(PathBuf, usize), String> {
    let unlocked_path = secrets_unlocked_path(vault_dir);
    let Some(plaintext) = read_optional_file(&unlocked_path)? else {
        return Err(format!(
            "`{}` not found (run `rgr secrets unlock` first)",
            unlocked_path.display()
        ));
    };

    let parsed = config::parse_dotenv_str(&plaintext);
    let (resolved, _) = ensure_master_key_with_sources(env_key, project_key_dir, global_dir)?;
    let enc_path = secrets_enc_path(vault_dir);
    let encrypted = resolved.key.encrypt(&plaintext)?;
    write_file_atomic(&enc_path, encrypted.as_bytes())?;
    shred_and_remove(&unlocked_path)?;

    Ok((enc_path, parsed.len()))
}

/// Create an initial encrypted `<rgr_dir>/secrets.enc` if missing (or when `force` is true).
///
/// When `secrets.enc` already exists and `force` is false, this does NOT generate a
/// new `master.key` (avoiding creating a mismatched key on a freshly cloned repo).
///
/// # Errors
/// Returns an error string if resolving/generating the master key or writing `secrets.enc` fails.
pub(crate) fn init_project_secrets(
    rgr_dir: &Path,
    force: bool,
) -> Result<InitSecretsOutcome, String> {
    let enc_path = secrets_enc_path(rgr_dir);
    if enc_path.exists() && !force {
        let existing_key = find_master_key(Some(rgr_dir))?.map(|r| r.source);
        return Ok(InitSecretsOutcome::Kept {
            key_source: existing_key,
        });
    }

    let (resolved, key_created) = ensure_master_key(Some(rgr_dir))?;
    let encrypted = resolved.key.encrypt(SECRETS_PLAINTEXT_TEMPLATE)?;
    write_file_atomic(&enc_path, encrypted.as_bytes())?;
    Ok(InitSecretsOutcome::Created {
        key_source: resolved.source,
        key_created,
    })
}

/// Collect `(KEY_NAME, SECRET_VALUE)` pairs to redact from `code_eval` outputs,
/// sorted by secret value length descending.
///
/// Independently loads project and global vaults plus both possible `master.key`
/// values so a failure in one vault never disables redaction for the other.
#[must_use]
pub(crate) fn collect_redaction_pairs(rgr_dir: &Path) -> Vec<(String, String)> {
    let env_key = env_master_key();
    let global_dir = config::global_config_dir();
    let mut pairs =
        collect_redaction_pairs_with_sources(rgr_dir, env_key.as_deref(), global_dir.as_deref());
    crate::oauth::append_redaction_pairs(rgr_dir, &mut pairs);
    pairs.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    pairs.dedup_by(|a, b| a.1 == b.1);
    pairs
}

fn collect_redaction_pairs_with_sources(
    rgr_dir: &Path,
    env_key: Option<&str>,
    global_dir: Option<&Path>,
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();

    if let Some(gdir) = global_dir
        && let Ok(Some(entries)) = load_vault_entries_with_sources(gdir, env_key, None, Some(gdir))
    {
        for (k, v) in entries {
            if v.len() >= MIN_REDACT_LEN {
                pairs.push((k, v));
            }
        }
    }

    if let Ok(Some(entries)) =
        load_vault_entries_with_sources(rgr_dir, env_key, Some(rgr_dir), global_dir)
    {
        for (k, v) in entries {
            if v.len() >= MIN_REDACT_LEN {
                pairs.push((k, v));
            }
        }
    }

    if let Ok(Some(resolved)) = find_master_key_with_sources(env_key, Some(rgr_dir), global_dir) {
        pairs.push(("RGR_MASTER_KEY".to_owned(), resolved.key.to_hex()));
    }
    if let Ok(Some(resolved)) = find_master_key_with_sources(env_key, None, global_dir) {
        let hex = resolved.key.to_hex();
        if !pairs.iter().any(|(_, existing)| existing == &hex) {
            pairs.push(("RGR_MASTER_KEY".to_owned(), hex));
        }
    }

    pairs.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    pairs.dedup_by(|a, b| a.1 == b.1);
    pairs
}

/// Replace any occurrence of known secret values in `text` with `[REDACTED:<KEY>]`.
#[must_use]
pub(crate) fn redact_secrets(text: &str, pairs: &[(String, String)]) -> String {
    if text.is_empty() || pairs.is_empty() {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    for (key, secret) in pairs {
        if secret.len() >= MIN_REDACT_LEN && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), &format!("[REDACTED:{key}]"));
        }
    }
    out
}

/// Enforce mruby file-open protection for `master.key` and `.secrets.unlocked`.
///
/// - `master.key`: blocked for both read and write from mruby.
/// - `.secrets.unlocked`: blocked for reading from mruby (write-only allowed).
///
/// Checks raw path, `fs::canonicalize`, `fs::read_link` (catching dangling symlinks),
/// and canonicalized parent path so symlinks cannot bypass the guard.
///
/// # Errors
/// Returns a descriptive error string when access is forbidden.
pub(crate) fn check_mruby_open(
    raw_path: &str,
    allows_read: bool,
    allows_write: bool,
) -> Result<(), String> {
    let path = Path::new(raw_path);
    let kind = classify_protected_vault_file(path);
    match kind {
        Some(ProtectedFile::MasterKey) if allows_read || allows_write => Err(format!(
            "access to `{raw_path}` is blocked in mruby; manage keys via `rgr secrets key`"
        )),
        Some(ProtectedFile::UnlockedSecrets) if allows_read => Err(format!(
            "reading `{raw_path}` is blocked in mruby; use `Rgr::Secrets.keys` or `Rgr::Secrets[key]` instead"
        )),
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtectedFile {
    MasterKey,
    UnlockedSecrets,
}

fn classify_protected_vault_file(path: &Path) -> Option<ProtectedFile> {
    if let Some(kind) = classify_filename(path) {
        return Some(kind);
    }
    if let Ok(canon) = fs::canonicalize(path)
        && let Some(kind) = classify_filename(&canon)
    {
        return Some(kind);
    }
    if let Ok(target) = fs::read_link(path) {
        if let Some(kind) = classify_filename(&target) {
            return Some(kind);
        }
        if let Ok(canon_target) = fs::canonicalize(&target)
            && let Some(kind) = classify_filename(&canon_target)
        {
            return Some(kind);
        }
    }
    if let Some(parent) = path.parent()
        && let Some(file_name) = path.file_name()
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        let resolved = canon_parent.join(file_name);
        if let Some(kind) = classify_filename(&resolved) {
            return Some(kind);
        }
    }
    None
}

fn classify_filename(path: &Path) -> Option<ProtectedFile> {
    let name = path.file_name()?.to_str()?;
    if name.eq_ignore_ascii_case(MASTER_KEY_FILE) {
        Some(ProtectedFile::MasterKey)
    } else if name.eq_ignore_ascii_case(SECRETS_UNLOCKED_FILE) {
        Some(ProtectedFile::UnlockedSecrets)
    } else {
        None
    }
}

/// Execute `rgr secrets <subcommand>` from the CLI.
///
/// # Errors
/// Returns an error string if the subcommand fails.
pub(crate) fn run_cli(cmd: SecretsCommand) -> Result<(), String> {
    let project_rgr = PathBuf::from(".rgr");
    match cmd {
        SecretsCommand::List { scope } => run_cli_list(&project_rgr, scope),
        SecretsCommand::Set { scope, key, value } => {
            let dir = resolve_scope_dir(&project_rgr, scope)?;
            let key_scope = (scope == VaultScope::Project).then_some(project_rgr.as_path());
            let val = match value {
                Some(v) => v,
                None => read_secret_value_from_stdin(&key)?,
            };
            let enc = set_vault_key(&dir, key_scope, &key, &val)?;
            println!("Saved `{key}` into `{}`.", enc.display());
            Ok(())
        }
        SecretsCommand::Unset { scope, key } => {
            let dir = resolve_scope_dir(&project_rgr, scope)?;
            let key_scope = (scope == VaultScope::Project).then_some(project_rgr.as_path());
            if unset_vault_key(&dir, key_scope, &key)? {
                println!(
                    "Removed `{key}` from `{}`.",
                    secrets_enc_path(&dir).display()
                );
            } else {
                println!(
                    "`{key}` was not present in `{}`.",
                    secrets_enc_path(&dir).display()
                );
            }
            Ok(())
        }
        SecretsCommand::Unlock { scope, force } => {
            let dir = resolve_scope_dir(&project_rgr, scope)?;
            let key_scope = (scope == VaultScope::Project).then_some(project_rgr.as_path());
            let unlocked = unlock_vault(&dir, key_scope, force)?;
            let lock_cmd = if scope == VaultScope::Global {
                "rgr secrets --global lock"
            } else {
                "rgr secrets lock"
            };
            println!("Unlocked secrets for editing:");
            println!("  File: {}", unlocked.display());
            println!();
            println!("Edit this file in your editor, then re-encrypt and delete plaintext with:");
            println!("  {lock_cmd}");
            Ok(())
        }
        SecretsCommand::Lock { scope } => {
            let dir = resolve_scope_dir(&project_rgr, scope)?;
            let key_scope = (scope == VaultScope::Project).then_some(project_rgr.as_path());
            let (enc, count) = lock_vault(&dir, key_scope)?;
            println!(
                "Locked {count} secret key(s) into `{}` and removed `{}`.",
                enc.display(),
                secrets_unlocked_path(&dir).display()
            );
            Ok(())
        }
        SecretsCommand::Key => {
            let (resolved, created) = ensure_master_key(Some(&project_rgr))?;
            if created {
                println!("Generated new master key at {}.", resolved.source);
            } else {
                println!("Active master key source: {}", resolved.source);
            }
            println!(
                "Distribute `master.key` (or set `RGR_MASTER_KEY`) to decrypt `secrets.enc` on other machines."
            );
            Ok(())
        }
    }
}

fn run_cli_list(project_rgr: &Path, scope: Option<VaultScope>) -> Result<(), String> {
    let mut rows: Vec<(String, &'static str)> = Vec::new();
    let include_global = scope.is_none() || scope == Some(VaultScope::Global);
    let include_project = scope.is_none() || scope == Some(VaultScope::Project);

    if include_global
        && let Some(global_dir) = config::global_config_dir()
        && let Some(entries) = load_vault_entries(&global_dir, None)?
    {
        for key in entries.into_keys() {
            rows.push((key, "global"));
        }
    }
    if include_project && let Some(entries) = load_vault_entries(project_rgr, Some(project_rgr))? {
        for key in entries.into_keys() {
            if let Some(existing) = rows.iter_mut().find(|(k, _)| k == &key) {
                existing.1 = "project (overrides global)";
            } else {
                rows.push((key, "project"));
            }
        }
    }

    rows.sort_by(|a, b| a.0.cmp(&b.0));
    if rows.is_empty() {
        println!("No secrets configured yet.");
        println!("  Set globally: rgr secrets --global set DEEPSEEK_API_KEY <value>");
        println!("  Or edit file: rgr secrets unlock");
    } else {
        for (key, origin) in rows {
            println!("  {key:<28} [{origin}]");
        }
    }
    Ok(())
}

fn resolve_scope_dir(project_rgr: &Path, scope: VaultScope) -> Result<PathBuf, String> {
    match scope {
        VaultScope::Project => Ok(project_rgr.to_path_buf()),
        VaultScope::Global => config::global_config_dir().ok_or_else(|| {
            "cannot determine global config directory; set `RGR_CONFIG_DIR` or `HOME`".to_owned()
        }),
    }
}

fn read_secret_value_from_stdin(key: &str) -> Result<String, String> {
    if io::IsTerminal::is_terminal(&io::stdin()) {
        eprint!("Enter value for `{key}`: ");
        let _ = io::stderr().flush();
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|e| format!("failed to read value from stdin: {e}"))?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    } else {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed to read value from stdin: {e}"))?;
        Ok(buf.trim_end_matches(['\r', '\n']).to_owned())
    }
}

fn validate_secret_key(key: &str) -> Result<(), String> {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return Err("secret key name cannot be empty".to_owned());
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(format!(
            "invalid secret key `{key}` (must match `[A-Za-z_][A-Za-z0-9_]*`)"
        ));
    }
    Ok(())
}

fn is_kv_line_for_key(raw: &str, key: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.starts_with('#') {
        return false;
    }
    let stripped = trimmed.strip_prefix("export ").map_or(trimmed, str::trim);
    stripped
        .split_once('=')
        .is_some_and(|(k, _)| k.trim() == key)
}

fn format_kv_line(key: &str, value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '#' | '"' | '\'' | '\\'));
    if !needs_quotes {
        return format!("{key}={value}");
    }
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    format!("{key}={escaped}")
}

fn upsert_kv_line(content: &str, key: &str, value: &str) -> String {
    let new_line = format_kv_line(key, value);
    let mut out_lines: Vec<String> = Vec::new();
    let mut replaced = false;

    for raw in content.lines() {
        if is_kv_line_for_key(raw, key) {
            if !replaced {
                out_lines.push(new_line.clone());
                replaced = true;
            }
            continue;
        }
        out_lines.push(raw.to_owned());
    }

    if !replaced {
        out_lines.push(new_line);
    }

    let mut joined = out_lines.join("\n");
    joined.push('\n');
    joined
}

fn remove_kv_line(content: &str, key: &str) -> (String, bool) {
    let mut out_lines: Vec<String> = Vec::new();
    let mut removed = false;

    for raw in content.lines() {
        if is_kv_line_for_key(raw, key) {
            removed = true;
            continue;
        }
        out_lines.push(raw.to_owned());
    }

    let mut joined = out_lines.join("\n");
    if !joined.is_empty() {
        joined.push('\n');
    }
    (joined, removed)
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn read_optional_file(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("failed to read `{}`: {e}", path.display())),
    }
}

fn create_dir_private(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("failed to create `{}`: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub(crate) fn write_file_secret(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("failed to open `{}`: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    file.write_all(bytes)
        .map_err(|e| format!("failed to write `{}`: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("failed to sync `{}`: {e}", path.display()))?;
    Ok(())
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secrets.enc");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)
        .map_err(|e| format!("failed to write `{}`: {e}", tmp_path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("failed to write `{}`: {e}", tmp_path.display()))?;
    file.sync_all()
        .map_err(|e| format!("failed to sync `{}`: {e}", tmp_path.display()))?;
    drop(file);

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!(
            "failed to replace `{}` with `{}`: {e}",
            path.display(),
            tmp_path.display()
        )
    })
}

fn shred_and_remove(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::metadata(path) {
        let len = usize::try_from(meta.len()).unwrap_or(0);
        if len > 0
            && let Ok(mut f) = OpenOptions::new().write(true).open(path)
        {
            let zeros = vec![0u8; len.min(64 * 1024)];
            let mut remaining = len;
            while remaining > 0 {
                let chunk = remaining.min(zeros.len());
                if f.write_all(&zeros[..chunk]).is_err() {
                    break;
                }
                remaining -= chunk;
            }
            let _ = f.sync_all();
        }
    }
    fs::remove_file(path).map_err(|e| format!("failed to delete `{}`: {e}", path.display()))
}

/// Rust host module mounting `Rgr::Secrets` and the `IO.sysopen` guard for
/// `master.key` / `.secrets.unlocked` onto both the main Agent VM and Sandbox VMs.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SecretsModule;

unsafe extern "C" fn native_load_secrets_json(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let Some(rgr_dir) = call_args.first().and_then(|v| v.to_string_lossy()) else {
            return ctx.str("{}").into_raw();
        };
        load_merged_secrets_as_json(Path::new(&rgr_dir))
    };
    match res {
        Ok(json) => ctx.str(&json).into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

unsafe extern "C" fn native_set_secret(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let rgr_dir = call_args.first().and_then(|v| v.to_string_lossy());
        let key = call_args.get(1).and_then(|v| v.to_string_lossy());
        let val = call_args.get(2).and_then(|v| v.to_string_lossy());
        match (rgr_dir, key, val) {
            (Some(dir), Some(k), Some(v)) => {
                let p = Path::new(&dir);
                set_vault_key(p, Some(p), &k, &v).map(|_| ())
            }
            _ => Err("Rgr::Secrets.set expects (rgr_dir, key, value)".to_owned()),
        }
    };
    match res {
        Ok(()) => Value::bool(true).into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

unsafe extern "C" fn native_unset_secret(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let rgr_dir = call_args.first().and_then(|v| v.to_string_lossy());
        let key = call_args.get(1).and_then(|v| v.to_string_lossy());
        match (rgr_dir, key) {
            (Some(dir), Some(k)) => {
                let p = Path::new(&dir);
                unset_vault_key(p, Some(p), &k)
            }
            _ => Err("Rgr::Secrets.unset expects (rgr_dir, key)".to_owned()),
        }
    };
    match res {
        Ok(removed) => Value::bool(removed).into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

unsafe extern "C" fn native_check_open(
    mrb: *mut sys::mrb_state,
    _self_val: sys::mrb_value,
) -> sys::mrb_value {
    // SAFETY: `mrb` is the active interpreter invoking this C callback.
    let ctx = unsafe { Context::from_raw(mrb) };
    let res = {
        let call_args = ctx.args();
        let Some(path) = call_args.first().and_then(|v| v.to_string_lossy()) else {
            return Value::nil().into_raw();
        };
        let allows_read = call_args.get(1).is_none_or(|v| v.is_truthy());
        let allows_write = call_args.get(2).is_some_and(|v| v.is_truthy());
        check_mruby_open(&path, allows_read, allows_write)
    };
    match res {
        Ok(()) => Value::nil().into_raw(),
        Err(err) => ctx.raise_runtime_owned(err),
    }
}

impl HostModule for SecretsModule {
    fn mount(&self, ctx: Context) -> Result<(), RuntimeError> {
        let rgr = ctx.define_module(c"Rgr");
        let secrets_mod = rgr.define_module(c"Secrets");
        secrets_mod.define_module_function(c"_load_json", native_load_secrets_json, args::req(1));
        secrets_mod.define_module_function(c"_set", native_set_secret, args::req(3));
        secrets_mod.define_module_function(c"_unset", native_unset_secret, args::req(2));
        secrets_mod.define_module_function(c"_check_open", native_check_open, args::req(3));

        ctx.eval_named(SECRETS_RB_SOURCE.as_bytes(), c"<rgr-secrets>/secrets.rb")?;
        register_doc(ctx, "secrets", SECRETS_RBS)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(prefix: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn master_key_encrypt_decrypt_roundtrip_and_tamper_detection() {
        let key = MasterKey::generate().expect("generate key");
        let parsed = MasterKey::from_hex(&key.to_hex()).expect("hex roundtrip");
        assert_eq!(key, parsed);
        assert!(format!("{key:?}").contains("REDACTED"));

        let plaintext = "DEEPSEEK_API_KEY=sk-secret-123456\nCUSTOM=\"hello world\"\n";
        let encrypted = key.encrypt(plaintext).expect("encrypt");
        assert!(!encrypted.contains("sk-secret-123456"));
        assert!(encrypted.contains(WIRE_PREFIX));

        let decrypted = parsed.decrypt(&encrypted).expect("decrypt");
        assert_eq!(decrypted, plaintext);

        // Wrong key must fail authentication.
        let wrong_key = MasterKey::generate().expect("generate wrong key");
        assert!(wrong_key.decrypt(&encrypted).is_err());

        // Tampering with ciphertext must fail authentication.
        let mut tampered = encrypted.clone();
        let last_idx = tampered.trim_end().len() - 1;
        let replacement = if tampered.as_bytes()[last_idx] == b'A' {
            "B"
        } else {
            "A"
        };
        tampered.replace_range(last_idx..=last_idx, replacement);
        assert!(key.decrypt(&tampered).is_err());
    }

    #[test]
    fn unlock_edit_lock_and_shred_roundtrip() {
        let root = tmp_dir("rgr_secrets_lock");
        let rgr_dir = root.join(".rgr");
        fs::create_dir_all(&rgr_dir).expect("create .rgr");

        // Hermetic project master.key (bypasses host RGR_MASTER_KEY and HOME).
        let key = MasterKey::generate().expect("generate key");
        write_file_secret(
            &master_key_path(&rgr_dir),
            format!("{}\n", key.to_hex()).as_bytes(),
        )
        .expect("write master.key");

        let enc = set_vault_key_with_sources(
            &rgr_dir,
            None,
            Some(&rgr_dir),
            None,
            "DEEPSEEK_API_KEY",
            "sk-initial-999",
        )
        .expect("set key");
        assert!(
            !fs::read_to_string(&enc)
                .expect("read enc")
                .contains("sk-initial-999")
        );

        let unlocked =
            unlock_vault_with_sources(&rgr_dir, None, Some(&rgr_dir), None, false).expect("unlock");
        assert!(unlocked.exists());
        assert!(
            unlock_vault_with_sources(&rgr_dir, None, Some(&rgr_dir), None, false).is_err(),
            "second unlock without --force must fail"
        );

        let mut text = fs::read_to_string(&unlocked).expect("read unlocked");
        text.push_str("TUSHARE_TOKEN=ts-token-abcdef\n");
        fs::write(&unlocked, text).expect("edit unlocked");

        let (_enc_path, count) =
            lock_vault_with_sources(&rgr_dir, None, Some(&rgr_dir), None).expect("lock");
        assert_eq!(count, 2);
        assert!(!unlocked.exists(), "unlocked file must be deleted on lock");

        let entries = load_vault_entries_with_sources(&rgr_dir, None, Some(&rgr_dir), None)
            .expect("load entries")
            .expect("entries present");
        assert_eq!(
            entries.get("DEEPSEEK_API_KEY").map(String::as_str),
            Some("sk-initial-999")
        );
        assert_eq!(
            entries.get("TUSHARE_TOKEN").map(String::as_str),
            Some("ts-token-abcdef")
        );

        assert!(
            unset_vault_key_with_sources(&rgr_dir, None, Some(&rgr_dir), None, "TUSHARE_TOKEN")
                .expect("unset")
        );
        let entries_after = load_vault_entries_with_sources(&rgr_dir, None, Some(&rgr_dir), None)
            .expect("load after unset")
            .expect("entries present");
        assert!(!entries_after.contains_key("TUSHARE_TOKEN"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn distinct_global_and_project_master_keys_merge_and_redact_independently() {
        let root = tmp_dir("rgr_secrets_dual_keys");
        let global_dir = root.join("global");
        let project_rgr = root.join("proj/.rgr");
        fs::create_dir_all(&global_dir).expect("create global dir");
        fs::create_dir_all(&project_rgr).expect("create project dir");

        let global_key = MasterKey::generate().expect("gen global key");
        let project_key = MasterKey::generate().expect("gen project key");
        let global_hex = global_key.to_hex();
        let project_hex = project_key.to_hex();
        write_file_secret(
            &master_key_path(&global_dir),
            format!("{global_hex}\n").as_bytes(),
        )
        .expect("write global master.key");
        write_file_secret(
            &master_key_path(&project_rgr),
            format!("{project_hex}\n").as_bytes(),
        )
        .expect("write project master.key");

        set_vault_key_with_sources(
            &global_dir,
            None,
            None,
            Some(&global_dir),
            "GLOBAL_ONLY",
            "global-secret-1111",
        )
        .expect("set global secret");
        set_vault_key_with_sources(
            &project_rgr,
            None,
            Some(&project_rgr),
            Some(&global_dir),
            "PROJECT_ONLY",
            "project-secret-2222",
        )
        .expect("set project secret");

        let merged = load_merged_secrets_with_sources(&project_rgr, None, Some(&global_dir))
            .expect("merge distinct key vaults");
        assert_eq!(
            merged.get("GLOBAL_ONLY").map(String::as_str),
            Some("global-secret-1111")
        );
        assert_eq!(
            merged.get("PROJECT_ONLY").map(String::as_str),
            Some("project-secret-2222")
        );

        let pairs = collect_redaction_pairs_with_sources(&project_rgr, None, Some(&global_dir));
        let redacted = redact_secrets(
            &format!("g={global_hex} p={project_hex} v1=global-secret-1111 v2=project-secret-2222"),
            &pairs,
        );
        assert!(!redacted.contains(&global_hex));
        assert!(!redacted.contains(&project_hex));
        assert!(!redacted.contains("global-secret-1111"));
        assert!(!redacted.contains("project-secret-2222"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn check_mruby_open_blocks_master_key_and_unlocked_reads_but_allows_dotenv() {
        assert!(check_mruby_open(".rgr/master.key", true, false).is_err());
        assert!(check_mruby_open(".rgr/master.key", false, true).is_err());
        assert!(check_mruby_open(".rgr/.secrets.unlocked", true, false).is_err());
        assert!(check_mruby_open(".rgr/.secrets.unlocked", false, true).is_ok());
        // Normal `.env` and `config.toml` remain accessible.
        assert!(check_mruby_open(".env", true, false).is_ok());
        assert!(check_mruby_open(".rgr/config.toml", true, false).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn check_mruby_open_blocks_dangling_symlink_to_master_key() {
        use std::os::unix::fs::symlink;
        let root = tmp_dir("rgr_secrets_dangling_link");
        let link_path = root.join("harmless.txt");
        symlink(root.join("nonexistent/master.key"), &link_path).expect("create dangling symlink");
        assert!(
            check_mruby_open(link_path.to_str().expect("utf8"), true, false).is_err(),
            "dangling symlink to master.key must be blocked"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn redact_secrets_replaces_longest_first() {
        let pairs = vec![
            ("LONG_KEY".to_owned(), "sk-super-secret-value".to_owned()),
            ("SHORT_KEY".to_owned(), "sk-super".to_owned()),
        ];
        let redacted = redact_secrets("leaked: sk-super-secret-value and sk-super!", &pairs);
        assert_eq!(
            redacted,
            "leaked: [REDACTED:LONG_KEY] and [REDACTED:SHORT_KEY]!"
        );
    }
}
