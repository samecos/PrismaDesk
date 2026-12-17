//! Win32 clipboard synchronization between the host OS clipboard and remote controllers.
//!
//! [`WinClipboardManager`] is the entry point. It maps supported OS clipboard formats to and from
//! `ClipboardPayload` values:
//! - `CF_UNICODETEXT` <-> `ClipboardPayload::PlainText(String)` (UTF-16LE with a trailing NUL).
//! - Registered `"HTML Format"` (`CF_HTML`) <-> `ClipboardPayload::Html(String)`.
//! - Registered `"PNG"` format and `CF_DIB` <-> `ClipboardPayload::ImagePng(Vec<u8>)`. Encoding
//!   uses the standard `png` crate (compressed DEFLATE); decoding uses a self-contained RFC 1951
//!   DEFLATE decoder with an Adler-32 check and Win32 `CF_DIB` fallbacks. Animated PNG (APNG)
//!   payloads carrying `acTL` or `fcTL` chunks are rejected and never written.
//! - `ClipboardPayload::FileDropOffer` is never read from or written to the OS clipboard;
//!   the writer rejects it before clearing anything.
//!
//! Invariants:
//! - Every OS clipboard access is serialized through one `OpenClipboard` lock with short retry
//!   backoff, because other Windows processes may hold the clipboard briefly. Read-only paths
//!   open with a NULL owner; write and restore paths open with a lazy per-thread hidden
//!   message-only window as the owner, because Microsoft documents that `OpenClipboard(NULL)`
//!   followed by `EmptyClipboard` sets the clipboard owner to NULL, which makes
//!   `SetClipboardData` fail.
//! - Writes prepare clipboard format ids and Win32 global-memory blocks before opening or
//!   emptying the clipboard, so preparation failures preserve the existing clipboard contents.
//!   One bounded pre-clear snapshot restores readable formats best-effort if the primary
//!   commit fails; skipped formats cannot be restored. The snapshot and its Win32 calls are
//!   capped by entry, enumeration, read-attempt, and byte budgets; those calls are synchronous
//!   and carry no wall-clock guarantee.
//! - Each real write attempt reports one of three outcomes: the system clipboard was untouched,
//!   it was emptied and a best-effort restore was attempted, or the primary write succeeded.
//!   After a restore attempt the observation baseline is rebased to the sequence number sampled
//!   while the clipboard lock was still held, so the restore's own sequence bump is not reported
//!   as a local copy and later genuine local copies are not suppressed.
//! - Payloads larger than [`MAX_CLIPBOARD_SYNC_BYTES`] are rejected with
//!   [`ClipboardError::PayloadTooLarge`]; raw Win32 clipboard blobs are capped at four times that
//!   limit before decoding.
//! - Echo suppression combines the Win32 sequence number (`last_written_seq`) and a SHA-256
//!   content digest (`last_written_hash`), so writing remote data to the local clipboard never
//!   bounces back to the controller.
//! - On non-Windows targets the manager operates only in `dry_run` mode backed by an in-memory
//!   slot.

use prismadesk_proto::{ClipboardFormatKind, ClipboardPayload};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum clipboard payload size synchronized automatically (16 MiB).
///
/// The limit is measured in payload bytes with [`clipboard_payload_byte_len`]; `poll_change` drops
/// payloads whose length is zero or above this value, and the read/write paths return
/// [`ClipboardError::PayloadTooLarge`] for it. Raw Win32 clipboard blobs are allowed up to four
/// times this size before decoding.
pub const MAX_CLIPBOARD_SYNC_BYTES: usize = 16 * 1024 * 1024;

/// Maximum combined bytes copied into the best-effort pre-write clipboard snapshot (64 MiB).
///
/// Formats that do not fit the remaining budget are skipped. This is a recovery safety budget,
/// not a statement that every valid clipboard payload or PNG within the limit is supported.
#[cfg(any(windows, test))]
const CLIPBOARD_SNAPSHOT_MAX_BYTES: usize = MAX_CLIPBOARD_SYNC_BYTES * 4;

/// Maximum number of clipboard formats copied into the best-effort pre-write snapshot.
///
/// Enumeration stops after this many stored entries; remaining formats are skipped and cannot
/// be restored.
#[cfg(any(windows, test))]
const MAX_SNAPSHOT_FORMATS: usize = 256;

/// Maximum number of clipboard formats one best-effort pre-write snapshot examines.
///
/// This limit is independent of [`MAX_SNAPSHOT_FORMATS`], which only counts stored entries, so
/// skipped, unreadable, over-budget, or delayed-render formats cannot keep
/// `EnumClipboardFormats` running. Every underlying Win32 clipboard call is synchronous and has
/// no wall-clock guarantee (a format can be rendered on demand by its owner process while the
/// call blocks), so the snapshot bounds call counts rather than elapsed time.
#[cfg(any(windows, test))]
const MAX_SNAPSHOT_ENUMERATIONS: usize = MAX_SNAPSHOT_FORMATS * 2;

/// Maximum number of clipboard reads one best-effort pre-write snapshot attempts.
///
/// Only formats that hold flat global memory are read, and an exhausted byte budget stops the
/// snapshot immediately, but `GetClipboardData` is still a synchronous system call without a
/// wall-clock guarantee (a delayed-render format can block while its owner renders). Read
/// attempts are therefore capped independently of stored entries and enumerations.
#[cfg(any(windows, test))]
const MAX_SNAPSHOT_READ_ATTEMPTS: usize = MAX_SNAPSHOT_FORMATS;

/// Call and byte budgets applied to one best-effort pre-write clipboard snapshot.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotBudget {
    /// Maximum number of `(format_id, bytes)` entries stored in the snapshot.
    max_entries: usize,
    /// Maximum number of clipboard formats examined through enumeration, including formats that
    /// are skipped or unreadable.
    max_enumerations: usize,
    /// Maximum number of eligible formats passed to the read callback.
    max_read_attempts: usize,
    /// Maximum number of bytes copied across all stored entries.
    max_bytes: usize,
}

/// Production snapshot budgets: [`MAX_SNAPSHOT_FORMATS`] stored entries,
/// [`MAX_SNAPSHOT_ENUMERATIONS`] examined formats, [`MAX_SNAPSHOT_READ_ATTEMPTS`] read attempts,
/// and [`CLIPBOARD_SNAPSHOT_MAX_BYTES`] copied bytes.
#[cfg(any(windows, test))]
const SNAPSHOT_BUDGET: SnapshotBudget = SnapshotBudget {
    max_entries: MAX_SNAPSHOT_FORMATS,
    max_enumerations: MAX_SNAPSHOT_ENUMERATIONS,
    max_read_attempts: MAX_SNAPSHOT_READ_ATTEMPTS,
    max_bytes: CLIPBOARD_SNAPSHOT_MAX_BYTES,
};

/// Enumerates clipboard formats through callbacks while enforcing a [`SnapshotBudget`].
///
/// `next_format(0)` returns the first advertised format id and `next_format(previous)` the
/// following one; zero ends enumeration. `can_read(format_id)` selects formats holding flat
/// global memory that may be read; `read_format(format_id, remaining_bytes)` copies one eligible
/// format and returns `None` when it is unreadable, empty, or larger than `remaining_bytes`.
///
/// Enumeration stops as soon as any budget is reached: the stored-entry limit, the number of
/// examined formats (bounding `EnumClipboardFormats` calls), the number of read attempts
/// (bounding `GetClipboardData` calls), an exhausted byte budget (`remaining_bytes == 0`), or an
/// empty enumeration. The underlying Win32 calls are synchronous and have no wall-clock
/// guarantee, so these budgets bound call counts, not elapsed time.
#[cfg(any(windows, test))]
fn snapshot_formats_within_budget<N, C, R>(
    budget: SnapshotBudget,
    mut next_format: N,
    mut can_read: C,
    mut read_format: R,
) -> Vec<(u32, Vec<u8>)>
where
    N: FnMut(u32) -> u32,
    C: FnMut(u32) -> bool,
    R: FnMut(u32, usize) -> Option<Vec<u8>>,
{
    let mut entries = Vec::new();
    let mut remaining_bytes = budget.max_bytes;
    let mut examined = 0usize;
    let mut read_attempts = 0usize;
    let mut format_id = next_format(0);
    while format_id != 0 {
        if entries.len() >= budget.max_entries {
            tracing::debug!(
                limit = budget.max_entries,
                "stopping clipboard snapshot at the stored-entry limit"
            );
            break;
        }
        if examined >= budget.max_enumerations {
            tracing::debug!(
                limit = budget.max_enumerations,
                "stopping clipboard snapshot at the enumeration limit"
            );
            break;
        }
        if read_attempts >= budget.max_read_attempts {
            tracing::debug!(
                limit = budget.max_read_attempts,
                "stopping clipboard snapshot at the read-attempt limit"
            );
            break;
        }
        if remaining_bytes == 0 {
            tracing::debug!("stopping clipboard snapshot after exhausting the byte budget");
            break;
        }
        examined += 1;
        if can_read(format_id) {
            read_attempts += 1;
            if let Some(bytes) = read_format(format_id, remaining_bytes)
                && bytes.len() <= remaining_bytes
            {
                remaining_bytes -= bytes.len();
                entries.push((format_id, bytes));
            }
        }
        format_id = next_format(format_id);
    }
    entries
}

/// The 8-byte PNG file signature (`\x89PNG\r\n\x1a\n`) checked before accepting or decoding PNG
/// data.
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Errors returned by clipboard reads, writes, and payload conversions.
#[derive(Debug, Error)]
pub enum ClipboardError {
    /// The clipboard lock could not be acquired after all backoff retries.
    #[error("Win32 OpenClipboard failed after retries (clipboard locked by another process)")]
    OpenBusy,
    /// A payload or raw clipboard block exceeded the configured safety limit (byte count inside).
    #[error("clipboard payload exceeds {MAX_CLIPBOARD_SYNC_BYTES} byte safety limit ({0} bytes)")]
    PayloadTooLarge(usize),
    /// PNG or DIB data was malformed, unsupported, or failed to encode (reason inside).
    #[error("invalid PNG/DIB image data: {0}")]
    InvalidImage(String),
    /// The payload variant has no supported OS clipboard writer (reason inside).
    #[error("unsupported clipboard payload: {0}")]
    UnsupportedPayload(String),
    /// A Win32 clipboard API call failed (formatted error message inside).
    #[error("Win32 clipboard API error: {0}")]
    Platform(String),
}

/// Snapshot emitted when the local user copies new data onto the host OS clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardChange {
    /// OS clipboard sequence number after the change (or the simulated one in `dry_run` mode).
    pub sequence: u64,
    /// Formats advertised by the clipboard, ordered `PlainText`, `Html`, `ImagePng`.
    pub formats: Vec<ClipboardFormatKind>,
    /// Size of `payload` in bytes as reported by [`clipboard_payload_byte_len`].
    pub byte_len: u64,
    /// The selected payload converted from the clipboard contents.
    pub payload: ClipboardPayload,
}

/// Computes a domain-separated SHA-256 digest of a `ClipboardPayload` for echo-loop suppression.
///
/// The first byte tags the payload variant (`0x01` text, `0x02` HTML, `0x03` PNG, `0x04` file
/// drop offer) so different variants with identical bytes do not collide. File-drop offers hash the
/// transfer id and each file's relative path and size in big-endian order, without separators.
pub fn hash_clipboard_payload(payload: &ClipboardPayload) -> [u8; 32] {
    let mut hasher = Sha256::new();
    match payload {
        ClipboardPayload::PlainText(s) => {
            hasher.update([0x01]);
            hasher.update(s.as_bytes());
        }
        ClipboardPayload::Html(h) => {
            hasher.update([0x02]);
            hasher.update(h.as_bytes());
        }
        ClipboardPayload::ImagePng(png) => {
            hasher.update([0x03]);
            hasher.update(png);
        }
        ClipboardPayload::FileDropOffer { transfer_id, files } => {
            hasher.update([0x04]);
            hasher.update(transfer_id.to_be_bytes());
            for f in files {
                hasher.update(f.relative_path.as_bytes());
                hasher.update(f.size_bytes.to_be_bytes());
            }
        }
    }
    hasher.finalize().into()
}

/// Returns the logical payload size in bytes used for [`MAX_CLIPBOARD_SYNC_BYTES`] checks.
///
/// Text, HTML, and PNG payloads report their buffer length; a file-drop offer reports the sum of
/// relative-path lengths plus 8 bytes per file for the size field.
pub fn clipboard_payload_byte_len(payload: &ClipboardPayload) -> usize {
    match payload {
        ClipboardPayload::PlainText(s) => s.len(),
        ClipboardPayload::Html(h) => h.len(),
        ClipboardPayload::ImagePng(b) => b.len(),
        ClipboardPayload::FileDropOffer { files, .. } => {
            files.iter().map(|f| f.relative_path.len() + 8).sum()
        }
    }
}

// ============================================================================
// OS Clipboard Write Planning
// ============================================================================

/// Logical clipboard format slots produced by [`prepare_clipboard_write`].
///
/// The Win32 backend maps each slot to its platform clipboard format id; unit tests substitute a
/// fake clipboard sink that records the slots without touching the real OS clipboard.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardWriteFormat {
    /// UTF-16LE text with a trailing NUL (`CF_UNICODETEXT`).
    UnicodeText,
    /// `CF_HTML` envelope (`"HTML Format"`).
    Html,
    /// Raw PNG bytes (`"PNG"`).
    Png,
    /// Synthesized device-independent bitmap (`CF_DIB`).
    Dib,
}

/// Clipboard format writes derived from one validated [`ClipboardPayload`].
#[cfg(any(windows, test))]
struct PreparedClipboardWrite {
    /// Primary format and bytes; failure aborts the write and is returned to the caller.
    primary: (ClipboardWriteFormat, Vec<u8>),
    /// Best-effort fallback formats written after the primary succeeds; errors are ignored.
    fallbacks: Vec<(ClipboardWriteFormat, Vec<u8>)>,
}

/// Destination for phased clipboard writes: prepare, snapshot, clear, commit, and recover.
///
/// Production writes go through the Win32 sink; tests use a fake clipboard to assert that
/// rejected payloads never call [`ClipboardSink::prepare`], [`ClipboardSink::snapshot`],
/// [`ClipboardSink::clear`], or [`ClipboardSink::commit`]. A fake sink can only prove the
/// state machine; it cannot prove Win32 clipboard ownership or restore behavior.
#[cfg(any(windows, test))]
trait ClipboardSink {
    /// Platform representation of one format block prepared before the clipboard is mutated.
    type Prepared;

    /// Owned, bounded snapshot data used only to recover from a primary commit failure.
    type Snapshot;

    /// Resolves the platform format id and prepares one raw format block without opening or
    /// mutating the clipboard.
    fn prepare(
        &mut self,
        format: ClipboardWriteFormat,
        bytes: &[u8],
    ) -> Result<Self::Prepared, ClipboardError>;

    /// Takes one bounded, best-effort snapshot of the clipboard contents immediately before the
    /// clipboard is cleared. Failing to open the clipboard returns an error so the caller aborts
    /// before clearing; unreadable, unsupported, or over-budget formats are skipped and recorded
    /// by the backend.
    fn snapshot(&mut self) -> Result<Self::Snapshot, ClipboardError>;

    /// Best-effort restoration after a primary commit failure. Errors are recorded, not returned,
    /// so they cannot mask the original write failure.
    fn restore(&mut self, snapshot: Self::Snapshot);

    /// Empties the clipboard so a prepared primary block can be installed.
    fn clear(&mut self) -> Result<(), ClipboardError>;

    /// Installs one block returned by [`ClipboardSink::prepare`].
    fn commit(&mut self, prepared: Self::Prepared) -> Result<(), ClipboardError>;

    /// Returns the clipboard sequence number observed while this sink still holds its clipboard
    /// lock, or the simulated sequence number for fake sinks.
    ///
    /// Called after a successful primary commit (and its fallbacks) and again after a restore
    /// attempt, before the lock is released, so the caller can record or rebase its observation
    /// baseline without a window in which a concurrent local copy could be folded into it.
    fn observed_sequence(&mut self) -> u32;
}

/// Encodes `text` as NUL-terminated UTF-16LE bytes for `CF_UNICODETEXT`.
#[cfg(any(windows, test))]
fn utf16_nul_terminated(text: &str) -> Vec<u8> {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0u16)).collect();
    let mut bytes = Vec::with_capacity(utf16.len() * 2);
    for unit in utf16 {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Validates PNG chunk structure and decodes one frame before any clipboard mutation.
///
/// Every chunk must fit exactly in the input and have a valid CRC. The first chunk must be a
/// 13-byte IHDR with nonzero dimensions bounded by the existing decoded-image safety limit. At
/// least one IDAT and one final, empty IEND are required; trailing bytes are rejected. Animated
/// PNG (APNG) data is rejected whenever an `acTL` animation-control or `fcTL` frame-control chunk
/// is present, even when the `png` decoder would ignore a malformed control chunk. The `png`
/// decoder then validates the actual image stream, including corrupt IDAT data that has valid
/// chunk framing and CRCs.
fn validate_png_for_clipboard(png_bytes: &[u8]) -> Result<(), ClipboardError> {
    if !png_bytes.starts_with(&PNG_SIGNATURE) {
        return Err(ClipboardError::InvalidImage(
            "missing 8-byte PNG signature".into(),
        ));
    }

    let mut pos = PNG_SIGNATURE.len();
    let mut first_chunk = true;
    let mut saw_idat = false;
    loop {
        if pos == png_bytes.len() {
            return Err(ClipboardError::InvalidImage("missing IEND chunk".into()));
        }
        let header_end = pos.checked_add(8).ok_or_else(|| {
            ClipboardError::InvalidImage("PNG chunk header offset overflow".into())
        })?;
        if header_end > png_bytes.len() {
            return Err(ClipboardError::InvalidImage(
                "truncated PNG chunk header".into(),
            ));
        }

        let data_len = u32::from_be_bytes(
            png_bytes[pos..pos + 4]
                .try_into()
                .expect("four-byte PNG chunk length"),
        ) as usize;
        let data_end = header_end
            .checked_add(data_len)
            .ok_or_else(|| ClipboardError::InvalidImage("PNG chunk length overflow".into()))?;
        let chunk_end = data_end
            .checked_add(4)
            .ok_or_else(|| ClipboardError::InvalidImage("PNG chunk CRC offset overflow".into()))?;
        if chunk_end > png_bytes.len() {
            return Err(ClipboardError::InvalidImage(
                "truncated PNG chunk data or CRC".into(),
            ));
        }

        let chunk_type = &png_bytes[pos + 4..header_end];
        let data = &png_bytes[header_end..data_end];
        if first_chunk {
            if chunk_type != b"IHDR" || data_len != 13 {
                return Err(ClipboardError::InvalidImage(
                    "first PNG chunk must be a 13-byte IHDR".into(),
                ));
            }
            let width = u32::from_be_bytes(data[0..4].try_into().expect("IHDR width"));
            let height = u32::from_be_bytes(data[4..8].try_into().expect("IHDR height"));
            let rgba_bytes = (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or_else(|| ClipboardError::InvalidImage("PNG dimensions overflow".into()))?;
            if width == 0 || height == 0 || rgba_bytes > MAX_CLIPBOARD_SYNC_BYTES * 4 {
                return Err(ClipboardError::InvalidImage(format!(
                    "unreasonable PNG dimensions {width}x{height}"
                )));
            }
        } else if chunk_type == b"IHDR" {
            return Err(ClipboardError::InvalidImage("duplicate IHDR chunk".into()));
        }

        let expected_crc = u32::from_be_bytes(
            png_bytes[data_end..chunk_end]
                .try_into()
                .expect("four-byte PNG chunk CRC"),
        );
        let actual_crc = crc32fast::hash(&png_bytes[pos + 4..data_end]);
        if actual_crc != expected_crc {
            return Err(ClipboardError::InvalidImage(format!(
                "PNG chunk {:?} has an invalid CRC",
                String::from_utf8_lossy(chunk_type)
            )));
        }

        match chunk_type {
            b"acTL" | b"fcTL" => {
                return Err(ClipboardError::InvalidImage(
                    "animated PNG (APNG) is not supported".into(),
                ));
            }
            b"IDAT" => saw_idat = true,
            b"IEND" => {
                if data_len != 0 {
                    return Err(ClipboardError::InvalidImage(
                        "IEND chunk must be empty".into(),
                    ));
                }
                if !saw_idat {
                    return Err(ClipboardError::InvalidImage(
                        "PNG contains no IDAT chunk".into(),
                    ));
                }
                if chunk_end != png_bytes.len() {
                    return Err(ClipboardError::InvalidImage(
                        "trailing bytes after IEND chunk".into(),
                    ));
                }
                break;
            }
            _ => {}
        }

        pos = chunk_end;
        first_chunk = false;
    }

    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|err| ClipboardError::InvalidImage(format!("PNG header decode failed: {err}")))?;
    if reader.info().animation_control().is_some() || reader.info().frame_control().is_some() {
        return Err(ClipboardError::InvalidImage(
            "animated PNG (APNG) is not supported".into(),
        ));
    }
    let buffer_size = reader.output_buffer_size().ok_or_else(|| {
        ClipboardError::InvalidImage("PNG decoded size exceeds safety limits".into())
    })?;
    if buffer_size > MAX_CLIPBOARD_SYNC_BYTES * 4 {
        return Err(ClipboardError::InvalidImage(format!(
            "PNG decoded frame is too large ({buffer_size} bytes)"
        )));
    }
    let mut frame = vec![0u8; buffer_size];
    reader.next_frame(&mut frame).map_err(|err| {
        ClipboardError::InvalidImage(format!("PNG image data decode failed: {err}"))
    })?;
    Ok(())
}

/// Validates that `payload` can be written to the OS clipboard without touching it.
///
/// Rejects payloads above [`MAX_CLIPBOARD_SYNC_BYTES`], a `FileDropOffer` (metadata only; file
/// transfer is not implemented), and PNG data whose chunk structure, CRCs, or image stream is
/// invalid or whose chunks mark it as an animated/multi-frame APNG.
fn validate_writable_payload(payload: &ClipboardPayload) -> Result<(), ClipboardError> {
    let len = clipboard_payload_byte_len(payload);
    if len > MAX_CLIPBOARD_SYNC_BYTES {
        return Err(ClipboardError::PayloadTooLarge(len));
    }
    match payload {
        ClipboardPayload::PlainText(_) | ClipboardPayload::Html(_) => Ok(()),
        ClipboardPayload::ImagePng(png_bytes) => validate_png_for_clipboard(png_bytes),
        ClipboardPayload::FileDropOffer { .. } => Err(ClipboardError::UnsupportedPayload(
            "FileDropOffer carries file metadata only and has no OS clipboard writer; file transfer is not implemented"
                .into(),
        )),
    }
}

/// Validates `payload` and builds every raw format write before any OS clipboard call.
///
/// `PlainText` yields `CF_UNICODETEXT`; `Html` yields `"HTML Format"` plus a best-effort plain
/// UTF-16 fallback; `ImagePng` yields `"PNG"` plus a best-effort synthesized `CF_DIB` when the
/// PNG decodes. Unsupported or malformed payloads return an error before anything is cleared.
#[cfg(any(windows, test))]
fn prepare_clipboard_write(
    payload: &ClipboardPayload,
) -> Result<PreparedClipboardWrite, ClipboardError> {
    validate_writable_payload(payload)?;
    match payload {
        ClipboardPayload::PlainText(text) => Ok(PreparedClipboardWrite {
            primary: (
                ClipboardWriteFormat::UnicodeText,
                utf16_nul_terminated(text),
            ),
            fallbacks: Vec::new(),
        }),
        ClipboardPayload::Html(html) => Ok(PreparedClipboardWrite {
            primary: (ClipboardWriteFormat::Html, wrap_cf_html_fragment(html)),
            fallbacks: vec![(
                ClipboardWriteFormat::UnicodeText,
                utf16_nul_terminated(html),
            )],
        }),
        ClipboardPayload::ImagePng(png_bytes) => {
            let mut fallbacks = Vec::new();
            // Also synthesize CF_DIB so legacy Win32 GDI applications paste seamlessly.
            if let Some((w, h, rgba)) = decode_png_to_rgba(png_bytes)
                && let Some(dib) = rgba_to_cf_dib(w, h, &rgba)
            {
                fallbacks.push((ClipboardWriteFormat::Dib, dib));
            }
            Ok(PreparedClipboardWrite {
                primary: (ClipboardWriteFormat::Png, png_bytes.clone()),
                fallbacks,
            })
        }
        ClipboardPayload::FileDropOffer { .. } => Err(ClipboardError::UnsupportedPayload(
            "FileDropOffer carries file metadata only and has no OS clipboard writer; file transfer is not implemented"
                .into(),
        )),
    }
}

/// Which part of the system clipboard a write attempt reached, and the error when it failed.
///
/// The three states are distinct so callers can tell "the clipboard was never modified" apart
/// from "it was emptied and a best-effort restore was attempted" and from "the primary write
/// succeeded". Fake-sink tests can assert these transitions; they do not prove Win32 clipboard
/// ownership or restore behavior.
#[cfg(any(windows, test))]
#[derive(Debug)]
enum ClipboardWriteOutcome {
    /// Validation, preparation, snapshot-open, or `clear` failed before any format was removed,
    /// so this attempt did not modify the clipboard contents or its sequence number.
    Untouched(ClipboardError),
    /// The clipboard was emptied and the primary commit failed; a best-effort restore of the
    /// pre-write snapshot was attempted afterwards. `error` preserves the original commit error
    /// even when restoration itself failed, and `post_restore_sequence` is the sequence number
    /// sampled while the sink still held the clipboard lock after the restore attempt.
    RestoreAttempted {
        error: ClipboardError,
        post_restore_sequence: u32,
    },
    /// The primary format was committed; `sequence` is the sequence number sampled while the
    /// sink still held the clipboard lock after the primary commit and its fallbacks.
    Written { sequence: u32 },
}

#[cfg(test)]
impl ClipboardWriteOutcome {
    /// Returns the original write error, or `Ok(())` when the primary format was committed.
    fn into_result(self) -> Result<(), ClipboardError> {
        match self {
            Self::Written { .. } => Ok(()),
            Self::Untouched(error) | Self::RestoreAttempted { error, .. } => Err(error),
        }
    }
}

/// Prepares every format on `sink`, snapshots the old clipboard, then clears and commits it.
///
/// Preparation (format-id resolution and Win32 global-memory allocation) runs before
/// [`ClipboardSink::snapshot`] and [`ClipboardSink::clear`], so a primary preparation failure
/// returns [`ClipboardWriteOutcome::Untouched`] without opening or emptying the clipboard.
/// Exactly one bounded, best-effort snapshot is taken for a real write attempt, after all
/// preparation and before `clear`. If the primary [`ClipboardSink::commit`] fails after a
/// successful clear, the snapshot is restored best-effort and
/// [`ClipboardWriteOutcome::RestoreAttempted`] returns the original error even when restoration
/// itself fails, together with the sequence number sampled after the restore attempt. A primary
/// commit success returns [`ClipboardWriteOutcome::Written`] with the sequence number observed
/// after all commits.
///
/// If the snapshot cannot open the clipboard, that error is returned as untouched before
/// `clear` so the existing contents are never discarded without a recovery snapshot. Formats
/// that could not be read or exceeded the snapshot budget remain unrecoverable. A failed
/// `clear` does not trigger restoration, preserves the original clipboard, and is reported as
/// untouched. Fallback preparation and commit failures are ignored and never trigger
/// restoration.
#[cfg(any(windows, test))]
fn execute_prepared_write<S: ClipboardSink>(
    prepared: &PreparedClipboardWrite,
    sink: &mut S,
) -> ClipboardWriteOutcome {
    let primary = match sink.prepare(prepared.primary.0, &prepared.primary.1) {
        Ok(primary) => primary,
        Err(error) => return ClipboardWriteOutcome::Untouched(error),
    };
    let mut fallbacks = Vec::with_capacity(prepared.fallbacks.len());
    for (format, bytes) in &prepared.fallbacks {
        if let Ok(fallback) = sink.prepare(*format, bytes) {
            fallbacks.push(fallback);
        }
    }
    let snapshot = match sink.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => return ClipboardWriteOutcome::Untouched(error),
    };
    if let Err(error) = sink.clear() {
        return ClipboardWriteOutcome::Untouched(error);
    }
    if let Err(error) = sink.commit(primary) {
        sink.restore(snapshot);
        let post_restore_sequence = sink.observed_sequence();
        return ClipboardWriteOutcome::RestoreAttempted {
            error,
            post_restore_sequence,
        };
    }
    drop(snapshot);
    for fallback in fallbacks {
        let _ = sink.commit(fallback);
    }
    ClipboardWriteOutcome::Written {
        sequence: sink.observed_sequence(),
    }
}

/// Validates and prepares `payload` before touching `sink`, then clears and commits it.
///
/// Invalid, oversized, unsupported, or un-preparable payloads return an error without calling
/// [`ClipboardSink::clear`] or [`ClipboardSink::commit`], preserving existing contents; a
/// snapshot that cannot open the clipboard likewise aborts before `clear`.
#[cfg(test)]
fn write_clipboard_payload<S: ClipboardSink>(
    payload: &ClipboardPayload,
    sink: &mut S,
) -> Result<(), ClipboardError> {
    let prepared = prepare_clipboard_write(payload)?;
    execute_prepared_write(&prepared, sink).into_result()
}

// ============================================================================
// Windows `"HTML Format"` (`CF_HTML`) Envelope Codec
// ============================================================================

/// Wraps an HTML fragment in a standard Win32 `CF_HTML` (`"HTML Format"`) UTF-8 header + NUL byte
/// so browsers, Office, and rich editors on Windows paste formatted HTML natively.
///
/// Input that already looks like a `CF_HTML` envelope (starts with `Version:` and contains
/// `StartHTML:`) is returned unchanged except for an added trailing NUL byte when missing.
/// Otherwise a `Version:0.9` header with 10-digit byte offsets is emitted, followed by the
/// fragment wrapped in `<html><body><!--StartFragment-->...<!--EndFragment--></body></html>`.
pub fn wrap_cf_html_fragment(html: &str) -> Vec<u8> {
    if html.starts_with("Version:") && html.contains("StartHTML:") {
        let mut out = html.as_bytes().to_vec();
        if !out.ends_with(&[0]) {
            out.push(0);
        }
        return out;
    }

    const HEADER_TEMPLATE: &str = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n";
    const PREFIX: &str = "<html><body><!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment--></body></html>";

    let start_html = HEADER_TEMPLATE.len();
    let start_fragment = start_html + PREFIX.len();
    let end_fragment = start_fragment + html.len();
    let end_html = end_fragment + SUFFIX.len();

    let formatted = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n{PREFIX}{html}{SUFFIX}\0"
    );
    formatted.into_bytes()
}

/// Extracts the inner HTML fragment from a Win32 `"HTML Format"` (`CF_HTML`) buffer.
///
/// Truncates at the first NUL byte, then prefers the byte range given by `StartFragment:` and
/// `EndFragment:` when both are in bounds, ordered, and valid UTF-8. If those offsets are missing
/// or invalid it falls back to the text between `<!--StartFragment-->` and
/// `<!--EndFragment-->`, and finally to the whole decoded buffer.
pub fn unwrap_cf_html_fragment(raw: &[u8]) -> String {
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(nul) => &raw[..nul],
        None => raw,
    };
    let text = String::from_utf8_lossy(trimmed);

    let parse_tag = |tag: &str| -> Option<usize> {
        let pos = text.find(tag)?;
        let rest = &text[pos + tag.len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse::<usize>().ok()
    };

    if let (Some(sf), Some(ef)) = (parse_tag("StartFragment:"), parse_tag("EndFragment:"))
        && sf <= ef
        && ef <= trimmed.len()
        && let Ok(frag) = std::str::from_utf8(&trimmed[sf..ef])
    {
        return frag.to_string();
    }

    if let Some(s) = text.find("<!--StartFragment-->") {
        let content_start = s + "<!--StartFragment-->".len();
        if let Some(rel_end) = text[content_start..].find("<!--EndFragment-->") {
            return text[content_start..content_start + rel_end].to_string();
        }
    }

    text.into_owned()
}

// ============================================================================
// PNG <-> RGBA8 <-> Win32 `CF_DIB` Codec
// ============================================================================

/// Computes the zlib Adler-32 checksum of `data`.
///
/// The input is processed in 5550-byte chunks, the RFC 1950 `NMAX` bound that keeps the partial
/// sums from overflowing 32 bits before each modulo reduction.
fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for chunk in data.chunks(5550) {
        for &byte in chunk {
            a += byte as u32;
            b += a;
        }
        a %= MOD_ADLER;
        b %= MOD_ADLER;
    }
    (b << 16) | a
}

/// Encodes top-down 8-bit RGBA pixels (`width * height * 4` bytes) into a standard-compressed
/// PNG using the `png` crate (DEFLATE compression with adaptive row filtering).
///
/// # Errors
///
/// Returns [`ClipboardError::InvalidImage`] when the dimensions overflow, either dimension is
/// zero, `rgba.len()` is not exactly `width * height * 4`, or the PNG encoder fails.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ClipboardError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| ClipboardError::InvalidImage("RGBA dimensions overflow".into()))?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(ClipboardError::InvalidImage(format!(
            "expected {expected} RGBA bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }

    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        // Fast fdeflate compression with adaptive row filtering keeps 2K/4K screenshots well
        // below the clipboard payload limit while encoding much faster than default zlib levels.
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(|err| {
            ClipboardError::InvalidImage(format!("PNG header encode failed: {err}"))
        })?;
        writer.write_image_data(rgba).map_err(|err| {
            ClipboardError::InvalidImage(format!("PNG data encode failed: {err}"))
        })?;
        writer
            .finish()
            .map_err(|err| ClipboardError::InvalidImage(format!("PNG finish failed: {err}")))?;
    }
    Ok(encoded)
}

/// Little-endian bit reader over a raw DEFLATE stream, used by [`inflate_zlib`].
///
/// Bytes are loaded into a 64-bit buffer least-significant-bit first, matching the bit order
/// defined by RFC 1951.
struct BitReader<'a> {
    /// Raw DEFLATE payload without the zlib header and trailer.
    data: &'a [u8],
    /// Index of the next unread byte in `data`.
    byte_pos: usize,
    /// Buffered bits; the next bit to read is the least-significant bit.
    bit_buf: u64,
    /// Number of valid bits currently held in `bit_buf`.
    bit_cnt: u32,
}

impl<'a> BitReader<'a> {
    /// Creates a reader positioned at the first bit of `data`.
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte_pos: 0,
            bit_buf: 0,
            bit_cnt: 0,
        }
    }

    /// Refills `bit_buf` until it holds at least `n` bits or `data` is exhausted.
    fn ensure_bits(&mut self, n: u32) {
        while self.bit_cnt < n && self.byte_pos < self.data.len() {
            self.bit_buf |= (self.data[self.byte_pos] as u64) << self.bit_cnt;
            self.byte_pos += 1;
            self.bit_cnt += 8;
        }
    }

    /// Reads `n` bits (fewer than 64) LSB-first and returns them as an unsigned value, or `None`
    /// when the stream ends first.
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        self.ensure_bits(n);
        if self.bit_cnt < n {
            return None;
        }
        let val = (self.bit_buf & ((1u64 << n) - 1)) as u32;
        self.bit_buf >>= n;
        self.bit_cnt -= n;
        Some(val)
    }

    /// Discards the remaining bits of the current byte so the next read starts on a byte boundary.
    fn align_to_byte(&mut self) {
        let drop_bits = self.bit_cnt % 8;
        self.bit_buf >>= drop_bits;
        self.bit_cnt -= drop_bits;
    }

    /// Reads a 16-bit little-endian integer by combining two 8-bit reads.
    fn read_u16_le(&mut self) -> Option<u16> {
        let lo = self.read_bits(8)? as u16;
        let hi = self.read_bits(8)? as u16;
        Some(lo | (hi << 8))
    }
}

/// Canonical Huffman decoding table for a DEFLATE literal/length, distance, or code-length code.
struct HuffmanTable {
    /// Number of symbols assigned each code length, indexed by length `1..=15` (index 0 unused).
    counts: [u16; 16],
    /// Symbols ordered by code length and then by symbol value.
    symbols: Vec<u16>,
}

impl HuffmanTable {
    /// Builds the canonical table from per-symbol code lengths; length 0 marks an unused symbol.
    ///
    /// Returns `None` if any length is 16 or greater.
    fn build(lengths: &[u8]) -> Option<Self> {
        let mut counts = [0u16; 16];
        let mut total = 0usize;
        for &len in lengths {
            if len as usize >= 16 {
                return None;
            }
            if len > 0 {
                counts[len as usize] += 1;
                total += 1;
            }
        }
        let mut offsets = [0usize; 16];
        let mut sum = 0usize;
        for bits in 1..16 {
            offsets[bits] = sum;
            sum += counts[bits] as usize;
        }
        let mut symbols = vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let idx = offsets[len as usize];
                symbols[idx] = sym as u16;
                offsets[len as usize] += 1;
            }
        }
        Some(Self { counts, symbols })
    }

    /// Decodes one symbol from `br` one bit at a time (code lengths 1 to 15), or returns `None`
    /// on end of input or an invalid code.
    fn decode(&self, br: &mut BitReader<'_>) -> Option<u16> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0usize;
        for bits in 1..16 {
            let bit = br.read_bits(1)? as i32;
            code = (code << 1) | bit;
            let count = self.counts[bits] as i32;
            if code - count < first {
                let sym_idx = index + (code - first) as usize;
                return self.symbols.get(sym_idx).copied();
            }
            index += count as usize;
            first = (first + count) << 1;
        }
        None
    }
}

/// Minimal RFC 1951 DEFLATE decompressor for zlib streams, with stored (`BTYPE=00`), fixed
/// Huffman (`BTYPE=01`), and dynamic Huffman (`BTYPE=10`) blocks.
///
/// Validates the zlib header (deflate method, header checksum, optional preset dictionary) and the
/// trailing Adler-32 checksum, and rejects output larger than `max_out` bytes.
fn inflate_zlib(zlib: &[u8], max_out: usize) -> Option<Vec<u8>> {
    if zlib.len() < 6 {
        return None;
    }
    let cmf = zlib[0];
    let flg = zlib[1];
    if (cmf & 0x0F) != 8 || !(cmf as u16 * 256 + flg as u16).is_multiple_of(31) {
        return None;
    }
    let fdict = (flg & 0x20) != 0;
    let start = if fdict { 6 } else { 2 };
    if zlib.len() < start + 4 {
        return None;
    }
    let deflate_slice = &zlib[start..zlib.len() - 4];

    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];

    let mut br = BitReader::new(deflate_slice);
    let mut out = Vec::new();

    loop {
        let bfinal = br.read_bits(1)?;
        let btype = br.read_bits(2)?;
        match btype {
            0 => {
                br.align_to_byte();
                let len = br.read_u16_le()?;
                let nlen = br.read_u16_le()?;
                if len != !nlen || out.len() + (len as usize) > max_out {
                    return None;
                }
                for _ in 0..len {
                    out.push(br.read_bits(8)? as u8);
                }
            }
            1 | 2 => {
                let (lit_table, dist_table) = if btype == 1 {
                    let mut lit_lens = [0u8; 288];
                    lit_lens[0..144].fill(8);
                    lit_lens[144..256].fill(9);
                    lit_lens[256..280].fill(7);
                    lit_lens[280..288].fill(8);
                    let dist_lens = [5u8; 32];
                    (
                        HuffmanTable::build(&lit_lens)?,
                        HuffmanTable::build(&dist_lens)?,
                    )
                } else {
                    let hlit = br.read_bits(5)? as usize + 257;
                    let hdist = br.read_bits(5)? as usize + 1;
                    let hclen = br.read_bits(4)? as usize + 4;
                    let mut cl_lens = [0u8; 19];
                    for &idx in CL_ORDER.iter().take(hclen) {
                        cl_lens[idx] = br.read_bits(3)? as u8;
                    }
                    let cl_table = HuffmanTable::build(&cl_lens)?;
                    let mut all_lens = Vec::with_capacity(hlit + hdist);
                    while all_lens.len() < hlit + hdist {
                        let sym = cl_table.decode(&mut br)?;
                        match sym {
                            0..=15 => all_lens.push(sym as u8),
                            16 => {
                                let prev = *all_lens.last()?;
                                let rep = br.read_bits(2)? as usize + 3;
                                all_lens.extend(std::iter::repeat_n(prev, rep));
                            }
                            17 => {
                                let rep = br.read_bits(3)? as usize + 3;
                                all_lens.extend(std::iter::repeat_n(0u8, rep));
                            }
                            18 => {
                                let rep = br.read_bits(7)? as usize + 11;
                                all_lens.extend(std::iter::repeat_n(0u8, rep));
                            }
                            _ => return None,
                        }
                    }
                    if all_lens.len() != hlit + hdist {
                        return None;
                    }
                    (
                        HuffmanTable::build(&all_lens[..hlit])?,
                        HuffmanTable::build(&all_lens[hlit..])?,
                    )
                };

                loop {
                    let sym = lit_table.decode(&mut br)?;
                    if sym < 256 {
                        if out.len() >= max_out {
                            return None;
                        }
                        out.push(sym as u8);
                    } else if sym == 256 {
                        break;
                    } else {
                        let l_idx = (sym - 257) as usize;
                        if l_idx >= LEN_BASE.len() {
                            return None;
                        }
                        let length = LEN_BASE[l_idx] as usize
                            + br.read_bits(LEN_EXTRA[l_idx] as u32)? as usize;
                        let d_sym = dist_table.decode(&mut br)? as usize;
                        if d_sym >= DIST_BASE.len() {
                            return None;
                        }
                        let dist = DIST_BASE[d_sym] as usize
                            + br.read_bits(DIST_EXTRA[d_sym] as u32)? as usize;
                        if dist == 0 || dist > out.len() || out.len() + length > max_out {
                            return None;
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                }
            }
            _ => return None,
        }
        if bfinal == 1 {
            break;
        }
    }

    let expected_adler = u32::from_be_bytes(zlib[zlib.len() - 4..].try_into().ok()?);
    if adler32(&out) != expected_adler {
        return None;
    }
    Some(out)
}

/// PNG Paeth filter predictor over bytes `a` (left), `b` (above), and `c` (upper-left).
fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Decodes an 8-bit non-interlaced RGBA (`color_type == 6`), RGB (`2`), GrayA (`4`), or Gray (`0`)
/// PNG into top-down RGBA8 (`(width, height, rgba_bytes)`).
///
/// Concatenates all `IDAT` chunks, inflates them, and reverses all five PNG row filters. Returns
/// `None` for a missing signature or `IHDR`, unsupported bit depth or color type, a raw scanline
/// size above four times [`MAX_CLIPBOARD_SYNC_BYTES`], inflated size mismatch, or corrupted data.
/// Chunk CRCs are not verified.
pub fn decode_png_to_rgba(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if png.len() < 33 || png[..8] != PNG_SIGNATURE {
        return None;
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut saw_ihdr = false;
    let mut idat = Vec::new();

    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes(png[pos..pos + 4].try_into().ok()?) as usize;
        let ctype = &png[pos + 4..pos + 8];
        if pos + 12 + len > png.len() {
            return None;
        }
        let data = &png[pos + 8..pos + 8 + len];
        match ctype {
            b"IHDR" => {
                if len != 13 {
                    return None;
                }
                width = u32::from_be_bytes(data[0..4].try_into().ok()?);
                height = u32::from_be_bytes(data[4..8].try_into().ok()?);
                let bit_depth = data[8];
                color_type = data[9];
                let compression = data[10];
                let filter = data[11];
                let interlace = data[12];
                if width == 0
                    || height == 0
                    || bit_depth != 8
                    || compression != 0
                    || filter != 0
                    || interlace != 0
                {
                    return None;
                }
                saw_ihdr = true;
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos += 12 + len;
    }

    if !saw_ihdr || idat.is_empty() {
        return None;
    }
    let bpp: usize = match color_type {
        6 => 4,
        2 => 3,
        4 => 2,
        0 => 1,
        _ => return None,
    };
    let stride = (width as usize).checked_mul(bpp)?;
    let expected_raw = (stride + 1).checked_mul(height as usize)?;
    if expected_raw > MAX_CLIPBOARD_SYNC_BYTES * 4 {
        return None;
    }
    let raw = inflate_zlib(&idat, expected_raw)?;
    if raw.len() != expected_raw {
        return None;
    }

    let mut prev_row = vec![0u8; stride];
    let mut curr_row = vec![0u8; stride];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);

    for y in 0..(height as usize) {
        let row_offset = y * (stride + 1);
        let filter = raw[row_offset];
        let src = &raw[row_offset + 1..row_offset + 1 + stride];
        for i in 0..stride {
            let left = if i >= bpp { curr_row[i - bpp] } else { 0 };
            let up = prev_row[i];
            let up_left = if i >= bpp { prev_row[i - bpp] } else { 0 };
            curr_row[i] = match filter {
                0 => src[i],
                1 => src[i].wrapping_add(left),
                2 => src[i].wrapping_add(up),
                3 => src[i].wrapping_add(((left as u16 + up as u16) / 2) as u8),
                4 => src[i].wrapping_add(paeth_predictor(left, up, up_left)),
                _ => return None,
            };
        }
        match color_type {
            6 => rgba.extend_from_slice(&curr_row),
            2 => {
                for px in curr_row.chunks_exact(3) {
                    rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
            }
            4 => {
                for px in curr_row.chunks_exact(2) {
                    rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
                }
            }
            0 => {
                for &g in &curr_row {
                    rgba.extend_from_slice(&[g, g, g, 255]);
                }
            }
            _ => return None,
        }
        std::mem::swap(&mut prev_row, &mut curr_row);
    }

    Some((width, height, rgba))
}

/// Converts top-down RGBA8 pixels into a Win32 `CF_DIB` buffer (40-byte `BITMAPINFOHEADER` +
/// bottom-up 32-bit BGRA rows).
///
/// Rows are stored bottom-up as 32-bit `BI_RGB` pixels, which need no padding because each pixel
/// is four bytes wide. Returns `None` when either dimension is zero, the byte count overflows, or
/// `rgba.len()` does not match `width * height * 4`.
pub fn rgba_to_cf_dib(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let px_bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() != px_bytes {
        return None;
    }
    let mut dib = Vec::with_capacity(40 + px_bytes);
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize = 40
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes = 1
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount = 32
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB (0)
    dib.extend_from_slice(&(px_bytes as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&3780i32.to_le_bytes()); // biXPelsPerMeter (~96 DPI)
    dib.extend_from_slice(&3780i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..(height as usize)).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            // RGBA -> BGRA
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    Some(dib)
}

/// Converts a Win32 `CF_DIB` buffer (24-bit or 32-bit, bottom-up or top-down, `BI_RGB` or `BI_BITFIELDS`)
/// into top-down RGBA8 pixels.
///
/// Supports `BITMAPINFOHEADER` and larger headers, negative height for top-down rows, 4-byte
/// padded scanlines, and skips the three color masks that follow a 40-byte header when
/// `BI_BITFIELDS` is set. A 32-bit image whose alpha byte is zero everywhere is treated as opaque
/// (`0xFF`), matching GDI `BitBlt` behavior. Returns `None` for malformed or unsupported headers.
pub fn cf_dib_to_rgba(dib: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let raw_w = i32::from_le_bytes(dib[4..8].try_into().ok()?);
    let raw_h = i32::from_le_bytes(dib[8..12].try_into().ok()?);
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);

    if raw_w <= 0 || raw_h == 0 || (bit_count != 24 && bit_count != 32) {
        return None;
    }
    // BI_RGB = 0, BI_BITFIELDS = 3
    if compression != 0 && compression != 3 {
        return None;
    }

    let width = raw_w as u32;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();

    let mut pixel_offset = header_size;
    if header_size == 40 && compression == 3 {
        pixel_offset += 12; // 3 DWORD color masks after standard BITMAPINFOHEADER
    }
    if pixel_offset > dib.len() {
        return None;
    }

    let bpp = (bit_count / 8) as usize;
    // DIB scanlines are padded to 4-byte DWORD boundaries
    let src_stride = ((width as usize) * bpp + 3) & !3;
    let needed = src_stride.checked_mul(height as usize)?;
    if pixel_offset + needed > dib.len() {
        return None;
    }

    let pixels = &dib[pixel_offset..pixel_offset + needed];
    let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
    let mut any_nonzero_alpha = false;

    for out_y in 0..(height as usize) {
        let src_y = if top_down {
            out_y
        } else {
            (height as usize - 1) - out_y
        };
        let row = &pixels[src_y * src_stride..src_y * src_stride + (width as usize) * bpp];
        if bpp == 4 {
            for px in row.chunks_exact(4) {
                if px[3] != 0 {
                    any_nonzero_alpha = true;
                }
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        } else {
            any_nonzero_alpha = true;
            for px in row.chunks_exact(3) {
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
    }

    // GDI BitBlt 32-bit DIBs frequently leave the 4th byte at 0x00 across the entire image;
    // normalize fully-zero alpha to opaque 0xFF so screenshots aren't invisible.
    if !any_nonzero_alpha {
        for px in rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    Some((width, height, rgba))
}

// ============================================================================
// WinClipboardManager
// ============================================================================

/// Stateful Win32 OS clipboard manager with echo-loop suppression and optional `dry_run` isolation.
///
/// One instance is owned per host session and used from a single thread; the type is not
/// internally synchronized. On Windows it talks to the real OS clipboard; in `dry_run` mode
/// (forced on non-Windows targets) it keeps one in-memory payload slot instead.
pub struct WinClipboardManager {
    /// When true, reads and writes use the in-memory `dry_run_slot` instead of the OS clipboard.
    dry_run: bool,
    /// Most recent clipboard sequence number already observed by `poll_change`.
    last_observed_seq: u32,
    /// Sequence number observed right after the last `write_payload`, used to skip its echo.
    last_written_seq: Option<u32>,
    /// SHA-256 digest of the last written payload, used to suppress content-identical echoes.
    last_written_hash: Option<[u8; 32]>,
    /// In-memory clipboard stand-in used while `dry_run` is true.
    dry_run_slot: Option<ClipboardPayload>,
    /// Wrapping simulated clipboard sequence number for `dry_run` mode; 0 means "empty".
    dry_run_seq: u32,
}

impl Default for WinClipboardManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WinClipboardManager {
    /// Creates a manager whose baseline sequence number matches the current OS clipboard.
    ///
    /// The baseline prevents already-present host clipboard contents from being reported by
    /// `poll_change` on startup; an explicit `read_format` can still fetch them on demand. On
    /// non-Windows targets `dry_run` is forced on.
    pub fn new() -> Self {
        let initial_seq = Self::os_sequence_number();
        Self {
            dry_run: !cfg!(windows),
            // Baseline current OS sequence on startup so connecting doesn't immediately blast
            // pre-existing host clipboard secrets until the user actually copies something new
            // (explicit `ClipboardRequest` can still pull current contents on demand).
            last_observed_seq: initial_seq,
            last_written_seq: None,
            last_written_hash: None,
            dry_run_slot: None,
            dry_run_seq: 0,
        }
    }

    /// Sets `dry_run` mode and returns the updated manager, forcing it on for non-Windows targets.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run || !cfg!(windows);
        self
    }

    /// Enables or disables `dry_run` mode, forcing it on for non-Windows targets.
    ///
    /// Turning `dry_run` off re-baselines `last_observed_seq` to the current OS sequence number so
    /// clipboard changes made while dry-run was active are not emitted afterwards.
    pub fn set_dry_run(&mut self, dry_run: bool) {
        self.dry_run = dry_run || !cfg!(windows);
        if !self.dry_run {
            self.last_observed_seq = Self::os_sequence_number();
        }
    }

    /// Returns whether the manager is operating in `dry_run` mode.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Returns the OS clipboard sequence number recorded after the last `write_payload`.
    pub fn last_written_seq(&self) -> Option<u32> {
        self.last_written_seq
    }

    /// Returns the Win32 clipboard sequence number, or `0` on non-Windows targets.
    fn os_sequence_number() -> u32 {
        #[cfg(windows)]
        // SAFETY: `GetClipboardSequenceNumber` takes no arguments and has no safety preconditions.
        unsafe {
            windows::Win32::System::DataExchange::GetClipboardSequenceNumber()
        }
        #[cfg(not(windows))]
        {
            0
        }
    }

    /// Simulates a local host clipboard copy in `dry_run` mode (for cross-platform unit tests).
    ///
    /// Increments `dry_run_seq` (skipping 0 by clamping to 1) and stores `payload` in the
    /// in-memory slot so the next `poll_change` reports it. The real OS clipboard is not touched.
    pub fn simulate_local_copy_dry_run(&mut self, payload: ClipboardPayload) {
        self.dry_run_seq = self.dry_run_seq.wrapping_add(1).max(1);
        self.dry_run_slot = Some(payload);
    }

    /// Writes a remote `ClipboardPayload` onto the local Windows OS clipboard and records its
    /// post-write sequence number + SHA-256 content hash so `poll_change()` will never echo it back.
    ///
    /// Validation runs before any clipboard mutation in both real and `dry_run` modes: returns
    /// [`ClipboardError::PayloadTooLarge`] when [`clipboard_payload_byte_len`] exceeds
    /// [`MAX_CLIPBOARD_SYNC_BYTES`], [`ClipboardError::UnsupportedPayload`] for a
    /// `FileDropOffer` (file transfer is not implemented), and [`ClipboardError::InvalidImage`]
    /// when PNG chunk structure, CRCs, or image data are invalid or the PNG is an animated APNG.
    /// Rejected payloads preserve the previous clipboard contents. In `dry_run` mode a valid
    /// payload is only stored in memory and the simulated sequence/hash are recorded.
    ///
    /// On Windows, a write that had to clear the clipboard before failing still returns the
    /// original error after a best-effort restore, but first rebases the observation baseline to
    /// the restore's sequence number (see `apply_write_outcome`) so the restored
    /// contents are not echoed back to the controller as a new local copy.
    pub fn write_payload(&mut self, payload: &ClipboardPayload) -> Result<(), ClipboardError> {
        validate_writable_payload(payload)?;
        let digest = hash_clipboard_payload(payload);

        if self.dry_run {
            self.dry_run_seq = self.dry_run_seq.wrapping_add(1).max(1);
            self.dry_run_slot = Some(payload.clone());
            self.last_observed_seq = self.dry_run_seq;
            self.last_written_seq = Some(self.dry_run_seq);
            self.last_written_hash = Some(digest);
            return Ok(());
        }

        #[cfg(windows)]
        {
            let outcome = win32_clip::write_os_clipboard(payload);
            self.apply_write_outcome(outcome, digest)
        }
        #[cfg(not(windows))]
        {
            Ok(())
        }
    }

    /// Applies the outcome of a prepared OS clipboard write to the echo-suppression baseline.
    ///
    /// - [`ClipboardWriteOutcome::Written`]: records the post-write sequence number and payload
    ///   digest so `poll_change` skips the write's own echo.
    /// - [`ClipboardWriteOutcome::RestoreAttempted`]: the clipboard was emptied, the primary
    ///   commit failed, and a best-effort restore ran. The baseline is rebased to the sequence
    ///   number sampled while the restore still held the clipboard lock, so the restore's own
    ///   sequence bump is not reported as a local copy. The previous remote-write markers are
    ///   cleared so a later genuine local copy of the same content is not suppressed by the
    ///   digest check. The original commit error is returned unchanged.
    /// - [`ClipboardWriteOutcome::Untouched`]: the system clipboard was not modified; the
    ///   baseline is unchanged and the original error is returned.
    #[cfg(any(windows, test))]
    fn apply_write_outcome(
        &mut self,
        outcome: ClipboardWriteOutcome,
        digest: [u8; 32],
    ) -> Result<(), ClipboardError> {
        match outcome {
            ClipboardWriteOutcome::Written { sequence } => {
                self.last_observed_seq = sequence;
                self.last_written_seq = Some(sequence);
                self.last_written_hash = Some(digest);
                Ok(())
            }
            ClipboardWriteOutcome::RestoreAttempted {
                error,
                post_restore_sequence,
            } => {
                // A zero sequence number means the platform could not report one; keeping the
                // previous baseline is safer than rebasing to zero, which would let the next
                // poll report the restored contents as a fresh local copy.
                if post_restore_sequence != 0 {
                    self.last_observed_seq = post_restore_sequence;
                }
                self.last_written_seq = None;
                self.last_written_hash = None;
                Err(error)
            }
            ClipboardWriteOutcome::Untouched(error) => Err(error),
        }
    }

    /// Reads a specific requested `ClipboardFormatKind` from the current host clipboard.
    ///
    /// Returns `Ok(None)` when the requested format is not present. In `dry_run` mode only the
    /// stored slot is consulted, and only for `PlainText`, `Html`, and `ImagePng`; a stored
    /// `FileDropOffer` always yields `Ok(None)`.
    pub fn read_format(
        &self,
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, ClipboardError> {
        if self.dry_run {
            let matched = match (&self.dry_run_slot, format) {
                (Some(ClipboardPayload::PlainText(s)), ClipboardFormatKind::PlainText) => {
                    Some(ClipboardPayload::PlainText(s.clone()))
                }
                (Some(ClipboardPayload::Html(h)), ClipboardFormatKind::Html) => {
                    Some(ClipboardPayload::Html(h.clone()))
                }
                (Some(ClipboardPayload::ImagePng(b)), ClipboardFormatKind::ImagePng) => {
                    Some(ClipboardPayload::ImagePng(b.clone()))
                }
                _ => None,
            };
            return Ok(matched);
        }

        #[cfg(windows)]
        {
            win32_clip::read_os_clipboard_format(format)
        }
        #[cfg(not(windows))]
        {
            let _ = format;
            Ok(None)
        }
    }

    /// Polls `GetClipboardSequenceNumber()` in O(1) and returns `Some(ClipboardChange)` iff the
    /// local OS clipboard changed to new content NOT written by `write_payload`.
    ///
    /// Echo suppression has two stages: a sequence number equal to the last observed one is
    /// skipped, and a change whose sequence number or content digest matches the last remote write
    /// is ignored. A genuine local change clears the recorded digest so the user can later re-copy
    /// the same content locally. Payloads whose byte length is zero or above
    /// [`MAX_CLIPBOARD_SYNC_BYTES`] are ignored. Returns `None` on non-Windows targets.
    pub fn poll_change(&mut self) -> Option<ClipboardChange> {
        if self.dry_run {
            let sequence = self.dry_run_seq;
            let slot = self.dry_run_slot.clone();
            return self.observe_change_at_sequence(sequence, || {
                let payload = slot?;
                let format = match &payload {
                    ClipboardPayload::PlainText(_) => ClipboardFormatKind::PlainText,
                    ClipboardPayload::Html(_) => ClipboardFormatKind::Html,
                    ClipboardPayload::ImagePng(_) => ClipboardFormatKind::ImagePng,
                    ClipboardPayload::FileDropOffer { .. } => return None,
                };
                Some((vec![format], payload))
            });
        }

        #[cfg(windows)]
        {
            let sequence = Self::os_sequence_number();
            self.observe_change_at_sequence(sequence, || {
                win32_clip::read_os_best_payload().ok().flatten()
            })
        }

        #[cfg(not(windows))]
        {
            None
        }
    }

    /// Applies one observed clipboard sequence number and lazily read payload to the
    /// echo-suppression state, returning a [`ClipboardChange`] only for genuine local changes.
    ///
    /// `read_payload` is called only when `sequence` is nonzero, differs from the last observed
    /// sequence, and is not the sequence recorded for the last successful remote write. Its
    /// `(formats, payload)` result is then filtered by the payload byte limit and the digest of
    /// the last remote write.
    fn observe_change_at_sequence(
        &mut self,
        sequence: u32,
        read_payload: impl FnOnce() -> Option<(Vec<ClipboardFormatKind>, ClipboardPayload)>,
    ) -> Option<ClipboardChange> {
        if sequence == 0 || sequence == self.last_observed_seq {
            return None;
        }
        self.last_observed_seq = sequence;
        if Some(sequence) == self.last_written_seq {
            return None;
        }
        let (formats, payload) = read_payload()?;
        let byte_len = clipboard_payload_byte_len(&payload);
        if byte_len == 0 || byte_len > MAX_CLIPBOARD_SYNC_BYTES {
            return None;
        }
        let digest = hash_clipboard_payload(&payload);
        if Some(digest) == self.last_written_hash {
            return None;
        }
        // Genuine local clipboard edit: clear previous remote write hash so the user can later
        // re-copy that earlier text locally if they want.
        self.last_written_hash = None;
        Some(ClipboardChange {
            sequence: sequence as u64,
            formats,
            byte_len: byte_len as u64,
            payload,
        })
    }
}

#[cfg(windows)]
mod win32_clip {
    //! Windows-only Win32 clipboard backend used by the parent module's `WinClipboardManager`.
    //!
    //! Functions that access clipboard data require the calling thread to hold the clipboard lock
    //! acquired by `ClipboardLockGuard` with bounded retries. Read-only paths open with a NULL
    //! owner; write and restore paths open with the calling thread's hidden message-only owner
    //! window so `EmptyClipboard` + `SetClipboardData` have a real clipboard owner.

    use std::cell::RefCell;
    use std::sync::OnceLock;
    use std::time::Duration;

    use prismadesk_proto::{ClipboardFormatKind, ClipboardPayload};
    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, RegisterClassExW,
        WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSEXW,
    };
    use windows::core::PCWSTR;

    use super::{
        ClipboardError, ClipboardSink, ClipboardWriteFormat, ClipboardWriteOutcome,
        MAX_CLIPBOARD_SYNC_BYTES, PNG_SIGNATURE, SNAPSHOT_BUDGET, cf_dib_to_rgba,
        encode_rgba_to_png, execute_prepared_write, prepare_clipboard_write,
        snapshot_formats_within_budget, unwrap_cf_html_fragment,
    };

    /// Win32 `CF_DIB` clipboard format id (device-independent bitmap).
    const CF_DIB_FMT: u32 = 8;
    /// Win32 `CF_UNICODETEXT` clipboard format id (UTF-16LE text with a NUL terminator).
    const CF_UNICODETEXT_FMT: u32 = 13;

    /// Returns the lazily registered format id for `"HTML Format"` (`CF_HTML`), cached for the
    /// lifetime of the process.
    fn html_clipboard_format() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| {
            let wide: Vec<u16> = "HTML Format\0".encode_utf16().collect();
            // SAFETY: `wide` is a NUL-terminated UTF-16 buffer alive for the duration of the call.
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        })
    }

    /// Returns the lazily registered format id for `"PNG"`, cached for the lifetime of the process.
    fn png_clipboard_format() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        *FMT.get_or_init(|| {
            let wide: Vec<u16> = "PNG\0".encode_utf16().collect();
            // SAFETY: `wide` is a NUL-terminated UTF-16 buffer alive for the duration of the call.
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        })
    }

    /// NUL-terminated UTF-16 window class name `PrismaDeskClipboardOwner` for the hidden
    /// clipboard-owner window.
    const CLIPBOARD_OWNER_CLASS: &[u16] = &[
        b'P' as u16,
        b'r' as u16,
        b'i' as u16,
        b's' as u16,
        b'm' as u16,
        b'a' as u16,
        b'D' as u16,
        b'e' as u16,
        b's' as u16,
        b'k' as u16,
        b'C' as u16,
        b'l' as u16,
        b'i' as u16,
        b'p' as u16,
        b'b' as u16,
        b'o' as u16,
        b'a' as u16,
        b'r' as u16,
        b'd' as u16,
        b'O' as u16,
        b'w' as u16,
        b'n' as u16,
        b'e' as u16,
        b'r' as u16,
        0,
    ];

    /// Window procedure for the hidden clipboard-owner window.
    ///
    /// Defers every message to `DefWindowProcW`; the window is never shown and exists only so
    /// `OpenClipboard` can associate writes and restores with a real window of this thread.
    unsafe extern "system" fn clipboard_owner_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: forwarding the exact message arguments received from the window manager.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Registers the clipboard-owner window class once per process.
    fn ensure_clipboard_owner_class_registered() {
        static REGISTERED: OnceLock<()> = OnceLock::new();
        REGISTERED.get_or_init(|| {
            // SAFETY: `GetModuleHandleW(None)` returns the current module handle or a default
            // handle, and `WNDCLASSEXW` only references a static UTF-16 class name and
            // `clipboard_owner_wnd_proc`. Registration errors are ignored here because window
            // creation reports failure to the caller afterwards.
            unsafe {
                let hinstance = GetModuleHandleW(None).unwrap_or_default();
                let class = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(clipboard_owner_wnd_proc),
                    hInstance: hinstance.into(),
                    lpszClassName: PCWSTR(CLIPBOARD_OWNER_CLASS.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassExW(&class);
            }
        });
    }

    /// Creates a hidden message-only window on the calling thread for use as a clipboard owner.
    ///
    /// The window is never shown and needs no message loop to exist or to own clipboard data.
    fn create_clipboard_owner_window() -> Result<HWND, ClipboardError> {
        ensure_clipboard_owner_class_registered();
        // SAFETY: the class name is a static NUL-terminated UTF-16 string, the instance is a
        // plain module handle, and `HWND_MESSAGE` creates a message-only window that is never
        // displayed. The window stays alive until `ClipboardOwnerWindow::drop` destroys it on
        // this same thread.
        let created = unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(CLIPBOARD_OWNER_CLASS.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance.into()),
                None,
            )
        };
        match created {
            Ok(hwnd) if !hwnd.0.is_null() => Ok(hwnd),
            Ok(_) => Err(ClipboardError::Platform(
                "clipboard owner window creation returned a null handle".into(),
            )),
            Err(error) => Err(ClipboardError::Platform(format!(
                "clipboard owner window creation failed: {error}"
            ))),
        }
    }

    /// Hidden message-only window owned by the thread that created it.
    struct ClipboardOwnerWindow(HWND);

    impl Drop for ClipboardOwnerWindow {
        fn drop(&mut self) {
            // SAFETY: the window was created by `CreateWindowExW` on this thread and
            // `DestroyWindow` runs on the creating thread when the thread-local owner is
            // dropped at thread exit.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    thread_local! {
        /// Per-thread clipboard owner window, created lazily on the first write and destroyed
        /// when the thread exits. The handle is not shared across threads: it must be a window
        /// of the thread calling `OpenClipboard`, and owner messages are delivered to that
        /// window's creating thread.
        static CLIPBOARD_OWNER_WINDOW: RefCell<Option<ClipboardOwnerWindow>> =
            const { RefCell::new(None) };
    }

    /// Returns the calling thread's hidden clipboard-owner window, creating it on first use.
    fn clipboard_owner_window() -> Result<HWND, ClipboardError> {
        CLIPBOARD_OWNER_WINDOW.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(owner) = slot.as_ref() {
                return Ok(owner.0);
            }
            let hwnd = create_clipboard_owner_window()?;
            *slot = Some(ClipboardOwnerWindow(hwnd));
            Ok(hwnd)
        })
    }

    /// RAII guard for the thread-owned clipboard lock; closes it on drop.
    struct ClipboardLockGuard;

    impl ClipboardLockGuard {
        /// Opens the clipboard for reading with bounded retries, sleeping 1, 2, 4, 8, 15 and
        /// 25 ms between attempts and making one final attempt afterwards.
        ///
        /// Blocks the calling thread for up to about 55 ms of sleeps when another process holds
        /// the clipboard, then returns [`ClipboardError::OpenBusy`] if every attempt fails.
        fn open_read_with_backoff() -> Result<Self, ClipboardError> {
            Self::open_with_owner_with_backoff(None)
        }

        /// Opens the clipboard for writing with the calling thread's hidden owner window.
        ///
        /// Microsoft's `OpenClipboard` and `SetClipboardData` documentation states that opening
        /// with a NULL owner and calling `EmptyClipboard` sets the clipboard owner to NULL,
        /// which makes `SetClipboardData` fail. Obtaining a real owner window before opening
        /// keeps every `EmptyClipboard` + `SetClipboardData` pair (primary write and restore)
        /// associated with a window of this thread. If the window cannot be created the write
        /// fails with [`ClipboardError::Platform`] before the clipboard is opened or cleared;
        /// this function never falls back to a NULL owner.
        fn open_write_with_backoff() -> Result<Self, ClipboardError> {
            let owner = clipboard_owner_window()?;
            Self::open_with_owner_with_backoff(Some(owner))
        }

        /// Retries `OpenClipboard(owner)` with the shared backoff schedule.
        fn open_with_owner_with_backoff(owner: Option<HWND>) -> Result<Self, ClipboardError> {
            const BACKOFF_MS: [u64; 6] = [1, 2, 4, 8, 15, 25];
            for &wait_ms in &BACKOFF_MS {
                // SAFETY: `owner` is either NULL or a live window created on this thread by
                // `clipboard_owner_window`; no pointer arguments are passed.
                if unsafe { OpenClipboard(owner) }.is_ok() {
                    return Ok(Self);
                }
                std::thread::sleep(Duration::from_millis(wait_ms));
            }
            // SAFETY: same as above.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(Self);
            }
            Err(ClipboardError::OpenBusy)
        }
    }

    impl Drop for ClipboardLockGuard {
        fn drop(&mut self) {
            // SAFETY: the guard exists only while this thread owns the open clipboard.
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    /// A format id and moveable global-memory block prepared before the clipboard is opened.
    ///
    /// Dropping the block before it is handed to `SetClipboardData` frees the allocation, so a
    /// preparation failure or an aborted commit never leaks global memory.
    struct PreparedClipboardBlock {
        format_id: u32,
        hglobal: Option<HGLOBAL>,
    }

    impl Drop for PreparedClipboardBlock {
        fn drop(&mut self) {
            if let Some(hglobal) = self.hglobal.take() {
                // SAFETY: `hglobal` was allocated by `GlobalAlloc` and never transferred to
                // `SetClipboardData`; freeing it releases the prepared block exactly once.
                unsafe {
                    let _ = GlobalFree(Some(hglobal));
                }
            }
        }
    }

    /// Allocates a moveable global-memory block containing `bytes` for an existing format id.
    ///
    /// The returned block owns the allocation until it is committed or dropped. No clipboard
    /// handle obtained from `GetClipboardData` is ever transferred into this owner.
    fn prepare_raw_clipboard_block(
        format_id: u32,
        bytes: &[u8],
    ) -> Result<PreparedClipboardBlock, ClipboardError> {
        if format_id == 0 {
            return Err(ClipboardError::Platform(
                "invalid clipboard format id 0".into(),
            ));
        }
        // SAFETY: the allocated HGLOBAL is locked, filled within its `bytes.len()` bounds, and
        // unlocked before returning; ownership moves into `PreparedClipboardBlock`.
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))
                .map_err(|e| ClipboardError::Platform(format!("GlobalAlloc: {e}")))?;
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return Err(ClipboardError::Platform("GlobalLock returned null".into()));
            }
            if !bytes.is_empty() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            }
            let _ = GlobalUnlock(hglobal);
            Ok(PreparedClipboardBlock {
                format_id,
                hglobal: Some(hglobal),
            })
        }
    }

    /// Resolves `format` to a Win32 format id and allocates a moveable global-memory block
    /// containing `bytes`, without opening or mutating the clipboard.
    ///
    /// A zero format id (failed registration) or a failed allocation returns
    /// [`ClipboardError::Platform`] and leaves the clipboard untouched.
    fn prepare_raw_clipboard_bytes(
        format: ClipboardWriteFormat,
        bytes: &[u8],
    ) -> Result<PreparedClipboardBlock, ClipboardError> {
        let format_id = match format {
            ClipboardWriteFormat::UnicodeText => CF_UNICODETEXT_FMT,
            ClipboardWriteFormat::Html => html_clipboard_format(),
            ClipboardWriteFormat::Png => png_clipboard_format(),
            ClipboardWriteFormat::Dib => CF_DIB_FMT,
        };
        prepare_raw_clipboard_block(format_id, bytes)
    }

    /// Transfers one process-owned block to the clipboard, or frees it on failure.
    ///
    /// The caller must hold the open clipboard lock. `SetClipboardData` owns the block after
    /// success; after failure `PreparedClipboardBlock::drop` releases it exactly once.
    fn commit_prepared_clipboard_block(
        mut prepared: PreparedClipboardBlock,
    ) -> Result<(), ClipboardError> {
        let format_id = prepared.format_id;
        let hglobal = prepared.hglobal.take().ok_or_else(|| {
            ClipboardError::Platform("prepared clipboard block missing handle".into())
        })?;
        // SAFETY: the caller holds the clipboard open. Success transfers `hglobal` ownership to
        // the system; failure restores it to the RAII owner so it is freed without a double free.
        match unsafe { SetClipboardData(format_id, Some(HANDLE(hglobal.0))) } {
            Ok(_) => Ok(()),
            Err(err) => {
                prepared.hglobal = Some(hglobal);
                Err(ClipboardError::Platform(format!(
                    "SetClipboardData(fmt={format_id}): {err}"
                )))
            }
        }
    }

    /// Process-owned bytes copied from the clipboard before a destructive write.
    #[derive(Default)]
    struct ClipboardSnapshot {
        entries: Vec<(u32, Vec<u8>)>,
    }

    /// Returns whether a standard clipboard format is flat global memory rather than a direct
    /// handle or a structure containing nested handles that `EmptyClipboard` would invalidate.
    fn can_snapshot_as_global_memory(format_id: u32) -> bool {
        // CF_BITMAP, CF_METAFILEPICT, CF_PALETTE, CF_ENHMETAFILE, CF_OWNERDISPLAY,
        // CF_DSPBITMAP, CF_DSPMETAFILEPICT, and CF_DSPENHMETAFILE respectively.
        if matches!(
            format_id,
            2 | 3 | 9 | 14 | 0x0080 | 0x0082 | 0x0083 | 0x008e
        ) {
            return false;
        }
        // CF_PRIVATEFIRST..=CF_PRIVATELAST and CF_GDIOBJFIRST..=CF_GDIOBJLAST hold private or
        // GDI handles, not guaranteed flat global memory.
        !(0x0200..=0x03ff).contains(&format_id)
    }

    /// Copies one system-owned flat clipboard handle into process memory without taking
    /// ownership.
    ///
    /// Only called for format ids accepted by [`can_snapshot_as_global_memory`]. Returns `None`
    /// when the format is unreadable, null, empty or unsized, cannot be locked, or is larger
    /// than `remaining_bytes`.
    fn read_snapshot_format(format_id: u32, remaining_bytes: usize) -> Option<Vec<u8>> {
        // SAFETY: the caller holds the clipboard open. The system-owned handle is only sized,
        // locked, and copied; it is never freed or passed to SetClipboardData.
        unsafe {
            let handle = match GetClipboardData(format_id) {
                Ok(handle) if !handle.0.is_null() => handle,
                Ok(_) => {
                    tracing::debug!(format_id, "skipping null clipboard snapshot handle");
                    return None;
                }
                Err(error) => {
                    tracing::debug!(format_id, %error, "skipping unreadable clipboard format");
                    return None;
                }
            };
            let hglobal = HGLOBAL(handle.0);
            let size = GlobalSize(hglobal);
            if size == 0 {
                tracing::debug!(format_id, "skipping empty or unsized clipboard format");
                return None;
            }
            if size > remaining_bytes {
                tracing::debug!(
                    format_id,
                    size,
                    remaining_bytes,
                    "skipping clipboard format that exceeds the snapshot budget"
                );
                return None;
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                tracing::debug!(format_id, "skipping clipboard format that cannot be locked");
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
            let _ = GlobalUnlock(hglobal);
            Some(bytes)
        }
    }

    /// Enumerates the open clipboard once and stores a bounded best-effort snapshot.
    ///
    /// Applies [`SNAPSHOT_BUDGET`] (256 stored entries, 512 examined formats, 256 read attempts,
    /// and 64 MiB copied bytes): enumeration stops as soon as any limit is reached, and formats
    /// that are non-flat, unreadable, empty, or larger than the remaining byte budget are
    /// skipped. Every Win32 call here (`EnumClipboardFormats` and `GetClipboardData`, which can
    /// render delayed-render formats on demand) is synchronous and has no wall-clock guarantee;
    /// the budgets bound call counts, not elapsed time.
    fn snapshot_locked_clipboard() -> ClipboardSnapshot {
        let entries = snapshot_formats_within_budget(
            SNAPSHOT_BUDGET,
            // SAFETY: the caller holds the clipboard open (via `Win32ClipboardSink`);
            // enumeration starts at zero and each subsequent call receives the previous format
            // id. Zero ends the best-effort enumeration.
            |previous| unsafe { EnumClipboardFormats(previous) },
            |format_id| {
                let readable = can_snapshot_as_global_memory(format_id);
                if !readable {
                    tracing::debug!(format_id, "skipping non-flat clipboard snapshot format");
                }
                readable
            },
            read_snapshot_format,
        );
        ClipboardSnapshot { entries }
    }

    /// Copies the raw bytes of clipboard `format` into a `Vec`, or returns `Ok(None)` if the
    /// format is absent, its handle is null, or the block is empty or cannot be locked.
    ///
    /// The caller must already hold the clipboard lock. Blocks larger than four times
    /// [`MAX_CLIPBOARD_SYNC_BYTES`] are rejected with [`ClipboardError::PayloadTooLarge`] before
    /// copying; returned bytes include any trailing global-allocator padding.
    fn get_raw_clipboard_bytes(format: u32) -> Result<Option<Vec<u8>>, ClipboardError> {
        // SAFETY: `IsClipboardFormatAvailable` only reads the format id `format`.
        if format == 0 || unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            return Ok(None);
        }
        // SAFETY: the caller holds the clipboard lock, so the returned handle stays valid; the
        // size is checked before dereferencing and GlobalLock/GlobalUnlock are paired.
        unsafe {
            let Ok(handle) = GetClipboardData(format) else {
                return Ok(None);
            };
            if handle.0.is_null() {
                return Ok(None);
            }
            let hglobal = HGLOBAL(handle.0);
            let size = GlobalSize(hglobal);
            if size == 0 {
                return Ok(None);
            }
            if size > MAX_CLIPBOARD_SYNC_BYTES * 4 {
                return Err(ClipboardError::PayloadTooLarge(size));
            }
            let ptr = GlobalLock(hglobal);
            if ptr.is_null() {
                return Ok(None);
            }
            let slice = std::slice::from_raw_parts(ptr as *const u8, size);
            let out = slice.to_vec();
            let _ = GlobalUnlock(hglobal);
            Ok(Some(out))
        }
    }

    /// Win32 clipboard sink used by [`write_os_clipboard`].
    ///
    /// `prepare` resolves format ids and allocates global-memory blocks without opening the
    /// clipboard. `snapshot` acquires the clipboard lock with bounded backoff and the calling
    /// thread's hidden owner window, and returns an error before `clear` if either cannot be
    /// obtained; `clear`, the primary commit, any recovery, and both sequence-number samples
    /// reuse that owner-window lock to avoid an interleaved clipboard edit.
    struct Win32ClipboardSink {
        guard: Option<ClipboardLockGuard>,
    }

    impl Win32ClipboardSink {
        fn new() -> Self {
            Self { guard: None }
        }

        fn ensure_open(&mut self) -> Result<(), ClipboardError> {
            if self.guard.is_none() {
                self.guard = Some(ClipboardLockGuard::open_write_with_backoff()?);
            }
            Ok(())
        }
    }

    impl ClipboardSink for Win32ClipboardSink {
        type Prepared = PreparedClipboardBlock;
        type Snapshot = ClipboardSnapshot;

        fn prepare(
            &mut self,
            format: ClipboardWriteFormat,
            bytes: &[u8],
        ) -> Result<PreparedClipboardBlock, ClipboardError> {
            prepare_raw_clipboard_bytes(format, bytes)
        }

        fn snapshot(&mut self) -> Result<ClipboardSnapshot, ClipboardError> {
            self.ensure_open()?;
            Ok(snapshot_locked_clipboard())
        }

        fn restore(&mut self, snapshot: ClipboardSnapshot) {
            if let Err(error) = self.ensure_open() {
                tracing::warn!(%error, "clipboard recovery could not open the clipboard");
                return;
            }
            // SAFETY: `ensure_open` succeeded and the guard remains held for every recovery
            // allocation and SetClipboardData call below.
            if let Err(error) = unsafe { EmptyClipboard() } {
                tracing::warn!(%error, "clipboard recovery could not empty the clipboard");
                return;
            }
            for (format_id, bytes) in snapshot.entries {
                let prepared = match prepare_raw_clipboard_block(format_id, &bytes) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        tracing::warn!(format_id, %error, "clipboard recovery allocation failed");
                        continue;
                    }
                };
                if let Err(error) = commit_prepared_clipboard_block(prepared) {
                    tracing::warn!(format_id, %error, "clipboard recovery commit failed");
                }
            }
        }

        fn clear(&mut self) -> Result<(), ClipboardError> {
            self.ensure_open()?;
            // SAFETY: `self.guard` keeps the clipboard open until the sink is dropped after every
            // commit completes.
            unsafe {
                EmptyClipboard()
                    .map_err(|e| ClipboardError::Platform(format!("EmptyClipboard: {e}")))
            }
        }

        fn commit(&mut self, prepared: PreparedClipboardBlock) -> Result<(), ClipboardError> {
            commit_prepared_clipboard_block(prepared)
        }

        fn observed_sequence(&mut self) -> u32 {
            // Called only after `clear` succeeded, while `self.guard` keeps the clipboard
            // locked, so no other process can modify the clipboard before the number is read.
            super::WinClipboardManager::os_sequence_number()
        }
    }

    /// Replaces the OS clipboard contents with `payload` and reports which write state was
    /// reached.
    ///
    /// Validates `payload` and prepares every format (format ids and moveable global-memory
    /// blocks) before opening the clipboard, so an unsupported `FileDropOffer`, an invalid or
    /// animated `ImagePng`, an oversized payload, or a preparation failure returns
    /// [`ClipboardWriteOutcome::Untouched`] without clearing the existing contents. APNG and the
    /// existing payload/decoded-image safety limits remain explicit restrictions; this does not
    /// claim support for every valid PNG.
    ///
    /// After preparation, one bounded snapshot copies readable flat global-memory formats into
    /// process-owned bytes while holding the clipboard lock opened with the calling thread's
    /// hidden owner window. The clipboard is then emptied and committed: `PlainText` as
    /// `CF_UNICODETEXT` (UTF-16LE + NUL); `Html` as `"HTML Format"` plus a plain UTF-16
    /// fallback; `ImagePng` as `"PNG"` plus a synthesized `CF_DIB` when the PNG decodes. A
    /// successful primary commit returns [`ClipboardWriteOutcome::Written`].
    ///
    /// If the primary `SetClipboardData` fails, recovery empties the clipboard again and
    /// installs newly allocated blocks in snapshot enumeration order while the same
    /// owner-window lock is still held; the outcome is
    /// [`ClipboardWriteOutcome::RestoreAttempted`] with the original error and the sequence
    /// number sampled before the lock is released. Recovery failures are logged and never
    /// replace that error.
    ///
    /// The snapshot is capped at 64 MiB, 256 stored formats, 512 examined formats, and 256 read
    /// attempts; enumeration stops as soon as any limit is reached. Unreadable formats, formats
    /// with direct or nested non-flat handles, private/GDI handles, and formats that do not fit
    /// the remaining budget or limits are skipped and cannot be restored. These Win32 calls are
    /// synchronous and have no wall-clock guarantee against delayed-render formats. If the
    /// snapshot cannot open the clipboard (including when the owner window cannot be created),
    /// the write fails as untouched before clearing. If `EmptyClipboard` itself fails, the
    /// existing contents stay intact and the outcome is untouched. Fallback preparation and
    /// `SetClipboardData` failures are ignored and do not trigger recovery.
    pub fn write_os_clipboard(payload: &ClipboardPayload) -> ClipboardWriteOutcome {
        let prepared = match prepare_clipboard_write(payload) {
            Ok(prepared) => prepared,
            Err(error) => return ClipboardWriteOutcome::Untouched(error),
        };
        let mut sink = Win32ClipboardSink::new();
        execute_prepared_write(&prepared, &mut sink)
    }

    /// Decodes UTF-16LE clipboard data into a string, stopping at the first NUL code unit.
    ///
    /// An odd trailing byte is ignored and invalid surrogate pairs are replaced lossily.
    fn decode_unicode_bytes(raw: &[u8]) -> String {
        let u16_len = raw.len() / 2;
        let mut units = Vec::with_capacity(u16_len);
        for chunk in raw.chunks_exact(2) {
            let ch = u16::from_le_bytes([chunk[0], chunk[1]]);
            if ch == 0 {
                break;
            }
            units.push(ch);
        }
        String::from_utf16_lossy(&units)
    }

    /// Reads and converts `format` while the caller already holds the clipboard lock.
    ///
    /// Enforces [`MAX_CLIPBOARD_SYNC_BYTES`] on the decoded payload. For images the `"PNG"` format
    /// is preferred and trimmed to the end of its `IEND` chunk; otherwise `CF_DIB` is decoded to
    /// RGBA and re-encoded as PNG.
    fn read_locked_format(
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, ClipboardError> {
        match format {
            ClipboardFormatKind::PlainText => {
                let Some(raw) = get_raw_clipboard_bytes(CF_UNICODETEXT_FMT)? else {
                    return Ok(None);
                };
                let s = decode_unicode_bytes(&raw);
                if s.len() > MAX_CLIPBOARD_SYNC_BYTES {
                    return Err(ClipboardError::PayloadTooLarge(s.len()));
                }
                Ok(Some(ClipboardPayload::PlainText(s)))
            }
            ClipboardFormatKind::Html => {
                let Some(raw) = get_raw_clipboard_bytes(html_clipboard_format())? else {
                    return Ok(None);
                };
                let frag = unwrap_cf_html_fragment(&raw);
                if frag.len() > MAX_CLIPBOARD_SYNC_BYTES {
                    return Err(ClipboardError::PayloadTooLarge(frag.len()));
                }
                Ok(Some(ClipboardPayload::Html(frag)))
            }
            ClipboardFormatKind::ImagePng => {
                if let Some(mut raw_png) = get_raw_clipboard_bytes(png_clipboard_format())?
                    && raw_png.len() >= 8
                    && raw_png[..8] == PNG_SIGNATURE
                {
                    // Trim any trailing GlobalAlloc zero-padding past IEND chunk
                    if let Some(iend_end) = find_png_iend_end(&raw_png) {
                        raw_png.truncate(iend_end);
                    }
                    if raw_png.len() > MAX_CLIPBOARD_SYNC_BYTES {
                        return Err(ClipboardError::PayloadTooLarge(raw_png.len()));
                    }
                    return Ok(Some(ClipboardPayload::ImagePng(raw_png)));
                }
                if let Some(raw_dib) = get_raw_clipboard_bytes(CF_DIB_FMT)?
                    && let Some((w, h, rgba)) = cf_dib_to_rgba(&raw_dib)
                {
                    let png = encode_rgba_to_png(w, h, &rgba)?;
                    if png.len() > MAX_CLIPBOARD_SYNC_BYTES {
                        return Err(ClipboardError::PayloadTooLarge(png.len()));
                    }
                    return Ok(Some(ClipboardPayload::ImagePng(png)));
                }
                Ok(None)
            }
        }
    }

    /// Scans PNG chunks and returns the byte offset just past the `IEND` chunk, or `None` if the
    /// buffer is malformed or lacks `IEND`.
    fn find_png_iend_end(png: &[u8]) -> Option<usize> {
        if png.len() < 8 || png[..8] != PNG_SIGNATURE {
            return None;
        }
        let mut pos = 8usize;
        while pos + 12 <= png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().ok()?) as usize;
            let ctype = &png[pos + 4..pos + 8];
            let next = pos.checked_add(12)?.checked_add(len)?;
            if next > png.len() {
                return None;
            }
            if ctype == b"IEND" {
                return Some(next);
            }
            pos = next;
        }
        None
    }

    /// Opens the OS clipboard with backoff and reads one `format`.
    ///
    /// Blocks the calling thread for the retry backoff while another process holds the clipboard.
    pub fn read_os_clipboard_format(
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, ClipboardError> {
        let _guard = ClipboardLockGuard::open_read_with_backoff()?;
        read_locked_format(format)
    }

    /// Opens the OS clipboard with backoff and reads the best available payload for automatic
    /// synchronization.
    ///
    /// Returns the advertised formats in `PlainText`, `Html`, `ImagePng` order together with the
    /// chosen payload, or `Ok(None)` when no supported format is present or readable. An image is
    /// preferred when the clipboard has an image but no text; otherwise text is preferred, then
    /// HTML, then images.
    pub fn read_os_best_payload()
    -> Result<Option<(Vec<ClipboardFormatKind>, ClipboardPayload)>, ClipboardError> {
        let _guard = ClipboardLockGuard::open_read_with_backoff()?;
        let mut formats = Vec::new();
        // SAFETY: `IsClipboardFormatAvailable` only reads clipboard format availability.
        let has_png = unsafe { IsClipboardFormatAvailable(png_clipboard_format()) }.is_ok()
            // SAFETY: `IsClipboardFormatAvailable` only reads clipboard format availability.
            || unsafe { IsClipboardFormatAvailable(CF_DIB_FMT) }.is_ok();
        // SAFETY: `IsClipboardFormatAvailable` only reads clipboard format availability.
        let has_html = unsafe { IsClipboardFormatAvailable(html_clipboard_format()) }.is_ok();
        // SAFETY: `IsClipboardFormatAvailable` only reads clipboard format availability.
        let has_text = unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT_FMT) }.is_ok();

        if has_text {
            formats.push(ClipboardFormatKind::PlainText);
        }
        if has_html {
            formats.push(ClipboardFormatKind::Html);
        }
        if has_png {
            formats.push(ClipboardFormatKind::ImagePng);
        }
        if formats.is_empty() {
            return Ok(None);
        }

        // Prefer ImagePng if present (screenshots / copied images don't set CF_UNICODETEXT),
        // otherwise PlainText (universal across remote clients; client can request Html via ClipboardRequest).
        if has_png
            && !has_text
            && let Ok(Some(img)) = read_locked_format(ClipboardFormatKind::ImagePng)
        {
            return Ok(Some((formats, img)));
        }
        if has_text && let Ok(Some(txt)) = read_locked_format(ClipboardFormatKind::PlainText) {
            return Ok(Some((formats, txt)));
        }
        if has_html && let Ok(Some(html)) = read_locked_format(ClipboardFormatKind::Html) {
            return Ok(Some((formats, html)));
        }
        if has_png && let Ok(Some(img)) = read_locked_format(ClipboardFormatKind::ImagePng) {
            return Ok(Some((formats, img)));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds an opaque desktop-screenshot-like RGBA image: smooth wallpaper gradient, a taskbar,
    /// a title bar and a code-editor-like window with repeating rows, plus a few distinct colors.
    fn realistic_desktop_rgba(width: u32, height: u32) -> Vec<u8> {
        let w = width as usize;
        let h = height as usize;
        let mut rgba = vec![0u8; w * h * 4];
        let taskbar_top = h * 92 / 100;
        let window_left = w / 8;
        let window_right = w * 7 / 8;
        let window_top = h / 10;
        let window_bottom = h * 7 / 10;
        let title_bar_bottom = window_top + h / 24;

        for y in 0..h {
            let gy = ((y * 200) / h) as u8;
            let row = &mut rgba[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let gx = ((x * 180) / w) as u8;
                let (r, g, b) = if y >= taskbar_top {
                    let icon_slot = w / 48;
                    let in_icon = (x % icon_slot) < (icon_slot / 2)
                        && ((x / icon_slot).wrapping_mul(37) % 5 == 0);
                    if in_icon {
                        (235, 240, 250)
                    } else if y < taskbar_top + (h / 80) {
                        (32, 36, 46)
                    } else {
                        (24, 28, 38)
                    }
                } else if x >= window_left
                    && x < window_right
                    && y >= window_top
                    && y < window_bottom
                {
                    if y < title_bar_bottom {
                        (44, 52, 70)
                    } else {
                        let editor_row = (y - title_bar_bottom) / 24;
                        let line_x = (x - window_left) % 256;
                        let in_glyph = line_x < 120
                            && (editor_row * 13 + (x - window_left) / 32) % 3 == 0
                            && (y % 24) > 6
                            && (y % 24) < 16;
                        if in_glyph {
                            (190, 210, 235)
                        } else if (y % 24) < 2 {
                            (32, 38, 52)
                        } else {
                            (28, 34, 48)
                        }
                    }
                } else {
                    // Smooth desktop wallpaper gradient with a deterministic diagonal sheen.
                    let sheen = (((x + y) % 512) / 2) as u8 / 4;
                    (
                        gx.saturating_add(sheen / 2).saturating_add(20),
                        gy.saturating_add(sheen).saturating_add(30),
                        (gx / 2 + gy / 2).saturating_add(80),
                    )
                };
                let off = x * 4;
                row[off] = r;
                row[off + 1] = g;
                row[off + 2] = b;
                row[off + 3] = 255;
            }
        }
        rgba
    }

    fn sampled_pixels(width: u32, height: u32) -> Vec<(u32, u32)> {
        vec![
            (0, 0),
            (width - 1, 0),
            (0, height - 1),
            (width - 1, height - 1),
            (width / 2, height / 2),
            (width / 2, height * 95 / 100),
            (width / 8, height / 10),
            (width - 1, height / 2),
        ]
    }

    fn assert_sampled_pixels_equal(width: u32, height: u32, expected: &[u8], actual: &[u8]) {
        for (x, y) in sampled_pixels(width, height) {
            let off = ((y as usize) * (width as usize) + (x as usize)) * 4;
            assert_eq!(
                &actual[off..off + 4],
                &expected[off..off + 4],
                "pixel ({x}, {y}) mismatch"
            );
        }
    }

    #[test]
    fn encode_rgba_to_png_compresses_2k_screenshot_and_roundtrips_through_decoder() {
        let (width, height) = (2048u32, 2048u32);
        let rgba = realistic_desktop_rgba(width, height);
        let png = encode_rgba_to_png(width, height, &rgba).expect("encode 2K PNG");
        println!("2K PNG encoded to {} bytes", png.len());
        assert_eq!(&png[..8], &PNG_SIGNATURE);
        assert!(png.len() < 8 * 1024 * 1024, "2K PNG is {} bytes", png.len());
        assert!(
            png.len() < MAX_CLIPBOARD_SYNC_BYTES / 2,
            "2K PNG {} bytes should be far below the clipboard sync limit",
            png.len()
        );

        let (decoded_w, decoded_h, decoded) =
            decode_png_to_rgba(&png).expect("decode compressed PNG");
        assert_eq!((decoded_w, decoded_h), (width, height));
        assert_eq!(decoded.len(), rgba.len());
        assert_sampled_pixels_equal(width, height, &rgba, &decoded);
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn encode_rgba_to_png_compresses_4k_screenshot_and_roundtrips_sampled_pixels() {
        let (width, height) = (3840u32, 2160u32);
        let rgba = realistic_desktop_rgba(width, height);
        let png = encode_rgba_to_png(width, height, &rgba).expect("encode 4K PNG");
        println!("4K PNG encoded to {} bytes", png.len());
        assert_eq!(&png[..8], &PNG_SIGNATURE);
        assert!(
            png.len() < 8 * 1024 * 1024,
            "4K PNG is {} bytes, above the 8 MiB client payload cap",
            png.len()
        );
        assert!(
            png.len() < 4 * 1024 * 1024,
            "4K PNG {} bytes should be far below 8 MiB",
            png.len()
        );

        let (decoded_w, decoded_h, decoded) =
            decode_png_to_rgba(&png).expect("decode 4K compressed PNG");
        assert_eq!((decoded_w, decoded_h), (width, height));
        assert_eq!(decoded.len(), rgba.len());
        assert_sampled_pixels_equal(width, height, &rgba, &decoded);
    }

    #[test]
    fn compressed_png_roundtrips_through_cf_dib_and_preserves_alpha() {
        let (width, height) = (37u32, 29u32);
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.push((x * 7 + y * 3) as u8);
                rgba.push((y * 9) as u8);
                rgba.push((x * 5) as u8);
                rgba.push(if (x + y) % 7 == 0 { 128 } else { 255 });
            }
        }

        let png = encode_rgba_to_png(width, height, &rgba).expect("encode small PNG");
        let (dw, dh, decoded) = decode_png_to_rgba(&png).expect("decode small PNG");
        assert_eq!((dw, dh), (width, height));
        assert_eq!(decoded, rgba);

        let dib = rgba_to_cf_dib(width, height, &decoded).expect("encode CF_DIB");
        let (cw, ch, from_dib) = cf_dib_to_rgba(&dib).expect("decode CF_DIB");
        assert_eq!((cw, ch), (width, height));
        assert_eq!(from_dib, rgba);

        let png_from_dib = encode_rgba_to_png(cw, ch, &from_dib).expect("re-encode CF_DIB pixels");
        let (rw, rh, roundtrip) = decode_png_to_rgba(&png_from_dib).expect("decode re-encoded PNG");
        assert_eq!((rw, rh), (width, height));
        assert_eq!(roundtrip, rgba);
    }

    #[test]
    fn encode_rgba_to_png_rejects_invalid_dimensions_and_buffers() {
        assert!(matches!(
            encode_rgba_to_png(0, 1, &[]),
            Err(ClipboardError::InvalidImage(_))
        ));
        assert!(matches!(
            encode_rgba_to_png(1, 0, &[]),
            Err(ClipboardError::InvalidImage(_))
        ));
        assert!(matches!(
            encode_rgba_to_png(2, 2, &[0u8; 15]),
            Err(ClipboardError::InvalidImage(_))
        ));
        assert!(matches!(
            encode_rgba_to_png(u32::MAX, u32::MAX, &[]),
            Err(ClipboardError::InvalidImage(_))
        ));
    }

    #[test]
    fn dry_run_rejects_file_drop_offer_without_overwriting_clipboard() {
        use prismadesk_proto::DroppedFileMeta;

        let mut mgr = WinClipboardManager::new().with_dry_run(true);
        mgr.last_observed_seq = 0;
        mgr.simulate_local_copy_dry_run(ClipboardPayload::PlainText("keep me".into()));
        let offer = ClipboardPayload::FileDropOffer {
            transfer_id: 9,
            files: vec![DroppedFileMeta {
                relative_path: "notes.txt".into(),
                size_bytes: 12,
            }],
        };

        let result = mgr.write_payload(&offer);
        assert!(
            matches!(result, Err(ClipboardError::UnsupportedPayload(_))),
            "FileDropOffer must be rejected, got {result:?}"
        );
        assert_eq!(mgr.last_written_seq(), None);
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::PlainText).unwrap(),
            Some(ClipboardPayload::PlainText("keep me".into()))
        );
        let change = mgr
            .poll_change()
            .expect("preseeded local clipboard change must still be reported");
        assert_eq!(
            change.payload,
            ClipboardPayload::PlainText("keep me".into())
        );
    }

    #[test]
    fn dry_run_rejects_invalid_png_without_overwriting_clipboard() {
        let mut mgr = WinClipboardManager::new().with_dry_run(true);
        mgr.last_observed_seq = 0;
        mgr.simulate_local_copy_dry_run(ClipboardPayload::PlainText("keep me".into()));

        let result = mgr.write_payload(&ClipboardPayload::ImagePng(b"not a png".to_vec()));
        assert!(
            matches!(result, Err(ClipboardError::InvalidImage(_))),
            "invalid PNG must be rejected, got {result:?}"
        );
        assert_eq!(mgr.last_written_seq(), None);
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::PlainText).unwrap(),
            Some(ClipboardPayload::PlainText("keep me".into()))
        );
        let change = mgr
            .poll_change()
            .expect("preseeded local clipboard change must still be reported");
        assert_eq!(
            change.payload,
            ClipboardPayload::PlainText("keep me".into())
        );
    }

    /// Fake clipboard backend that records prepare, snapshot, clear, commit, and restore calls
    /// without touching the OS clipboard. `sequence` simulates `GetClipboardSequenceNumber`: it
    /// starts at 10 and increments whenever the fake clipboard is emptied or modified.
    struct FakeClipboard {
        contents: Vec<(ClipboardWriteFormat, Vec<u8>)>,
        sequence: u32,
        prepare_calls: usize,
        snapshot_calls: usize,
        clear_calls: usize,
        commit_calls: usize,
        restore_calls: usize,
        snapshot_budget: usize,
        fail_snapshot_open: bool,
        fail_prepare_on: Option<ClipboardWriteFormat>,
        fail_snapshot_on: Option<ClipboardWriteFormat>,
        fail_clear: bool,
        fail_commit_on: Option<ClipboardWriteFormat>,
        fail_restore_on: Option<ClipboardWriteFormat>,
    }

    impl FakeClipboard {
        fn with_plain_text(text: &str) -> Self {
            Self {
                contents: vec![(
                    ClipboardWriteFormat::UnicodeText,
                    utf16_nul_terminated(text),
                )],
                sequence: 10,
                prepare_calls: 0,
                snapshot_calls: 0,
                clear_calls: 0,
                commit_calls: 0,
                restore_calls: 0,
                snapshot_budget: CLIPBOARD_SNAPSHOT_MAX_BYTES,
                fail_snapshot_open: false,
                fail_prepare_on: None,
                fail_snapshot_on: None,
                fail_clear: false,
                fail_commit_on: None,
                fail_restore_on: None,
            }
        }

        fn bump_sequence(&mut self) {
            self.sequence = self.sequence.wrapping_add(1).max(1);
        }

        fn plain_text(&self) -> Option<String> {
            match self.contents.as_slice() {
                [(ClipboardWriteFormat::UnicodeText, bytes)] => {
                    let units: Vec<u16> = bytes
                        .chunks_exact(2)
                        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                        .take_while(|&unit| unit != 0)
                        .collect();
                    Some(String::from_utf16_lossy(&units))
                }
                _ => None,
            }
        }
    }

    impl ClipboardSink for FakeClipboard {
        type Prepared = (ClipboardWriteFormat, Vec<u8>);
        type Snapshot = Vec<(ClipboardWriteFormat, Vec<u8>)>;

        fn snapshot(&mut self) -> Result<Self::Snapshot, ClipboardError> {
            self.snapshot_calls += 1;
            if self.fail_snapshot_open {
                return Err(ClipboardError::OpenBusy);
            }
            let mut remaining_bytes = self.snapshot_budget;
            let mut snapshot = Vec::new();
            for &(format, ref bytes) in &self.contents {
                if self.fail_snapshot_on == Some(format) || bytes.len() > remaining_bytes {
                    continue;
                }
                if snapshot.len() >= MAX_SNAPSHOT_FORMATS {
                    break;
                }
                remaining_bytes -= bytes.len();
                snapshot.push((format, bytes.clone()));
            }
            Ok(snapshot)
        }

        fn restore(&mut self, snapshot: Self::Snapshot) {
            self.restore_calls += 1;
            self.contents.clear();
            // Mirrors the restore's `EmptyClipboard` call, which bumps the sequence number even
            // when the snapshot restores nothing.
            self.bump_sequence();
            for (format, bytes) in snapshot {
                if self.fail_restore_on != Some(format) {
                    self.contents.push((format, bytes));
                }
            }
        }

        fn prepare(
            &mut self,
            format: ClipboardWriteFormat,
            bytes: &[u8],
        ) -> Result<Self::Prepared, ClipboardError> {
            self.prepare_calls += 1;
            if self.fail_prepare_on == Some(format) {
                return Err(ClipboardError::Platform(format!(
                    "fake prepare failure for {format:?}"
                )));
            }
            Ok((format, bytes.to_vec()))
        }

        fn clear(&mut self) -> Result<(), ClipboardError> {
            self.clear_calls += 1;
            if self.fail_clear {
                return Err(ClipboardError::Platform(
                    "fake EmptyClipboard failure".into(),
                ));
            }
            self.contents.clear();
            self.bump_sequence();
            Ok(())
        }

        fn commit(&mut self, prepared: Self::Prepared) -> Result<(), ClipboardError> {
            self.commit_calls += 1;
            let (format, bytes) = prepared;
            if self.fail_commit_on == Some(format) {
                return Err(ClipboardError::Platform(format!(
                    "fake commit failure for {format:?}"
                )));
            }
            self.contents.push((format, bytes));
            self.bump_sequence();
            Ok(())
        }

        fn observed_sequence(&mut self) -> u32 {
            self.sequence
        }
    }

    fn minimal_test_png() -> Vec<u8> {
        encode_rgba_to_png(1, 1, &[12, 34, 56, 255]).expect("encode minimal PNG")
    }

    fn png_chunk_offset(png: &[u8], wanted: &[u8; 4]) -> usize {
        let mut pos = PNG_SIGNATURE.len();
        while pos + 12 <= png.len() {
            let data_len =
                u32::from_be_bytes(png[pos..pos + 4].try_into().expect("chunk length")) as usize;
            if &png[pos + 4..pos + 8] == wanted {
                return pos;
            }
            pos += 12 + data_len;
        }
        panic!("missing PNG chunk {wanted:?}");
    }

    fn rewrite_png_chunk_crc(png: &mut [u8], offset: usize) {
        let data_len =
            u32::from_be_bytes(png[offset..offset + 4].try_into().expect("chunk length")) as usize;
        let data_end = offset + 8 + data_len;
        let crc = crc32fast::hash(&png[offset + 4..data_end]);
        png[data_end..data_end + 4].copy_from_slice(&crc.to_be_bytes());
    }

    fn insert_png_chunk_before(
        png: &mut Vec<u8>,
        before: &[u8; 4],
        chunk_type: &[u8; 4],
        data: &[u8],
    ) {
        let offset = png_chunk_offset(png, before);
        let mut chunk = Vec::with_capacity(12 + data.len());
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        chunk.extend_from_slice(chunk_type);
        chunk.extend_from_slice(data);
        chunk.extend_from_slice(&[0u8; 4]);
        png.splice(offset..offset, chunk);
        rewrite_png_chunk_crc(png, offset);
    }

    fn assert_invalid_png_preserves_clipboard(png: Vec<u8>) {
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let err = write_clipboard_payload(&ClipboardPayload::ImagePng(png), &mut clipboard)
            .expect_err("invalid PNG must not reach the OS clipboard");
        assert!(matches!(err, ClipboardError::InvalidImage(_)));
        assert_eq!(clipboard.prepare_calls, 0);
        assert_eq!(clipboard.snapshot_calls, 0);
        assert_eq!(clipboard.clear_calls, 0);
        assert_eq!(clipboard.commit_calls, 0);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));
    }

    #[test]
    fn fake_clipboard_rejects_truncated_png_chunk_without_clear_or_write() {
        let mut png = minimal_test_png();
        let idat_offset = png_chunk_offset(&png, b"IDAT");
        png.truncate(idat_offset + 10);
        assert_invalid_png_preserves_clipboard(png);
    }

    #[test]
    fn fake_clipboard_rejects_png_crc_mismatch_without_clear_or_write() {
        let mut png = minimal_test_png();
        let idat_offset = png_chunk_offset(&png, b"IDAT");
        let data_len = u32::from_be_bytes(
            png[idat_offset..idat_offset + 4]
                .try_into()
                .expect("IDAT length"),
        ) as usize;
        let crc_offset = idat_offset + 8 + data_len;
        png[crc_offset] ^= 0x01;
        assert_invalid_png_preserves_clipboard(png);
    }

    #[test]
    fn fake_clipboard_rejects_png_without_iend_or_idat_without_clear_or_write() {
        let mut without_iend = minimal_test_png();
        let iend_offset = png_chunk_offset(&without_iend, b"IEND");
        without_iend.truncate(iend_offset);
        assert_invalid_png_preserves_clipboard(without_iend);

        let mut without_idat = minimal_test_png();
        let idat_offset = png_chunk_offset(&without_idat, b"IDAT");
        let data_len = u32::from_be_bytes(
            without_idat[idat_offset..idat_offset + 4]
                .try_into()
                .expect("IDAT length"),
        ) as usize;
        without_idat.drain(idat_offset..idat_offset + 12 + data_len);
        assert_invalid_png_preserves_clipboard(without_idat);
    }

    #[test]
    fn fake_clipboard_rejects_corrupt_png_idat_with_valid_crc_without_clear_or_write() {
        let mut png = minimal_test_png();
        let idat_offset = png_chunk_offset(&png, b"IDAT");
        png[idat_offset + 8] ^= 0xff;
        rewrite_png_chunk_crc(&mut png, idat_offset);
        assert_invalid_png_preserves_clipboard(png);
    }

    #[test]
    fn fake_clipboard_rejects_invalid_png_dimensions_without_clear_or_write() {
        let mut png = minimal_test_png();
        let ihdr_offset = png_chunk_offset(&png, b"IHDR");
        png[ihdr_offset + 8..ihdr_offset + 12].copy_from_slice(&0u32.to_be_bytes());
        rewrite_png_chunk_crc(&mut png, ihdr_offset);
        assert_invalid_png_preserves_clipboard(png);
    }

    #[test]
    fn fake_clipboard_rejects_animated_apng_without_clear_or_write() {
        // APNG animation control (acTL) before IDAT marks an animation even when a malformed
        // control chunk such as num_frames == 0 would be ignored by the png decoder.
        let mut with_actl = minimal_test_png();
        insert_png_chunk_before(&mut with_actl, b"IDAT", b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]);
        assert_invalid_png_preserves_clipboard(with_actl);

        let mut with_zero_frame_actl = minimal_test_png();
        insert_png_chunk_before(&mut with_zero_frame_actl, b"IDAT", b"acTL", &[0; 8]);
        assert_invalid_png_preserves_clipboard(with_zero_frame_actl);

        // A frame control chunk (fcTL) marks multi-frame APNG data even without acTL.
        let mut with_fctl = minimal_test_png();
        insert_png_chunk_before(
            &mut with_fctl,
            b"IDAT",
            b"fcTL",
            &[
                0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0,
            ],
        );
        assert_invalid_png_preserves_clipboard(with_fctl);
    }

    #[test]
    fn fake_clipboard_writes_valid_minimal_png() {
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let png = minimal_test_png();
        write_clipboard_payload(&ClipboardPayload::ImagePng(png.clone()), &mut clipboard)
            .expect("valid minimal PNG write");
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 2);
        assert_eq!(clipboard.contents[0].0, ClipboardWriteFormat::Png);
        assert_eq!(clipboard.contents[0].1, png);
        assert_eq!(clipboard.contents[1].0, ClipboardWriteFormat::Dib);
    }

    #[test]
    fn fake_clipboard_rejects_file_drop_and_invalid_png_without_clear_or_write() {
        use prismadesk_proto::DroppedFileMeta;

        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let offer = ClipboardPayload::FileDropOffer {
            transfer_id: 11,
            files: vec![DroppedFileMeta {
                relative_path: "photos/cat.png".into(),
                size_bytes: 2048,
            }],
        };
        let err = write_clipboard_payload(&offer, &mut clipboard)
            .expect_err("FileDropOffer must not reach the OS clipboard");
        assert!(matches!(err, ClipboardError::UnsupportedPayload(_)));
        assert_eq!(clipboard.prepare_calls, 0);
        assert_eq!(clipboard.snapshot_calls, 0);
        assert_eq!(clipboard.clear_calls, 0);
        assert_eq!(clipboard.commit_calls, 0);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        for bad in [
            Vec::new(),
            b"not a png".to_vec(),
            b"\x89PN".to_vec(),
            b"\x89PNG\r\n\x1a\x00garbage".to_vec(),
        ] {
            let err = write_clipboard_payload(&ClipboardPayload::ImagePng(bad), &mut clipboard)
                .expect_err("invalid PNG must not reach the OS clipboard");
            assert!(matches!(err, ClipboardError::InvalidImage(_)));
            assert_eq!(clipboard.prepare_calls, 0);
            assert_eq!(clipboard.snapshot_calls, 0);
            assert_eq!(clipboard.clear_calls, 0);
            assert_eq!(clipboard.commit_calls, 0);
            assert_eq!(clipboard.restore_calls, 0);
            assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));
        }
    }

    #[test]
    fn fake_clipboard_writes_valid_text_html_and_png() {
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        write_clipboard_payload(
            &ClipboardPayload::PlainText("hello 你好".into()),
            &mut clipboard,
        )
        .expect("plain text write");
        assert_eq!(clipboard.prepare_calls, 1);
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 1);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("hello 你好"));

        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let html = "<b>bold</b>";
        write_clipboard_payload(&ClipboardPayload::Html(html.into()), &mut clipboard)
            .expect("HTML write");
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 2);
        assert_eq!(clipboard.contents.len(), 2);
        assert_eq!(clipboard.contents[0].0, ClipboardWriteFormat::Html);
        assert_eq!(clipboard.contents[0].1, wrap_cf_html_fragment(html));
        assert_eq!(clipboard.contents[1].0, ClipboardWriteFormat::UnicodeText);
        assert_eq!(clipboard.contents[1].1, utf16_nul_terminated(html));

        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let rgba = [
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let png = encode_rgba_to_png(2, 2, &rgba).expect("encode PNG");
        write_clipboard_payload(&ClipboardPayload::ImagePng(png.clone()), &mut clipboard)
            .expect("PNG write");
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 2);
        assert_eq!(clipboard.contents[0].0, ClipboardWriteFormat::Png);
        assert_eq!(clipboard.contents[0].1, png);
        assert_eq!(clipboard.contents[1].0, ClipboardWriteFormat::Dib);
        let (w, h, decoded) = cf_dib_to_rgba(&clipboard.contents[1].1).expect("decode DIB");
        assert_eq!((w, h), (2, 2));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn fake_clipboard_propagates_primary_failure_and_ignores_fallback_failure() {
        // Primary failure now happens while preparing the format block, before the clipboard is
        // opened or cleared, so the existing clipboard contents survive.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_prepare_on = Some(ClipboardWriteFormat::Html);
        let err =
            write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
                .expect_err("primary HTML prepare failure must propagate before clear");
        assert!(matches!(err, ClipboardError::Platform(_)));
        assert_eq!(clipboard.prepare_calls, 1);
        assert_eq!(clipboard.snapshot_calls, 0);
        assert_eq!(clipboard.clear_calls, 0);
        assert_eq!(clipboard.commit_calls, 0);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        // Best-effort fallback commit failure is ignored and leaves the primary format available.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_commit_on = Some(ClipboardWriteFormat::UnicodeText);
        write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
            .expect("best-effort plain UTF-16 fallback failure must be ignored");
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 2);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.contents.len(), 1);
        assert_eq!(clipboard.contents[0].0, ClipboardWriteFormat::Html);
    }

    #[test]
    fn fake_clipboard_system_write_failure_preserves_existing_clipboard() {
        // If EmptyClipboard itself fails, the snapshot and prepared blocks are dropped and the
        // existing clipboard contents stay intact without a recovery attempt.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_clear = true;
        let err =
            write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
                .expect_err("EmptyClipboard failure must propagate");
        assert!(matches!(err, ClipboardError::Platform(_)));
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 0);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        // A primary commit failure after EmptyClipboard restores the snapshot, returns the
        // original error, and does not commit any best-effort fallback.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_commit_on = Some(ClipboardWriteFormat::Html);
        let err =
            write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
                .expect_err("primary HTML commit failure must propagate");
        assert!(matches!(err, ClipboardError::Platform(_)));
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 1);
        assert_eq!(clipboard.restore_calls, 1);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        // A fallback preparation failure is ignored like a fallback commit failure and does not
        // trigger recovery.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_prepare_on = Some(ClipboardWriteFormat::UnicodeText);
        write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
            .expect("fallback prepare failure must not abort the primary write");
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.commit_calls, 1);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.contents.len(), 1);
        assert_eq!(clipboard.contents[0].0, ClipboardWriteFormat::Html);
    }

    #[test]
    fn fake_clipboard_snapshot_skips_unreadable_and_over_budget_formats() {
        let text_bytes = utf16_nul_terminated("keep me");
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.contents = vec![
            (ClipboardWriteFormat::Png, vec![0x55; text_bytes.len() + 1]),
            (ClipboardWriteFormat::Html, b"unreadable".to_vec()),
            (ClipboardWriteFormat::UnicodeText, text_bytes.clone()),
        ];
        clipboard.snapshot_budget = text_bytes.len();
        clipboard.fail_snapshot_on = Some(ClipboardWriteFormat::Html);
        clipboard.fail_commit_on = Some(ClipboardWriteFormat::Png);

        let err = write_clipboard_payload(
            &ClipboardPayload::ImagePng(minimal_test_png()),
            &mut clipboard,
        )
        .expect_err("primary PNG commit failure must propagate");
        match err {
            ClipboardError::Platform(message) => {
                assert_eq!(message, "fake commit failure for Png")
            }
            other => panic!("snapshot or recovery error masked the primary error: {other:?}"),
        }
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.restore_calls, 1);
        assert_eq!(
            clipboard.contents,
            vec![(ClipboardWriteFormat::UnicodeText, text_bytes)],
            "only the readable format that fit the total snapshot budget is restored"
        );
    }

    #[test]
    fn fake_clipboard_snapshot_and_restore_respect_format_count_limit() {
        let entries: Vec<(ClipboardWriteFormat, Vec<u8>)> = (0..=MAX_SNAPSHOT_FORMATS)
            .map(|index| {
                (
                    ClipboardWriteFormat::UnicodeText,
                    (index as u16).to_le_bytes().to_vec(),
                )
            })
            .collect();
        let expected = entries[..MAX_SNAPSHOT_FORMATS].to_vec();
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.contents = entries;
        clipboard.fail_commit_on = Some(ClipboardWriteFormat::UnicodeText);

        let err =
            write_clipboard_payload(&ClipboardPayload::PlainText("new".into()), &mut clipboard)
                .expect_err("primary text commit failure must propagate");
        match err {
            ClipboardError::Platform(message) => {
                assert_eq!(message, "fake commit failure for UnicodeText")
            }
            other => panic!("format cap or recovery error masked the primary error: {other:?}"),
        }
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.restore_calls, 1);
        assert_eq!(
            clipboard.contents, expected,
            "snapshot and restore must stop at MAX_SNAPSHOT_FORMATS entries"
        );
    }

    #[test]
    fn fake_clipboard_snapshot_open_failure_aborts_before_clear() {
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_snapshot_open = true;

        let err =
            write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
                .expect_err("an unavailable snapshot must abort the write before clearing");
        assert!(matches!(err, ClipboardError::OpenBusy));
        assert_eq!(clipboard.prepare_calls, 2);
        assert_eq!(clipboard.snapshot_calls, 1);
        assert_eq!(clipboard.clear_calls, 0);
        assert_eq!(clipboard.commit_calls, 0);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));
    }

    #[test]
    fn fake_clipboard_restore_failure_does_not_mask_primary_error() {
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_commit_on = Some(ClipboardWriteFormat::Html);
        clipboard.fail_restore_on = Some(ClipboardWriteFormat::UnicodeText);

        let err =
            write_clipboard_payload(&ClipboardPayload::Html("<i>x</i>".into()), &mut clipboard)
                .expect_err("primary HTML commit failure must propagate");
        match err {
            ClipboardError::Platform(message) => {
                assert_eq!(message, "fake commit failure for Html")
            }
            other => panic!("recovery failure masked the primary error: {other:?}"),
        }
        assert_eq!(clipboard.restore_calls, 1);
        assert!(
            clipboard.contents.is_empty(),
            "the simulated per-format recovery failure must not panic or roll back the test"
        );
    }

    #[test]
    fn dry_run_valid_writes_preserve_echo_suppression() {
        let mut mgr = WinClipboardManager::new().with_dry_run(true);
        mgr.last_observed_seq = 0;

        mgr.write_payload(&ClipboardPayload::PlainText("remote text".into()))
            .expect("write remote text");
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::PlainText).unwrap(),
            Some(ClipboardPayload::PlainText("remote text".into()))
        );
        assert!(
            mgr.poll_change().is_none(),
            "remote text write must not echo back"
        );

        let html = ClipboardPayload::Html("<b>remote</b>".into());
        mgr.write_payload(&html).expect("write remote HTML");
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::Html).unwrap(),
            Some(html)
        );
        assert!(
            mgr.poll_change().is_none(),
            "remote HTML write must not echo back"
        );

        let rgba = [
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let png = encode_rgba_to_png(2, 2, &rgba).expect("encode PNG");
        mgr.write_payload(&ClipboardPayload::ImagePng(png.clone()))
            .expect("write remote PNG");
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::ImagePng).unwrap(),
            Some(ClipboardPayload::ImagePng(png))
        );
        assert!(
            mgr.poll_change().is_none(),
            "remote PNG write must not echo back"
        );

        mgr.simulate_local_copy_dry_run(ClipboardPayload::PlainText("local edit".into()));
        let change = mgr
            .poll_change()
            .expect("genuine local clipboard change must still be reported");
        assert_eq!(
            change.payload,
            ClipboardPayload::PlainText("local edit".into())
        );
    }

    /// Manager seeded with an observation baseline, without touching the OS clipboard.
    fn manager_with_observed_sequence(last_observed_seq: u32) -> WinClipboardManager {
        WinClipboardManager {
            dry_run: true,
            last_observed_seq,
            last_written_seq: None,
            last_written_hash: None,
            dry_run_slot: None,
            dry_run_seq: 0,
        }
    }

    fn plain_text_read(text: &str) -> (Vec<ClipboardFormatKind>, ClipboardPayload) {
        (
            vec![ClipboardFormatKind::PlainText],
            ClipboardPayload::PlainText(text.to_string()),
        )
    }

    #[test]
    fn fake_clipboard_distinguishes_untouched_restore_attempted_and_written_outcomes() {
        // 1. Untouched: a primary prepare failure never clears, restores, or bumps the sequence.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let initial_sequence = clipboard.sequence;
        clipboard.fail_prepare_on = Some(ClipboardWriteFormat::Html);
        let prepared = prepare_clipboard_write(&ClipboardPayload::Html("<i>x</i>".into())).unwrap();
        let outcome = execute_prepared_write(&prepared, &mut clipboard);
        match outcome {
            ClipboardWriteOutcome::Untouched(ClipboardError::Platform(message)) => {
                assert_eq!(message, "fake prepare failure for Html");
            }
            other => panic!("primary prepare failure must report Untouched, got {other:?}"),
        }
        assert_eq!(clipboard.clear_calls, 0);
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.sequence, initial_sequence);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        // Snapshot-open and clear failures also leave the existing contents untouched.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_snapshot_open = true;
        let prepared = prepare_clipboard_write(&ClipboardPayload::PlainText("new".into())).unwrap();
        let outcome = execute_prepared_write(&prepared, &mut clipboard);
        assert!(matches!(
            outcome,
            ClipboardWriteOutcome::Untouched(ClipboardError::OpenBusy)
        ));
        assert_eq!(clipboard.clear_calls, 0);
        assert_eq!(clipboard.sequence, initial_sequence);

        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_clear = true;
        let prepared = prepare_clipboard_write(&ClipboardPayload::PlainText("new".into())).unwrap();
        let outcome = execute_prepared_write(&prepared, &mut clipboard);
        match outcome {
            ClipboardWriteOutcome::Untouched(ClipboardError::Platform(message)) => {
                assert_eq!(message, "fake EmptyClipboard failure");
            }
            other => panic!("clear failure must report Untouched, got {other:?}"),
        }
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.sequence, initial_sequence);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        // 2. RestoreAttempted: the clipboard was cleared, the primary commit failed, and the
        // snapshot was restored; the original error and post-restore sequence are preserved.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        clipboard.fail_commit_on = Some(ClipboardWriteFormat::Html);
        let prepared = prepare_clipboard_write(&ClipboardPayload::Html("<i>x</i>".into())).unwrap();
        let outcome = execute_prepared_write(&prepared, &mut clipboard);
        match outcome {
            ClipboardWriteOutcome::RestoreAttempted {
                error: ClipboardError::Platform(message),
                post_restore_sequence,
            } => {
                assert_eq!(message, "fake commit failure for Html");
                assert_eq!(post_restore_sequence, clipboard.sequence);
                assert!(post_restore_sequence > initial_sequence);
            }
            other => panic!("primary commit failure must report RestoreAttempted, got {other:?}"),
        }
        assert_eq!(clipboard.clear_calls, 1);
        assert_eq!(clipboard.restore_calls, 1);
        assert_eq!(clipboard.plain_text().as_deref(), Some("keep me"));

        // 3. Written: the primary format was committed and no restore ran.
        let mut clipboard = FakeClipboard::with_plain_text("keep me");
        let prepared =
            prepare_clipboard_write(&ClipboardPayload::PlainText("remote".into())).unwrap();
        let outcome = execute_prepared_write(&prepared, &mut clipboard);
        match outcome {
            ClipboardWriteOutcome::Written { sequence } => {
                assert_eq!(sequence, clipboard.sequence);
                assert!(sequence > initial_sequence);
            }
            other => panic!("successful primary commit must report Written, got {other:?}"),
        }
        assert_eq!(clipboard.restore_calls, 0);
        assert_eq!(clipboard.plain_text().as_deref(), Some("remote"));
    }

    #[test]
    fn untouched_write_leaves_baseline_and_existing_local_change_intact() {
        let mut mgr = manager_with_observed_sequence(10);
        let err = mgr
            .apply_write_outcome(
                ClipboardWriteOutcome::Untouched(ClipboardError::OpenBusy),
                hash_clipboard_payload(&ClipboardPayload::PlainText("remote".into())),
            )
            .expect_err("untouched writes still return their error");
        assert!(matches!(err, ClipboardError::OpenBusy));
        assert_eq!(mgr.last_observed_seq, 10);
        assert_eq!(mgr.last_written_seq, None);
        assert_eq!(mgr.last_written_hash, None);

        // Because the write never touched the clipboard, an existing local change at the next
        // sequence number is still reported.
        let change = mgr
            .observe_change_at_sequence(11, || Some(plain_text_read("local copy")))
            .expect("an untouched write must not hide a pending local change");
        assert_eq!(change.sequence, 11);
        assert_eq!(
            change.payload,
            ClipboardPayload::PlainText("local copy".into())
        );
    }

    #[test]
    fn written_write_suppresses_its_echo_and_reports_later_local_copies() {
        let mut mgr = manager_with_observed_sequence(10);
        let remote = ClipboardPayload::PlainText("remote text".into());
        let digest = hash_clipboard_payload(&remote);
        mgr.apply_write_outcome(ClipboardWriteOutcome::Written { sequence: 11 }, digest)
            .expect("a written outcome succeeds");
        assert_eq!(mgr.last_observed_seq, 11);
        assert_eq!(mgr.last_written_seq, Some(11));
        assert_eq!(mgr.last_written_hash, Some(digest));

        assert!(
            mgr.observe_change_at_sequence(11, || Some(plain_text_read("remote text")))
                .is_none(),
            "the write's own sequence number must be skipped"
        );
        assert!(
            mgr.observe_change_at_sequence(12, || Some(plain_text_read("remote text")))
                .is_none(),
            "a content-identical echo at a later sequence must be suppressed by the digest"
        );

        let change = mgr
            .observe_change_at_sequence(13, || Some(plain_text_read("local edit")))
            .expect("a genuine local copy after a remote write must be reported");
        assert_eq!(change.sequence, 13);
        assert_eq!(
            change.payload,
            ClipboardPayload::PlainText("local edit".into())
        );
        assert_eq!(mgr.last_written_hash, None);
    }

    #[test]
    fn restore_attempt_rebases_baseline_without_reporting_restored_contents() {
        let mut mgr = manager_with_observed_sequence(10);
        let err = mgr
            .apply_write_outcome(
                ClipboardWriteOutcome::RestoreAttempted {
                    error: ClipboardError::Platform("fake primary commit failure".into()),
                    post_restore_sequence: 12,
                },
                hash_clipboard_payload(&ClipboardPayload::PlainText("remote attempt".into())),
            )
            .expect_err("the original commit error must be preserved");
        match err {
            ClipboardError::Platform(message) => {
                assert_eq!(message, "fake primary commit failure");
            }
            other => panic!("restore must not mask the primary error: {other:?}"),
        }
        assert_eq!(mgr.last_observed_seq, 12);
        assert_eq!(mgr.last_written_seq, None);
        assert_eq!(mgr.last_written_hash, None);

        // Without the rebase, polling at 12 would return the restored pre-session contents.
        assert!(
            mgr.observe_change_at_sequence(12, || Some(plain_text_read("pre-session secret")))
                .is_none(),
            "the restore's own sequence bump must not be reported as a local copy"
        );

        let change = mgr
            .observe_change_at_sequence(13, || Some(plain_text_read("fresh local copy")))
            .expect("a genuine local copy after a restore attempt must not be swallowed");
        assert_eq!(change.sequence, 13);
        assert_eq!(
            change.payload,
            ClipboardPayload::PlainText("fresh local copy".into())
        );
    }

    #[test]
    fn restore_attempt_does_not_swallow_later_local_copy_of_same_remote_content() {
        let mut mgr = manager_with_observed_sequence(10);
        let remote_a = ClipboardPayload::PlainText("remote A".into());
        let digest_a = hash_clipboard_payload(&remote_a);
        mgr.apply_write_outcome(ClipboardWriteOutcome::Written { sequence: 10 }, digest_a)
            .expect("previous remote write succeeded");

        // The next remote write fails after clearing; the restore puts the previous remote
        // content A back and bumps the sequence to 11.
        mgr.apply_write_outcome(
            ClipboardWriteOutcome::RestoreAttempted {
                error: ClipboardError::Platform("fake primary commit failure".into()),
                post_restore_sequence: 11,
            },
            hash_clipboard_payload(&ClipboardPayload::PlainText("remote B".into())),
        )
        .expect_err("the original commit error must be preserved");

        assert_eq!(mgr.last_observed_seq, 11);
        assert_eq!(mgr.last_written_seq, None);
        assert_eq!(
            mgr.last_written_hash, None,
            "stale remote-write markers must not suppress a later local copy"
        );
        assert!(
            mgr.observe_change_at_sequence(11, || Some(plain_text_read("remote A")))
                .is_none(),
            "the restored previous content must not be echoed back"
        );
        let change = mgr
            .observe_change_at_sequence(12, || Some(plain_text_read("remote A")))
            .expect("a genuine local re-copy of the same content must be reported");
        assert_eq!(change.sequence, 12);
        assert_eq!(change.payload, remote_a);
    }

    #[test]
    fn restore_attempt_with_zero_sequence_keeps_previous_baseline() {
        let mut mgr = manager_with_observed_sequence(10);
        let _ = mgr
            .apply_write_outcome(
                ClipboardWriteOutcome::RestoreAttempted {
                    error: ClipboardError::Platform("fake primary commit failure".into()),
                    post_restore_sequence: 0,
                },
                hash_clipboard_payload(&ClipboardPayload::PlainText("remote".into())),
            )
            .expect_err("the original commit error must be preserved");
        assert_eq!(
            mgr.last_observed_seq, 10,
            "an unknown zero sequence must not overwrite the baseline"
        );
    }

    #[test]
    fn snapshot_enumeration_budget_stops_non_flat_format_flood() {
        let budget = SnapshotBudget {
            max_entries: MAX_SNAPSHOT_FORMATS,
            max_enumerations: 4,
            max_read_attempts: 8,
            max_bytes: 1024,
        };
        let mut next_calls = 0usize;
        let mut eligibility_checks = 0usize;
        let mut read_calls = 0usize;
        let entries = snapshot_formats_within_budget(
            budget,
            |previous| {
                next_calls += 1;
                if previous == 0 {
                    1
                } else if previous < 10_000 {
                    previous + 1
                } else {
                    0
                }
            },
            |_format_id| {
                eligibility_checks += 1;
                false
            },
            |_format_id, _remaining| {
                read_calls += 1;
                Some(vec![0u8])
            },
        );
        assert!(entries.is_empty());
        assert_eq!(eligibility_checks, 4);
        assert_eq!(
            read_calls, 0,
            "non-flat formats must never reach the reader"
        );
        assert_eq!(
            next_calls, 5,
            "enumeration stops at max_enumerations examined formats plus one look-ahead call"
        );
    }

    #[test]
    fn snapshot_read_attempt_budget_stops_unreadable_format_flood() {
        let budget = SnapshotBudget {
            max_entries: MAX_SNAPSHOT_FORMATS,
            max_enumerations: 8,
            max_read_attempts: 3,
            max_bytes: 1024,
        };
        let mut next_calls = 0usize;
        let mut read_calls = 0usize;
        let entries = snapshot_formats_within_budget(
            budget,
            |previous| {
                next_calls += 1;
                if previous == 0 {
                    1
                } else if previous < 10_000 {
                    previous + 1
                } else {
                    0
                }
            },
            |_format_id| true,
            |_format_id, _remaining| {
                read_calls += 1;
                None
            },
        );
        assert!(entries.is_empty());
        assert_eq!(read_calls, 3, "read attempts stop at max_read_attempts");
        assert_eq!(
            next_calls, 4,
            "enumeration stops together with the exhausted read-attempt budget"
        );
    }

    #[test]
    fn snapshot_byte_budget_exhaustion_stops_immediately() {
        let budget = SnapshotBudget {
            max_entries: MAX_SNAPSHOT_FORMATS,
            max_enumerations: 100,
            max_read_attempts: 100,
            max_bytes: 8,
        };
        let mut next_calls = 0usize;
        let mut read_calls = 0usize;
        let entries = snapshot_formats_within_budget(
            budget,
            |previous| {
                next_calls += 1;
                if previous == 0 { 1 } else { previous + 1 }
            },
            |_format_id| true,
            |_format_id, remaining| {
                read_calls += 1;
                assert!(
                    remaining >= 4,
                    "the snapshot must not read past the byte budget"
                );
                Some(vec![0u8; 4])
            },
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries.iter().map(|(_, bytes)| bytes.len()).sum::<usize>(),
            8
        );
        assert_eq!(
            read_calls, 2,
            "an exhausted byte budget must stop further reads"
        );
        assert_eq!(
            next_calls, 3,
            "an exhausted byte budget must stop enumeration immediately"
        );
    }

    #[test]
    fn snapshot_stored_entry_budget_stops_readable_format_flood() {
        let budget = SnapshotBudget {
            max_entries: 3,
            max_enumerations: 100,
            max_read_attempts: 100,
            max_bytes: 1024,
        };
        let mut next_calls = 0usize;
        let mut read_calls = 0usize;
        let entries = snapshot_formats_within_budget(
            budget,
            |previous| {
                next_calls += 1;
                if previous == 0 { 1 } else { previous + 1 }
            },
            |_format_id| true,
            |format_id, _remaining| {
                read_calls += 1;
                Some(vec![format_id as u8])
            },
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(read_calls, 3);
        assert_eq!(next_calls, 4);
    }

    #[test]
    fn snapshot_production_budget_bounds_unreadable_and_non_flat_format_floods() {
        // Unreadable flat formats stop at the production read-attempt budget.
        let mut next_calls = 0usize;
        let mut read_calls = 0usize;
        let entries = snapshot_formats_within_budget(
            SNAPSHOT_BUDGET,
            |previous| {
                next_calls += 1;
                if previous == 0 {
                    1
                } else if previous < 100_000 {
                    previous + 1
                } else {
                    0
                }
            },
            |_format_id| true,
            |_format_id, _remaining| {
                read_calls += 1;
                None
            },
        );
        assert!(entries.is_empty());
        assert_eq!(read_calls, MAX_SNAPSHOT_READ_ATTEMPTS);
        assert_eq!(next_calls, MAX_SNAPSHOT_READ_ATTEMPTS + 1);
        assert!(next_calls <= MAX_SNAPSHOT_ENUMERATIONS + 1);

        // Non-flat formats stop at the production enumeration budget without any read.
        let mut next_calls = 0usize;
        let mut eligibility_checks = 0usize;
        let mut read_calls = 0usize;
        let entries = snapshot_formats_within_budget(
            SNAPSHOT_BUDGET,
            |previous| {
                next_calls += 1;
                if previous == 0 {
                    1
                } else if previous < 100_000 {
                    previous + 1
                } else {
                    0
                }
            },
            |_format_id| {
                eligibility_checks += 1;
                false
            },
            |_format_id, _remaining| {
                read_calls += 1;
                None
            },
        );
        assert!(entries.is_empty());
        assert_eq!(read_calls, 0);
        assert_eq!(eligibility_checks, MAX_SNAPSHOT_ENUMERATIONS);
        assert_eq!(next_calls, MAX_SNAPSHOT_ENUMERATIONS + 1);
    }
}
