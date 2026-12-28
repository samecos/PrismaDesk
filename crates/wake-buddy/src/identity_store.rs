//! Protected on-disk persistence for a device's X25519 signaling identity.
//!
//! `prismadesk-serverd` pins each `device_id` to the X25519 public key that registered it, so
//! regenerating the key on every start makes a restarted host, wake-buddy, client handle or wake
//! request collide with its own offline identity pin. This module stores one identity per
//! `(kind, device_id)` as a small JSON record:
//!
//! * Windows: the 32-byte secret is encrypted with machine-scoped DPAPI
//!   (`CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN`) and stored as
//!   `dpapi:v1:<hex>`, matching the desktop client `client.json` convention so a LocalSystem
//!   service can decrypt the same record.
//! * Other platforms: the hex secret is stored as `file:v1:<hex>` in an owner-only file
//!   (`0600`, directory `0700`).
//!
//! Legacy plaintext records (a 64-character hex `identity` value or a raw hex file) are read
//! unchanged and upgraded in place. A corrupt, mismatched or unreadable record fails closed and
//! is never overwritten implicitly; [`rotate`] replaces it only when the caller passes explicit
//! user confirmation. Secret bytes, hex strings and ciphertext never appear in errors or logs.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use prismadesk_net::DeviceIdentity;
use serde::{Deserialize, Serialize};

/// Environment variable overriding the default identity directory for every PrismaDesk role.
pub const IDENTITY_DIR_ENV: &str = "PRISMADESK_IDENTITY_DIR";

/// Current on-disk record version.
const RECORD_VERSION: u32 = 1;

/// Maximum size of an identity record read from disk; larger files are treated as corrupt.
const MAX_RECORD_BYTES: u64 = 4096;

/// Prefix marking a Windows DPAPI-protected secret in an identity record.
#[cfg(windows)]
const DPAPI_PREFIX: &str = "dpapi:v1:";

/// Prefix marking a secret protected by owner-only file permissions on non-Windows targets.
#[cfg(not(windows))]
const FILE_PREFIX: &str = "file:v1:";

/// Serializes store operations within this process (threads racing on the same record).
static STORE_LOCK: Mutex<()> = Mutex::new(());

/// Monotonic suffix keeping temporary file names unique within this process.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors returned by the identity store.
///
/// Messages identify the failure category and path or field, never secret bytes, plaintext hex or
/// DPAPI ciphertext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityStoreError {
    /// Filesystem or protection failure while reading, encrypting or writing a record.
    Io(String),
    /// The existing record is malformed, truncated or cannot be decrypted.
    Corrupted(String),
    /// The record belongs to a different device id than the requested one.
    DeviceMismatch {
        /// Device id requested by the caller.
        expected: String,
        /// Device id stored in the existing record.
        found: String,
    },
    /// The record belongs to a different identity kind (host, wake-buddy, client).
    KindMismatch {
        /// Identity kind requested by the caller.
        expected: String,
        /// Identity kind stored in the existing record.
        found: String,
    },
    /// The record was written by a newer or unknown format version.
    UnsupportedVersion(u32),
    /// Explicit user confirmation is required before replacing an identity.
    ConfirmationRequired,
}

impl fmt::Display for IdentityStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(message) => write!(f, "identity store I/O error: {message}"),
            Self::Corrupted(message) => write!(f, "identity record is corrupted: {message}"),
            Self::DeviceMismatch { expected, .. } => write!(
                f,
                "identity record belongs to a different device id (expected '{expected}')"
            ),
            Self::KindMismatch { expected, .. } => write!(
                f,
                "identity record belongs to a different identity kind (expected '{expected}')"
            ),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported identity record version {version}")
            }
            Self::ConfirmationRequired => {
                write!(f, "identity rotation requires explicit user confirmation")
            }
        }
    }
}

impl std::error::Error for IdentityStoreError {}

/// On-disk identity record. The secret field carries a protected token, or legacy plaintext hex.
#[derive(Serialize, Deserialize)]
struct IdentityRecord {
    /// Record format version.
    version: u32,
    /// Role namespace (for example `host`, `wake-buddy` or `client`).
    kind: String,
    /// Signaling device id this identity belongs to.
    device_id: String,
    /// Protected secret token (or legacy plaintext 64-character hex).
    identity: String,
}

/// Decoded secret value plus whether it came from a legacy plaintext record.
enum DecodedSecret {
    /// Record already used the platform's protected representation.
    Protected([u8; 32]),
    /// Record held legacy plaintext hex and should be rewritten protected.
    LegacyPlaintext([u8; 32]),
}

/// Returns the default identity directory.
///
/// `PRISMADESK_IDENTITY_DIR` wins when set and non-empty. Otherwise the per-user application data
/// directory is used (`%APPDATA%\PrismaDesk\identity` on Windows,
/// `$XDG_DATA_HOME/prismadesk/identity` or `$HOME/.local/share/prismadesk/identity` on Unix),
/// falling back to a directory under the system temp directory when no home is available.
pub fn default_identity_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(IDENTITY_DIR_ENV).filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("APPDATA").filter(|value| !value.is_empty()) {
            return PathBuf::from(base).join("PrismaDesk").join("identity");
        }
        if let Some(base) = std::env::var_os("PROGRAMDATA").filter(|value| !value.is_empty()) {
            return PathBuf::from(base).join("PrismaDesk").join("identity");
        }
    }
    #[cfg(unix)]
    {
        if let Some(base) = std::env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(base).join("prismadesk").join("identity");
        }
        if let Some(base) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(base)
                .join(".local")
                .join("share")
                .join("prismadesk")
                .join("identity");
        }
    }
    std::env::temp_dir().join("prismadesk-identity")
}

/// Returns the store file for `(kind, device_id)` inside `dir` without creating anything.
///
/// The filename combines a sanitized prefix with an FNV-1a hash of the full identity key, so
/// distinct ids never collide and ids containing path separators cannot escape `dir`.
pub fn identity_path(dir: &Path, kind: &str, device_id: &str) -> PathBuf {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in kind
        .as_bytes()
        .iter()
        .chain(std::iter::once(&0u8))
        .chain(device_id.as_bytes().iter())
    {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut prefix = String::new();
    for ch in format!("{kind}-{device_id}").chars() {
        if prefix.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            prefix.push(ch);
        } else {
            prefix.push('_');
        }
    }
    if prefix.is_empty() {
        prefix.push_str("identity");
    }
    dir.join(format!("{prefix}-{hash:016x}.json"))
}

/// Loads the persisted identity for `(kind, device_id)` without creating a record.
///
/// Returns `Ok(None)` when no record exists yet.
///
/// # Errors
///
/// Returns an error when an existing record cannot be read, is malformed, cannot be decrypted or
/// belongs to a different device id or kind. The existing file is left untouched.
pub fn load(
    dir: &Path,
    kind: &str,
    device_id: &str,
) -> Result<Option<DeviceIdentity>, IdentityStoreError> {
    let _guard = lock_store();
    let path = identity_path(dir, kind, device_id);
    read_identity(dir, &path, kind, device_id)
}

/// Loads the persisted identity for `(kind, device_id)`, creating and storing a fresh one when
/// no record exists yet.
///
/// A missing record (including the first run after an upgrade) creates a protected identity. A
/// legacy plaintext record is read and upgraded in place. A corrupt, mismatched or unreadable
/// existing record returns an error and is never overwritten implicitly.
///
/// # Errors
///
/// Returns an error when an existing record is unreadable/corrupt/mismatched, when protection
/// fails, or when the record cannot be written. Errors never contain secret material.
pub fn load_or_create(
    dir: &Path,
    kind: &str,
    device_id: &str,
) -> Result<DeviceIdentity, IdentityStoreError> {
    let _guard = lock_store();
    let path = identity_path(dir, kind, device_id);
    if let Some(identity) = read_identity(dir, &path, kind, device_id)? {
        return Ok(identity);
    }
    let identity = DeviceIdentity::generate();
    let bytes = encode_record(kind, device_id, &identity)?;
    write_record(dir, &path, &bytes, true)?;
    // Always adopt the published identity, including when a concurrent creator won the race.
    read_identity(dir, &path, kind, device_id)?.ok_or_else(|| {
        IdentityStoreError::Corrupted("identity record vanished during creation".to_string())
    })
}

/// Replaces the stored identity for `(kind, device_id)` with a freshly generated one.
///
/// `confirmed` must be `true`; callers set it only after explicit user confirmation (for
/// example the host / wake-buddy `--rotate-identity` CLI flag or a confirmed recovery action).
/// Without confirmation this returns [`IdentityStoreError::ConfirmationRequired`] and leaves the
/// store untouched. With confirmation it overwrites any existing or corrupted record atomically.
///
/// Server-side pin validation is intentionally unchanged: a rotated key still has to be released
/// by the operator (`PeerRegistry::release_device_pin`) when an unexpired pin exists.
///
/// # Errors
///
/// Returns [`IdentityStoreError::ConfirmationRequired`] when `confirmed` is false, or an I/O or
/// protection error when the new record cannot be written.
pub fn rotate(
    dir: &Path,
    kind: &str,
    device_id: &str,
    confirmed: bool,
) -> Result<DeviceIdentity, IdentityStoreError> {
    if !confirmed {
        return Err(IdentityStoreError::ConfirmationRequired);
    }
    let _guard = lock_store();
    let path = identity_path(dir, kind, device_id);
    let identity = DeviceIdentity::generate();
    let bytes = encode_record(kind, device_id, &identity)?;
    write_record(dir, &path, &bytes, false)?;
    Ok(identity)
}

/// Locks the process-wide store mutex, recovering from a poisoned lock.
fn lock_store() -> std::sync::MutexGuard<'static, ()> {
    STORE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Builds a filesystem error that never includes record contents.
fn io_err(action: &str, path: &Path, err: io::Error) -> IdentityStoreError {
    IdentityStoreError::Io(format!("{action} {}: {err}", path.display()))
}

/// Reads, validates and decodes an existing record.
fn read_identity(
    dir: &Path,
    path: &Path,
    kind: &str,
    device_id: &str,
) -> Result<Option<DeviceIdentity>, IdentityStoreError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err("read", path, err)),
    };
    if !metadata.is_file() {
        return Err(IdentityStoreError::Corrupted(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_RECORD_BYTES {
        return Err(IdentityStoreError::Corrupted(format!(
            "{} is too large to be an identity record",
            path.display()
        )));
    }
    let raw = fs::read_to_string(path).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidData {
            IdentityStoreError::Corrupted(format!("{} is not valid UTF-8", path.display()))
        } else {
            io_err("read", path, err)
        }
    })?;
    let record = match serde_json::from_str::<IdentityRecord>(&raw) {
        Ok(record) => record,
        Err(_) => {
            // Legacy format: a bare 64-character hex secret with no JSON envelope.
            if let Some(secret) = decode_plain_secret_hex(raw.trim()) {
                let identity = DeviceIdentity::from_secret_bytes(secret);
                upgrade_record(dir, path, kind, device_id, &identity);
                return Ok(Some(identity));
            }
            return Err(IdentityStoreError::Corrupted(format!(
                "{} is not a valid identity record",
                path.display()
            )));
        }
    };
    if record.version != RECORD_VERSION {
        return Err(IdentityStoreError::UnsupportedVersion(record.version));
    }
    if record.kind != kind {
        return Err(IdentityStoreError::KindMismatch {
            expected: kind.to_string(),
            found: record.kind,
        });
    }
    if record.device_id != device_id {
        return Err(IdentityStoreError::DeviceMismatch {
            expected: device_id.to_string(),
            found: record.device_id,
        });
    }
    match decode_secret(&record.identity)? {
        DecodedSecret::Protected(secret) => {
            let identity = DeviceIdentity::from_secret_bytes(secret);
            tighten_file_permissions(path);
            Ok(Some(identity))
        }
        DecodedSecret::LegacyPlaintext(secret) => {
            let identity = DeviceIdentity::from_secret_bytes(secret);
            upgrade_record(dir, path, kind, device_id, &identity);
            Ok(Some(identity))
        }
    }
}

/// Rewrites a legacy plaintext record using the platform's protected representation.
fn upgrade_record(dir: &Path, path: &Path, kind: &str, device_id: &str, identity: &DeviceIdentity) {
    let result = encode_record(kind, device_id, identity)
        .and_then(|bytes| write_record(dir, path, &bytes, false));
    match result {
        Ok(()) => tracing::info!(
            kind,
            device_id,
            "upgraded legacy identity record protection"
        ),
        Err(err) => tracing::warn!(
            kind,
            device_id,
            error = %err,
            "failed to upgrade legacy identity record protection"
        ),
    }
}

/// Encodes a fresh record with the platform-protected secret token.
fn encode_record(
    kind: &str,
    device_id: &str,
    identity: &DeviceIdentity,
) -> Result<Vec<u8>, IdentityStoreError> {
    let secret = identity.secret_bytes();
    let protected = encode_secret(&secret)?;
    let record = IdentityRecord {
        version: RECORD_VERSION,
        kind: kind.to_string(),
        device_id: device_id.to_string(),
        identity: protected,
    };
    serde_json::to_vec_pretty(&record)
        .map_err(|_| IdentityStoreError::Io("serialize identity record".to_string()))
}

/// Protects a 32-byte secret for storage.
fn encode_secret(secret: &[u8; 32]) -> Result<String, IdentityStoreError> {
    #[cfg(windows)]
    {
        let cipher = platform::dpapi_protect(secret)
            .map_err(|err| IdentityStoreError::Io(format!("protect identity secret: {err}")))?;
        Ok(format!("{DPAPI_PREFIX}{}", hex_encode(&cipher)))
    }
    #[cfg(not(windows))]
    {
        Ok(format!("{FILE_PREFIX}{}", hex_encode(secret)))
    }
}

/// Decodes a stored secret token or legacy plaintext hex.
fn decode_secret(value: &str) -> Result<DecodedSecret, IdentityStoreError> {
    #[cfg(windows)]
    {
        if let Some(payload) = value.strip_prefix(DPAPI_PREFIX) {
            if payload.is_empty() {
                return Err(IdentityStoreError::Corrupted(
                    "protected identity has an empty payload".to_string(),
                ));
            }
            let cipher = decode_hex(payload).ok_or_else(|| {
                IdentityStoreError::Corrupted(
                    "protected identity payload is not valid hexadecimal".to_string(),
                )
            })?;
            let plain = platform::dpapi_unprotect(&cipher).map_err(|err| {
                IdentityStoreError::Corrupted(format!(
                    "protected identity cannot be decrypted: {err}"
                ))
            })?;
            let secret: [u8; 32] = plain.as_slice().try_into().map_err(|_| {
                IdentityStoreError::Corrupted(
                    "protected identity has an invalid length".to_string(),
                )
            })?;
            Ok(DecodedSecret::Protected(secret))
        } else {
            decode_legacy_plaintext(value)
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(payload) = value.strip_prefix(FILE_PREFIX) {
            let secret = decode_plain_secret_hex(payload).ok_or_else(|| {
                IdentityStoreError::Corrupted(
                    "stored identity is not a valid 64-character hex secret".to_string(),
                )
            })?;
            Ok(DecodedSecret::Protected(secret))
        } else if value.starts_with("dpapi:v1:") {
            Err(IdentityStoreError::Corrupted(
                "DPAPI-protected identity cannot be read on this platform".to_string(),
            ))
        } else {
            decode_legacy_plaintext(value)
        }
    }
}

/// Decodes a legacy plaintext 64-character hex secret.
fn decode_legacy_plaintext(value: &str) -> Result<DecodedSecret, IdentityStoreError> {
    decode_plain_secret_hex(value.trim())
        .map(DecodedSecret::LegacyPlaintext)
        .ok_or_else(|| {
            IdentityStoreError::Corrupted("identity secret has an unrecognized format".to_string())
        })
}

/// Encodes bytes as lowercase hexadecimal.
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decodes an even-length, strictly ASCII hexadecimal string.
fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if value.is_empty() || value.len() % 2 != 0 || !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        out.push((hex_nibble(chunk[0])? << 4) | hex_nibble(chunk[1])?);
    }
    Some(out)
}

/// Decodes exactly 64 hexadecimal characters into a 32-byte secret.
fn decode_plain_secret_hex(value: &str) -> Option<[u8; 32]> {
    if value.len() != 64 {
        return None;
    }
    let bytes = decode_hex(value)?;
    bytes.as_slice().try_into().ok()
}

/// Maps one ASCII hex digit to its value, rejecting all other bytes.
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Creates the identity directory (owner-only on Unix).
fn ensure_private_dir(dir: &Path) -> Result<(), IdentityStoreError> {
    fs::create_dir_all(dir).map_err(|err| io_err("create identity directory", dir, err))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Tightens an existing record file to owner-only permissions on Unix.
fn tighten_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Writes `bytes` to a private temporary file in `dir`.
fn write_temp(dir: &Path, path: &Path, bytes: &[u8]) -> Result<PathBuf, IdentityStoreError> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("identity.json");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = dir.join(format!(
        ".{file_name}.tmp-{}-{nanos}-{seq}",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&tmp)
        .map_err(|err| io_err("create temporary identity file in", dir, err))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp);
        return Err(io_err("write temporary identity file", &tmp, err));
    }
    Ok(tmp)
}

/// Publishes only a fully written, synced file from the destination directory. A competing
/// creator is not an error: load_or_create reads back the winner after publication.
fn write_record(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    create_only: bool,
) -> Result<(), IdentityStoreError> {
    ensure_private_dir(dir)?;
    let tmp = write_temp(dir, path, bytes)?;
    let result = publish_file(&tmp, path, create_only);
    let _ = fs::remove_file(&tmp);
    result.map_err(|err| io_err("publish", path, err))
}

/// MoveFileExW without REPLACE_EXISTING provides atomic no-clobber even without hard links.
#[cfg(windows)]
fn publish_file(tmp: &Path, dest: &Path, create_only: bool) -> io::Result<()> {
    match platform::move_file(tmp, dest, !create_only) {
        Err(err) if create_only && err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Serialize the existence check and same-directory rename across cooperating processes.
/// Keep the empty lock file: unlinking it would let two writers lock different inodes. If the
/// filesystem cannot lock or rename, fail closed rather than exposing a partial identity.
#[cfg(not(windows))]
fn publish_file(tmp: &Path, dest: &Path, create_only: bool) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(dest.with_extension("lock"))?;
    lock.lock()?;
    if create_only {
        match fs::symlink_metadata(dest) {
            Ok(_) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    fs::rename(tmp, dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f02_concurrent_first_publications_adopt_one_complete_record() {
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-publish-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = identity_path(&dir, "host", "publish-test");
        let barrier = std::sync::Barrier::new(2);
        // Bypass STORE_LOCK to exercise the same race as two independent processes.
        let create = || {
            let identity = DeviceIdentity::generate();
            let bytes = encode_record("host", "publish-test", &identity).expect("encode");
            barrier.wait();
            write_record(&dir, &path, &bytes, true).expect("atomic publication");
            read_identity(&dir, &path, "host", "publish-test")
                .expect("read complete record")
                .expect("published record")
                .public_bytes()
        };
        std::thread::scope(|scope| {
            let other = scope.spawn(create);
            assert!(create() == other.join().expect("other creator"));
        });
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn f02_errors_never_leak_secret_or_ciphertext_material() {
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-noleak-buddy-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sentinel_secret = "deadbeefcafebabe0123456789abcdef00112233445566778899aabbccddeeff";
        let sentinel_cipher = "dpapi:SENTINEL_CIPHERTEXT_TOKEN_DO_NOT_LOG";
        let path = identity_path(&dir, "wake-buddy", "secret-check");
        fs::create_dir_all(&dir).expect("create temp dir");

        for (label, raw) in [
            (
                "malformed_json_with_secret",
                format!("{{\"version\":1,\"identity\":\"{sentinel_secret}\""),
            ),
            (
                "bad_dpapi_token",
                format!(
                    "{{\"version\":1,\"kind\":\"wake-buddy\",\"device_id\":\"secret-check\",\"identity\":\"{sentinel_cipher}\"}}"
                ),
            ),
            (
                "wrong_device_with_secret",
                format!(
                    "{{\"version\":1,\"kind\":\"wake-buddy\",\"device_id\":\"other-node\",\"identity\":\"{sentinel_secret}\"}}"
                ),
            ),
        ] {
            fs::write(&path, raw.as_bytes()).expect("write fixture");
            let err = load_or_create(&dir, "wake-buddy", "secret-check")
                .err()
                .unwrap_or_else(|| panic!("{label}: expected error"));
            let display = format!("{err}");
            let debug = format!("{err:?}");
            for rendered in [&display, &debug] {
                assert!(
                    !rendered.contains(sentinel_secret),
                    "{label}: rendered error leaked plaintext secret"
                );
                assert!(
                    !rendered.contains(sentinel_cipher),
                    "{label}: rendered error leaked ciphertext token"
                );
            }
        }

        let _ = fs::remove_dir_all(dir);
    }
}

/// Platform-specific secret protection and atomic file replacement.
#[cfg(windows)]
mod platform {
    use std::io;
    use std::path::Path;

    /// Win32 `BOOL`.
    type Bool = i32;
    /// Win32 `DWORD`.
    type Dword = u32;

    /// Never display a DPAPI prompt; fail instead of blocking a service or headless process.
    const CRYPTPROTECT_UI_FORBIDDEN: Dword = 0x1;
    /// Use the machine-scoped master key so LocalSystem services can decrypt the same blob.
    const CRYPTPROTECT_LOCAL_MACHINE: Dword = 0x4;
    /// Replace an existing destination file.
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    /// Flush the move to disk before returning.
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    /// Optional description stored alongside the protected blob (NUL-terminated UTF-16 source).
    const DESCRIPTION: &str = "PrismaDesk device identity\0";

    /// Minimal `DATA_BLOB` (`CRYPT_INTEGER_BLOB`) matching the Win32 C layout.
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    // SAFETY: signatures mirror the crypt32.dll exports; callers pass live DATA_BLOB pointers,
    // keep the optional pointer parameters null, and free output buffers after copying.
    #[link(name = "crypt32")]
    unsafe extern "system" {
        /// `CryptProtectData` — encrypts a `DATA_BLOB` with DPAPI.
        fn CryptProtectData(
            data_in: *mut DataBlob,
            data_descr: *const u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *const core::ffi::c_void,
            flags: Dword,
            data_out: *mut DataBlob,
        ) -> Bool;
        /// `CryptUnprotectData` — decrypts a DPAPI `DATA_BLOB`.
        fn CryptUnprotectData(
            data_in: *mut DataBlob,
            data_descr: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *const core::ffi::c_void,
            flags: Dword,
            data_out: *mut DataBlob,
        ) -> Bool;
    }

    // SAFETY: mirrors kernel32 exports; only called with DPAPI output buffers and valid paths.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// `LocalFree` — releases a buffer allocated by DPAPI.
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        /// `MoveFileExW` — replaces `new` with `existing`.
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    /// Owns a `LocalAlloc` buffer returned by crypt32 and frees it on drop.
    struct LocalAllocBlob(*mut u8);

    impl Drop for LocalAllocBlob {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a buffer allocated by DPAPI with LocalAlloc and has not
                // been freed elsewhere.
                unsafe {
                    let _ = LocalFree(self.0.cast());
                }
            }
        }
    }

    /// Copies and frees an output `DataBlob` produced by DPAPI.
    ///
    /// # Safety
    ///
    /// `output` must be a successful out-parameter: either null `pb_data` or a pointer returned
    /// by DPAPI via `LocalAlloc` with `cb_data` initialized bytes.
    unsafe fn take_output(output: DataBlob) -> Result<Vec<u8>, String> {
        if output.pb_data.is_null() {
            return Err("DPAPI returned no data".to_string());
        }
        let guard = LocalAllocBlob(output.pb_data);
        if output.cb_data == 0 {
            return Ok(Vec::new());
        }
        // SAFETY: DPAPI wrote `cb_data` initialized bytes at `pb_data`; the guard keeps the
        // allocation alive until after the copy and frees it once on drop.
        let bytes = unsafe { std::slice::from_raw_parts(guard.0, output.cb_data as usize) };
        Ok(bytes.to_vec())
    }

    /// Encrypts `data` with machine-scoped DPAPI and returns the ciphertext bytes.
    pub(super) fn dpapi_protect(data: &[u8]) -> Result<Vec<u8>, String> {
        let len = u32::try_from(data.len())
            .map_err(|_| "secret is too large to protect with DPAPI".to_string())?;
        let mut input = DataBlob {
            cb_data: len,
            pb_data: data.as_ptr().cast_mut(),
        };
        let description: Vec<u16> = DESCRIPTION.encode_utf16().collect();
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: `input`, its backing slice and `description` stay alive for the call; the
        // optional pointers are null as allowed; `output` is a valid out-parameter. On success
        // DPAPI allocates `output.pb_data` via LocalAlloc and `take_output` copies and frees it.
        let ok = unsafe {
            CryptProtectData(
                &mut input,
                description.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptProtectData failed: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `ok != 0` means `output` is a DPAPI-allocated output blob.
        unsafe { take_output(output) }
    }

    /// Decrypts DPAPI ciphertext produced by [`dpapi_protect`] on this machine.
    pub(super) fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
        let len = u32::try_from(cipher.len())
            .map_err(|_| "DPAPI token is too large to unprotect".to_string())?;
        if len == 0 {
            return Err("DPAPI token has an empty payload".to_string());
        }
        let mut input = DataBlob {
            cb_data: len,
            pb_data: cipher.as_ptr().cast_mut(),
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: `input` and its backing slice stay alive for the call; the optional pointers
        // are null as allowed; `output` is a valid out-parameter. No prompt is shown because
        // CRYPTPROTECT_UI_FORBIDDEN is set. On success `take_output` copies and frees `output`.
        let ok = unsafe {
            CryptUnprotectData(
                &mut input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptUnprotectData failed: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `ok != 0` means `output` is a DPAPI-allocated output blob.
        unsafe { take_output(output) }
    }

    /// Atomically moves a file within one directory, optionally replacing an existing record.
    pub(super) fn move_file(src: &Path, dst: &Path, replace: bool) -> io::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        let src_wide: Vec<u16> = src
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_wide: Vec<u16> = dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut flags = MOVEFILE_WRITE_THROUGH;
        if replace {
            flags |= MOVEFILE_REPLACE_EXISTING;
        }
        // SAFETY: both buffers are valid NUL-terminated UTF-16 strings that outlive the call.
        let ok = unsafe { MoveFileExW(src_wide.as_ptr(), dst_wide.as_ptr(), flags) };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
