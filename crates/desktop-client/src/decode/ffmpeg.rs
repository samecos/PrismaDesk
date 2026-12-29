//! FFmpeg subprocess decoder: Annex-B H.264/HEVC or low-overhead AV1 OBU in, raw RGBA8 out.
//!
//! This is the fallback backend: on Windows it takes over when Media Foundation refuses the
//! stream, on macOS when VideoToolbox fails, and on other targets it is the only backend. The
//! decoder loop feeds encoded frames to the ffmpeg process's stdin while a detached reader
//! thread turns its decoded stdout into raw RGBA8 pictures.
//!
//! Input is validated per frame: H.264/HEVC chunks must start with an Annex-B start code, and
//! AV1 chunks are sanitized to a valid low-overhead OBU stream (stripping trailing FEC zero
//! padding) before being written. The process starts on the first keyframe, intra-refresh frame,
//! or AV1 chunk with a sequence header, and restarts when codec, width or height changes.
//! Decoded frames are published with the original host `frame_id` recovered from the input
//! mapping; when that mapping cannot be proven, `frame_id` is published as 0 (unknown) instead
//! of an output-order counter pretending to be a host sequence number.
//!
//! Host frame identifiers and capture timestamps are resolved from the original encoded-frame
//! metadata before each stdin write. FFmpeg's showinfo filter prints one INFO block per decoded
//! output frame. For H.264 and HEVC every written access unit is prefixed with a
//! user_data_unregistered SEI carrying the zero-based stdin write ordinal; showinfo prints that
//! ordinal back in the frame's side-data block, so reordered or dropped pictures are mapped to
//! the exact input write instead of an output-order counter. The side-data dump may span multiple
//! stderr lines depending on the FFmpeg version (5.x prints the name, UUID and User Data
//! separately), so the parser tracks one unregistered-SEI block at a time. FFmpeg 8.1's showinfo
//! does not print coded_picture_number, so the injected ordinal is the equivalent per-picture
//! source number; the parser still accepts coded_picture_number when a build prints it and
//! requires agreement when both are present. Frames without a resolvable or iskey-consistent
//! input ordinal are published with `frame_id` 0 and PTS 0 (unknown) rather than guessed
//! metadata. AV1 has no supported SEI injection, so the FFmpeg decode path never produces real
//! capture timestamps or host frame identifiers for AV1 and always publishes `frame_id` 0 and
//! PTS 0.
//!
//! Decoding stays off the network callback: output is produced directly as RGBA8 using
//! full-chroma accurate swscale flags so 4:4:4 chroma precision is preserved and no main-thread
//! BGRA -> RGBA swizzle is required.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_proto::VideoCodec;
use tracing::{info, warn};

use super::{DecodeGate, FrameSlot, RecvOutcome, recv_allowed};
use crate::av1;
use crate::viewer::EncodedChunk;

/// Maximum number of written inputs retained for output-side timestamp lookup.
const INPUT_PTS_CAPACITY: usize = 128;
/// Maximum number of parsed showinfo records buffered between the stderr and stdout readers.
const OUTPUT_RECORD_CHANNEL_CAPACITY: usize = 64;
/// Maximum number of stderr records consumed while looking for one matching stdout frame.
const MAX_RECORD_PROBES: usize = 32;
/// Maximum total time spent waiting for the showinfo record matching one stdout frame.
const RECORD_WAIT_LIMIT: Duration = Duration::from_millis(100);
/// UUID of the user_data_unregistered SEI injected into every H.264/HEVC input write.
const ORDINAL_SEI_UUID: [u8; 16] = *b"PrismaDeskPtsMap";
/// Lower-case hyphenated form of ORDINAL_SEI_UUID as printed by showinfo.
const ORDINAL_SEI_UUID_TEXT: &str = "50726973-6d61-4465-736b-5074734d6170";
/// Extra probe-size allowance for the injected SEI prefix and raw frame overhead.
const SEI_OVERHEAD_ALLOWANCE: usize = 64;
/// Tolerance when matching a reference brightness sample against decoded picture content.
#[cfg(test)]
const CONTENT_LUMA_TOLERANCE: u32 = 6;

/// One written stdin access unit and its host capture metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InputEntry {
    /// Host frame identifier of the written chunk; zero means unknown.
    frame_id: u32,
    /// Host monotonic capture timestamp in microseconds; zero means unknown.
    capture_pts_us: u64,
    /// Whether the written chunk was flagged as a keyframe by the sender.
    is_keyframe: bool,
}

/// Bounded map from stdin write ordinal to host capture metadata.
///
/// Ordinals count every successful reservation before a stdin write, so the duplicated probe
/// writes occupy two consecutive ordinals that share the same capture timestamp. Invalid
/// frames never reserve an ordinal. Oldest entries degrade to unknown when the capacity is
/// exceeded, and lookups accept any retained ordinal so reordered pictures resolve correctly.
struct InputPtsMap {
    /// Ordinal assigned to the next stdin write.
    next_ordinal: u64,
    /// Retained contiguous suffix of ordinals and their metadata.
    entries: VecDeque<(u64, InputEntry)>,
}

impl InputPtsMap {
    fn new() -> Self {
        Self {
            next_ordinal: 0,
            entries: VecDeque::with_capacity(INPUT_PTS_CAPACITY),
        }
    }

    /// Reserves the next stdin write ordinal and records its host frame id and metadata.
    fn record_input(&mut self, frame_id: u32, capture_pts_us: u64, is_keyframe: bool) -> u64 {
        let ordinal = self.next_ordinal;
        self.next_ordinal = self.next_ordinal.wrapping_add(1);
        if self.entries.len() >= INPUT_PTS_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back((
            ordinal,
            InputEntry {
                frame_id,
                capture_pts_us,
                is_keyframe,
            },
        ));
        ordinal
    }

    /// Looks up a retained input entry, returning None for unknown or evicted ordinals.
    fn lookup(&self, ordinal: u64) -> Option<InputEntry> {
        self.entries
            .iter()
            .find_map(|&(candidate, entry)| (candidate == ordinal).then_some(entry))
    }

    /// Forgets all input state when the ordinal space must restart or a write failed.
    fn clear(&mut self) {
        self.next_ordinal = 0;
        self.entries.clear();
    }
}

/// Appends one user_data_unregistered SEI NAL carrying UUID + big-endian ordinal.
fn append_ordinal_sei(codec: VideoCodec, ordinal: u64, out: &mut Vec<u8>) {
    let header: &[u8] = match codec {
        VideoCodec::H264 => &[0x06],
        VideoCodec::Hevc => &[0x4e, 0x01],
        VideoCodec::Av1 => return,
    };
    // RBSP payload: payload type 5, size 24, UUID (16), ordinal (8), rbsp_trailing_bits.
    let mut rbsp = [0u8; 27];
    rbsp[0] = 5;
    rbsp[1] = 24;
    rbsp[2..18].copy_from_slice(&ORDINAL_SEI_UUID);
    rbsp[18..26].copy_from_slice(&ordinal.to_be_bytes());
    rbsp[26] = 0x80;
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(header);
    // Emulation prevention inserts 0x03 after two consecutive zero bytes before 0x00..0x03.
    let mut zeros = 0u8;
    for &byte in &rbsp {
        if zeros >= 2 && byte <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(byte);
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
}

/// Returns the byte offset of the start code preceding the first VCL NAL unit in payload.
///
/// Only H.264 VCL types 1..=5 and HEVC VCL types 0..=31 are recognised. Start codes may be
/// three or four bytes; a preceding zero byte is folded into the returned offset.
fn first_vcl_nal_start(payload: &[u8], codec: VideoCodec) -> Option<usize> {
    if codec == VideoCodec::Av1 {
        return None;
    }
    let mut i = 0usize;
    while i + 3 <= payload.len() {
        if payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 1 {
            let start = if i > 0 && payload[i - 1] == 0 {
                i - 1
            } else {
                i
            };
            let header = i + 3;
            if header < payload.len() {
                let nal_type = crate::annexb::nal_type(&payload[header..], codec);
                let is_vcl = match codec {
                    VideoCodec::Hevc => nal_type <= 31,
                    VideoCodec::H264 => (1..=5).contains(&nal_type),
                    VideoCodec::Av1 => false,
                };
                if is_vcl {
                    return Some(start);
                }
            }
            i = header.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

/// Builds a copy of payload with the ordinal SEI inserted before its first VCL NAL unit.
///
/// Returns false (leaving out empty) for AV1 and for chunks without a VCL NAL unit; the caller
/// then writes the original payload unchanged and later frames remain safely unknown.
fn append_with_ordinal_sei(
    codec: VideoCodec,
    payload: &[u8],
    ordinal: u64,
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    if !matches!(codec, VideoCodec::H264 | VideoCodec::Hevc) {
        return false;
    }
    let Some(insert_at) = first_vcl_nal_start(payload, codec) else {
        return false;
    };
    out.reserve(payload.len() + 40);
    out.extend_from_slice(&payload[..insert_at]);
    append_ordinal_sei(codec, ordinal, out);
    out.extend_from_slice(&payload[insert_at..]);
    true
}

/// Reserves an input ordinal, decorates the payload with its SEI, and writes it to stdin.
///
/// A failed or partial write clears the whole input map because the caller tears down FFmpeg.
#[allow(clippy::too_many_arguments)]
fn write_payload(
    stdin: &mut impl Write,
    pts_map: &Arc<Mutex<InputPtsMap>>,
    frame_id: u32,
    capture_pts_us: u64,
    is_keyframe: bool,
    codec: VideoCodec,
    payload: &[u8],
    sei_scratch: &mut Vec<u8>,
) -> std::io::Result<()> {
    let ordinal = pts_map
        .lock()
        .record_input(frame_id, capture_pts_us, is_keyframe);
    let bytes = if append_with_ordinal_sei(codec, payload, ordinal, sei_scratch) {
        sei_scratch.as_slice()
    } else {
        payload
    };
    if let Err(err) = stdin.write_all(bytes) {
        pts_map.lock().clear();
        return Err(err);
    }
    Ok(())
}

/// Resolves an original encoded-frame hint and writes its payload through the production path.
fn write_chunk_payload(
    stdin: &mut impl Write,
    pts_map: &Arc<Mutex<InputPtsMap>>,
    slot: &FrameSlot,
    chunk: &EncodedChunk,
    payload: &[u8],
    sei_scratch: &mut Vec<u8>,
) -> std::io::Result<()> {
    let capture_pts_us = slot.lookup_pts_hint(chunk.track_id, chunk.frame_id);
    write_payload(
        stdin,
        pts_map,
        chunk.frame_id,
        capture_pts_us,
        chunk.is_keyframe,
        chunk.codec,
        payload,
        sei_scratch,
    )
}

/// One parsed decoded-picture record from FFmpeg's showinfo filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShowInfoRecord {
    /// Output frame counter of the showinfo filter, starting at zero per process.
    n: u64,
    /// Whether FFmpeg flagged the decoded frame as a key picture.
    iskey: bool,
    /// coded_picture_number when the FFmpeg build prints it (absent in FFmpeg 8.1).
    coded_picture_number: Option<u64>,
    /// Stdin write ordinal recovered from the injected SEI side data.
    sei_ordinal: Option<u64>,
}

impl ShowInfoRecord {
    /// Returns the input write ordinal identifying the encoded picture.
    ///
    /// When both sources are present they must agree; a disagreement yields unknown.
    fn input_ordinal(&self) -> Option<u64> {
        match (self.coded_picture_number, self.sei_ordinal) {
            (Some(coded), Some(sei)) if coded == sei => Some(sei),
            (None, Some(sei)) => Some(sei),
            // coded_picture_number is allocated after input acceptance and cannot identify a
            // discarded input on its own. Without SEI, the capture timestamp stays unknown.
            _ => None,
        }
    }
}

/// Parses one showinfo frame record line; returns None for non-frame or malformed lines.
fn parse_showinfo_record_line(line: &str) -> Option<ShowInfoRecord> {
    if !line.starts_with("[Parsed_showinfo_") {
        return None;
    }
    let (_, body) = line.split_once("] ")?;
    let after_n = body.strip_prefix("n:")?;
    let trimmed = after_n.trim_start_matches([' ', '\t']);
    let n_digits = trimmed
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if n_digits == 0 {
        return None;
    }
    let n = trimmed[..n_digits].parse::<u64>().ok()?;
    if !matches!(trimmed.as_bytes().get(n_digits), Some(b' ') | Some(b'\t')) {
        return None;
    }

    let iskey_marker = " iskey:";
    let iskey_pos = body.find(iskey_marker)? + iskey_marker.len();
    let iskey_tail = &body[iskey_pos..];
    let iskey = match iskey_tail.as_bytes().first().copied()? {
        b'0' => false,
        b'1' => true,
        _ => return None,
    };
    if !matches!(iskey_tail.as_bytes().get(1), Some(b' ') | Some(b'\t')) {
        return None;
    }

    let coded_marker = " coded_picture_number:";
    let coded_picture_number = if let Some(pos) = body.find(coded_marker) {
        let tail = &body[pos + coded_marker.len()..];
        let digits = tail
            .bytes()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        let value = tail[..digits].parse::<u64>().ok()?;
        match tail.as_bytes().get(digits) {
            None | Some(b' ') | Some(b'\t') => {}
            _ => return None,
        }
        Some(value)
    } else {
        None
    };

    Some(ShowInfoRecord {
        n,
        iskey,
        coded_picture_number,
        sei_ordinal: None,
    })
}

/// Parses the 8-byte ordinal printed by showinfo for our injected SEI payload.
fn parse_our_user_data(line: &str) -> Option<u64> {
    let (_, value) = line.split_once("User Data=")?;
    let value = value.trim();
    if value.len() != 16 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(value, 16).ok()
}

/// State of the unregistered-SEI side-data block currently being parsed.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum SeiBlockState {
    /// Not inside an unregistered-SEI side-data block.
    #[default]
    Idle,
    /// Saw the unregistered-SEI name line and still need its UUID line (FFmpeg 5.x layout).
    PendingUuid,
    /// Saw our UUID; waiting for the User Data line that carries the ordinal.
    AwaitingData,
}

/// Collects one showinfo frame block from stderr and emits a complete record.
#[derive(Default)]
struct ShowInfoBuilder {
    /// Frame record whose side-data lines are still arriving.
    current: Option<ShowInfoRecord>,
    /// Position inside an unregistered-SEI side-data dump.
    sei_state: SeiBlockState,
}

impl ShowInfoBuilder {
    /// Consumes one stderr line, returning a record when its showinfo block is complete.
    ///
    /// A frame line only starts (or replaces) the current record; the record is emitted when
    /// our SEI ordinal is attached by User Data=, when the trailing color_range/alpha_mode line
    /// ends the block, when the next frame line replaces it, or by finish(). The side-data dump
    /// may span multiple lines: FFmpeg 6.1+/7.1/8.1 prints the UUID on the unregistered-SEI name
    /// line, while 5.1/4.x prints the name, UUID=... and User Data=... on separate lines.
    fn push_line(&mut self, line: &str) -> Option<ShowInfoRecord> {
        let is_showinfo = line.contains("Parsed_showinfo_");
        if is_showinfo {
            if let Some(record) = parse_showinfo_record_line(line) {
                self.sei_state = SeiBlockState::Idle;
                return self.current.replace(record);
            }
            if line.contains("side data - ") {
                self.sei_state = if line.contains("User Data Unregistered") {
                    if line.contains(ORDINAL_SEI_UUID_TEXT) {
                        SeiBlockState::AwaitingData
                    } else {
                        SeiBlockState::PendingUuid
                    }
                } else {
                    SeiBlockState::Idle
                };
                return None;
            }
            if line.contains("color_range:") || line.contains("alpha_mode:") {
                self.sei_state = SeiBlockState::Idle;
                return self.current.take();
            }
        }
        // FFmpeg 5.x split the unregistered-SEI dump across lines; accept continuation lines
        // with or without the showinfo prefix while a block is pending.
        if self.sei_state == SeiBlockState::PendingUuid && line.contains("UUID=") {
            self.sei_state = if line.contains(ORDINAL_SEI_UUID_TEXT) {
                SeiBlockState::AwaitingData
            } else {
                SeiBlockState::Idle
            };
            return None;
        }
        if line.contains("User Data=") {
            let is_ours = self.sei_state == SeiBlockState::AwaitingData;
            self.sei_state = SeiBlockState::Idle;
            if is_ours
                && let Some(record) = self.current.as_mut()
                && let Some(ordinal) = parse_our_user_data(line)
            {
                record.sei_ordinal = Some(ordinal);
                return self.current.take();
            }
        }
        None
    }

    /// Emits any complete-but-unterminated record when the stderr stream reaches EOF.
    fn finish(&mut self) -> Option<ShowInfoRecord> {
        self.sei_state = SeiBlockState::Idle;
        self.current.take()
    }
}

/// Drains FFmpeg stderr byte-wise, forwarding frame records and logging unrelated lines.
///
/// Reading by bytes with lossy UTF-8 conversion keeps invalid or truncated bytes from ending the
/// drain loop, and every line containing Parsed_showinfo_ is either parsed or silently dropped.
fn drain_stderr(stderr: impl Read, record_tx: SyncSender<ShowInfoRecord>) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    let mut builder = ShowInfoBuilder::default();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(record) = builder.push_line(line) {
                    if record_tx.send(record).is_err() {
                        break;
                    }
                }
                if !line.is_empty() && !line.contains("Parsed_showinfo_") {
                    info!("ffmpeg: {line}");
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                warn!("ffmpeg stderr read failed: {err}");
                break;
            }
        }
    }
    if let Some(record) = builder.finish() {
        let _ = record_tx.send(record);
    }
}

/// Waits at most timeout total and max_records records for the record whose n matches expected.
///
/// Records with n < expected are stale and discarded. The first future record (n > expected) is
/// retained in pending so the next stdout frame can match it immediately instead of waiting
/// after it was consumed; once a future record is buffered, a missing expected record resolves
/// to None without waiting because later records cannot arrive in order after it. Timeout,
/// disconnect, exhaustion of attempts or no match all return None so the caller publishes PTS 0
/// rather than blocking or guessing.
fn take_matching_record(
    rx: &Receiver<ShowInfoRecord>,
    pending: &mut VecDeque<ShowInfoRecord>,
    expected_n: u64,
    max_records: usize,
    timeout: Duration,
) -> Option<ShowInfoRecord> {
    // Buffered records stay in showinfo n order; discard stale ones and stop before a future one.
    loop {
        let Some(front_n) = pending.front().map(|record| record.n) else {
            break;
        };
        if front_n < expected_n {
            pending.pop_front();
            continue;
        }
        if front_n == expected_n {
            return pending.pop_front();
        }
        return None;
    }
    let deadline = Instant::now() + timeout;
    for _ in 0..max_records {
        let record = match rx.try_recv() {
            Ok(record) => record,
            Err(TryRecvError::Empty) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                match rx.recv_timeout(remaining) {
                    Ok(record) => record,
                    Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                        return None;
                    }
                }
            }
            Err(TryRecvError::Disconnected) => return None,
        };
        if record.n < expected_n {
            continue;
        }
        if record.n == expected_n {
            return Some(record);
        }
        // Keep the future record for the next stdout frame and report this one as unknown.
        pending.push_back(record);
        return None;
    }
    None
}

/// Host metadata of one decoded picture resolved from its input mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ResolvedFrameMeta {
    /// Original host frame identifier of the matching input; `0` when unknown.
    frame_id: u32,
    /// Host capture timestamp of the matching input in microseconds; `0` when unknown.
    capture_pts_us: u64,
}

/// Resolves a frame's host metadata, tripping the alignment guard on iskey disagreement.
///
/// Once the guard trips, every later frame of this FFmpeg process yields unknown metadata (`0`
/// frame id and timestamp) until it restarts. A missing ordinal or a missing/evicted mapping
/// entry yields unknown metadata without tripping the guard.
fn resolve_record_meta(
    record: &ShowInfoRecord,
    pts_map: &InputPtsMap,
    aligned: &mut bool,
) -> ResolvedFrameMeta {
    if !*aligned {
        return ResolvedFrameMeta::default();
    }
    let Some(ordinal) = record.input_ordinal() else {
        return ResolvedFrameMeta::default();
    };
    let Some(entry) = pts_map.lookup(ordinal) else {
        return ResolvedFrameMeta::default();
    };
    if entry.is_keyframe != record.iskey {
        *aligned = false;
        return ResolvedFrameMeta::default();
    }
    ResolvedFrameMeta {
        frame_id: entry.frame_id,
        capture_pts_us: entry.capture_pts_us,
    }
}

/// Smallest `-probesize` FFmpeg accepts; smaller values are rejected with `ERANGE` before the
/// input is opened, so tiny first chunks must be clamped instead of failing the spawn.
const MIN_PROBE_SIZE: usize = 32;

/// Returns the `-probesize` value for a first chunk of `first_len` bytes.
///
/// The limit stays at or below the bytes written by the duplicated probe write so stream probing
/// finishes without waiting for more stdin, while never dropping below FFmpeg's option minimum.
fn probe_size_for(first_len: usize) -> usize {
    first_len.max(MIN_PROBE_SIZE)
}

fn input_demuxer(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "obu",
        VideoCodec::H264 => "h264",
    }
}

fn generation_allows_publish(current: &Mutex<u64>, generation: u64) -> bool {
    *current.lock() == generation
}

fn revoke_publication(current: &Mutex<u64>) {
    let mut current = current.lock();
    *current = current.wrapping_add(1);
}

#[allow(clippy::too_many_arguments)]
fn publish_color32_if_current(
    slot: &FrameSlot,
    current: &Mutex<u64>,
    generation: u64,
    track_id: u16,
    frame_id: u32,
    capture_pts_us: u64,
    width: u32,
    height: u32,
    pixels: Vec<egui::Color32>,
) -> bool {
    let current_generation = current.lock();
    if *current_generation != generation {
        return false;
    }
    slot.publish_color32_with_meta(
        track_id,
        frame_id,
        capture_pts_us,
        width,
        height,
        pixels,
    );
    true
}

/// One running ffmpeg process: raw bitstream on stdin, raw RGBA8 frames on stdout.
struct Running {
    /// Running ffmpeg child process.
    child: Child,
    /// Connected stdin pipe used to write encoded access units.
    stdin: ChildStdin,
    /// Timestamp mapping shared by the stdin writer and stdout reader.
    pts_map: Arc<Mutex<InputPtsMap>>,
    /// Reusable scratch buffer for SEI-prefixed access units.
    sei_scratch: Vec<u8>,
    /// Stream width in pixels the process was started for.
    width: u32,
    /// Stream height in pixels the process was started for.
    height: u32,
    /// Codec the process was started for.
    codec: VideoCodec,
    /// Stdout reader retained so shutdown can wait for it after revoking publication.
    reader: Option<std::thread::JoinHandle<()>>,
    /// Session-wide current publication generation.
    publish_generation: Arc<Mutex<u64>>,
    /// Generation this process and its stdout reader are allowed to publish.
    generation: u64,
}

impl Running {
    /// Starts FFmpeg on a keyframe and writes the sanitized frame twice so stream probing finishes
    /// immediately even when the remote desktop is static.
    ///
    /// The process reads the raw codec demuxer from stdin (hevc, obu or h264), decodes with
    /// low-delay flags, scales to width x height RGBA8 with accurate full-chroma swscale flags,
    /// appends showinfo to report one record per decoded frame, and writes raw frames to stdout.
    /// The stream-info probe limit is capped to the first chunk size and output is single-threaded
    /// so the duplicated first write produces its first picture without more stdin or EOF.
    /// The stderr drain thread starts before the duplicated probe write so early records cannot
    /// be missed. Detached readers pair each complete frame with its original host frame id and
    /// capture timestamp, using 0 for each value that cannot be proven. If the initial duplicated
    /// write fails the child is killed and reaped before returning the error.
    ///
    /// # Errors
    ///
    /// Returns the OS or pipe error when the process cannot be spawned, its standard pipes cannot
    /// be taken, the reader thread cannot be created, or the duplicated probe write fails.
    fn spawn(
        ffmpeg: &Path,
        first: &EncodedChunk,
        first_bytes: &[u8],
        slot: &Arc<FrameSlot>,
        publish_generation: Arc<Mutex<u64>>,
        generation: u64,
    ) -> std::io::Result<Self> {
        let demuxer = input_demuxer(first.codec);
        // avformat_find_stream_info keeps reading until it has consumed probesize bytes; spawn
        // only writes two copies of the first access unit while stdin stays open, so the limit
        // must stay below the bytes written by those copies (2 * first chunk length, plus the
        // SEI for H.264/HEVC). Using the undecorated first chunk length satisfies that bound and
        // lets probing finish from the duplicated write instead of stalling for another frame.
        let probe_size = probe_size_for(first_bytes.len());
        let filter = format!(
            "scale={}:{}:flags=lanczos+accurate_rnd+full_chroma_int+full_chroma_inp,format=rgba,showinfo",
            first.width, first.height
        );
        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "info",
                "-nostats",
                "-f",
                demuxer,
                "-framerate",
                "60",
                "-probesize",
                &probe_size.to_string(),
                // Frame-threaded decoding holds frames back by default; a live picture cannot
                // wait for the thread pipeline to fill up.
                "-flags",
                "low_delay",
                "-i",
                "pipe:0",
                "-fps_mode",
                "passthrough",
                "-vf",
                &filter,
                // Raw video output otherwise buffers frames until its output queues fill; one
                // output thread writes each decoded picture to stdout as soon as it is ready.
                "-threads",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));

        // Start draining stderr before the first stdin write so no showinfo record is lost.
        let (record_tx, record_rx) =
            std::sync::mpsc::sync_channel(OUTPUT_RECORD_CHANNEL_CAPACITY);
        let stderr_reader = std::thread::Builder::new()
            .name("prisma-ffmpeg-stderr".into())
            .spawn(move || drain_stderr(stderr, record_tx));
        if let Err(err) = stderr_reader {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        // The probe duplicate has distinct ordinals but the same host capture timestamp.
        let first_pts = slot.lookup_pts_hint(first.track_id, first.frame_id);
        let mut sei_scratch = Vec::with_capacity(first_bytes.len() + SEI_OVERHEAD_ALLOWANCE);
        let written = write_payload(
            &mut stdin,
            &pts_map,
            first.frame_id,
            first_pts,
            first.is_keyframe,
            first.codec,
            first_bytes,
            &mut sei_scratch,
        )
        .and_then(|()| {
            write_payload(
                &mut stdin,
                &pts_map,
                first.frame_id,
                first_pts,
                first.is_keyframe,
                first.codec,
                first_bytes,
                &mut sei_scratch,
            )
        });
        if let Err(err) = written {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        slot.set_decoder_info(
            format!("FFmpeg ({:?} {:?})", first.codec, first.chroma),
            false,
            "RGBA8",
        );

        let (width, height) = (first.width, first.height);
        let pixel_count = width as usize * height as usize;
        let frame_bytes = pixel_count * 4;
        let track_id = first.track_id;
        let slot = Arc::clone(slot);
        let reader_pts_map = Arc::clone(&pts_map);
        let reader_generation = Arc::clone(&publish_generation);
        let reader = std::thread::Builder::new()
            .name("prisma-ffmpeg-reader".into())
            .spawn(move || {
                let started = Instant::now();
                let mut first_out = true;
                let mut frame_index = 0u64;
                let mut aligned = true;
                let mut pending_records = VecDeque::new();
                loop {
                    let read_started = Instant::now();
                    let mut pixels = Vec::<egui::Color32>::with_capacity(pixel_count);
                    // SAFETY: egui::Color32 is repr(C, align(4)) [u8; 4], and read_exact
                    // initializes every byte (frame_bytes == pixel_count * 4) before set_len.
                    let read_res = unsafe {
                        let buf =
                            std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), frame_bytes);
                        let res = stdout.read_exact(buf);
                        if res.is_ok() {
                            pixels.set_len(pixel_count);
                        }
                        res
                    };
                    if read_res.is_err()
                        || !generation_allows_publish(&reader_generation, generation)
                    {
                        break;
                    }
                    if first_out {
                        info!(
                            width,
                            height,
                            startup_ms = started.elapsed().as_millis() as u64,
                            "first frame decoded by FFmpeg"
                        );
                        first_out = false;
                    }
                    let expected_n = frame_index;
                    frame_index = frame_index.wrapping_add(1);
                    slot.record_decode_us(read_started.elapsed().as_micros() as u32);

                    // Match this stdout frame's ordinal with the showinfo record carrying the
                    // same n. Waiting is bounded; missing records always publish unknown metadata.
                    let record = take_matching_record(
                        &record_rx,
                        &mut pending_records,
                        expected_n,
                        MAX_RECORD_PROBES,
                        RECORD_WAIT_LIMIT,
                    );
                    let meta = match record.as_ref() {
                        Some(record) => {
                            resolve_record_meta(record, &reader_pts_map.lock(), &mut aligned)
                        }
                        None => ResolvedFrameMeta::default(),
                    };

                    // Hold the generation lock through publication so shutdown cannot revoke this
                    // reader between its final check and the frame store.
                    if !publish_color32_if_current(
                        &slot,
                        &reader_generation,
                        generation,
                        track_id,
                        meta.frame_id,
                        meta.capture_pts_us,
                        width,
                        height,
                        pixels,
                    ) {
                        break;
                    }
                }
            });
        let reader = match reader {
            Ok(reader) => reader,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };

        Ok(Self {
            child,
            stdin,
            pts_map,
            sei_scratch: Vec::with_capacity(first_bytes.len() + SEI_OVERHEAD_ALLOWANCE),
            width,
            height,
            codec: first.codec,
            reader: Some(reader),
            publish_generation,
            generation,
        })
    }

    /// Writes one encoded chunk and carries its original capture timestamp into the input map.
    fn write_chunk(
        &mut self,
        chunk: &EncodedChunk,
        payload: &[u8],
        slot: &FrameSlot,
    ) -> std::io::Result<()> {
        write_chunk_payload(
            &mut self.stdin,
            &self.pts_map,
            slot,
            chunk,
            payload,
            &mut self.sei_scratch,
        )
    }

    /// Returns true when chunk belongs to the same codec and frame size as this process.
    fn matches(&self, chunk: &EncodedChunk) -> bool {
        same_stream(self.width, self.height, self.codec, chunk)
    }

    /// Closes stdin, bounded-drains already accepted output, then revokes this process's reader.
    /// The replacement process starts only after this returns, so old and new readers cannot overlap.
    fn shutdown(mut self) {
        let publish_generation = Arc::clone(&self.publish_generation);
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_millis(300);
        let exited = loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break false,
            }
        };
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let deadline = Instant::now() + Duration::from_millis(300);
            while !reader.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if reader.is_finished() {
                let _ = reader.join();
            } else {
                warn!(
                    generation = self.generation,
                    "FFmpeg stdout reader did not exit within 300 ms"
                );
            }
        }
        // Revoke before returning even when a stuck reader had to be detached. Its final generation
        // check and publication hold this same lock, so no late frame can cross into the replacement.
        revoke_publication(&publish_generation);
    }
}

/// One FFmpeg decoding session: the process plus what it was started for.
struct Session {
    /// Path to the ffmpeg executable.
    ffmpeg: PathBuf,
    /// Shared frame slot decoded pictures are published to.
    slot: Arc<FrameSlot>,
    /// Currently running decoder process, if any.
    running: Option<Running>,
    /// Reusable buffer for sanitized AV1 OBU access units.
    av1_scratch: Vec<u8>,
    /// Monotonically advancing generation shared with every child stdout reader.
    publish_generation: Arc<Mutex<u64>>,
}

impl Session {
    /// Stops the old process and drops its unread frame before a replacement can publish.
    fn shutdown_running_for_restart(
        running: &mut Option<Running>,
        slot: &Arc<FrameSlot>,
        publish_generation: &Arc<Mutex<u64>>,
    ) {
        if let Some(previous) = running.take() {
            previous.shutdown();
        } else {
            revoke_publication(publish_generation);
        }
        slot.discard_pending_frame();
    }

    /// Feeds one encoded frame, starting or restarting the FFmpeg process as needed.
    ///
    /// AV1 frames are sanitized into av1_scratch; H.264/HEVC frames must start with an Annex-B
    /// start code. Invalid frames are skipped with a warning. When the stream's codec, width or
    /// height no longer matches the running process, the old process is shut down first. A new
    /// process starts only on a keyframe, an intra-refresh frame, or an AV1 chunk containing a
    /// sequence header; a broken stdin pipe tears the process down and waits for the next
    /// startable frame.
    ///
    /// Returns false only when the FFmpeg process could not be spawned, after storing the error
    /// in the slot; non-fatal skips and normal frames return true.
    fn feed(&mut self, chunk: EncodedChunk) -> bool {
        let payload: &[u8] = if chunk.codec == VideoCodec::Av1 {
            if !av1::sanitize_stream_for_ffmpeg(&chunk.bitstream, &mut self.av1_scratch) {
                warn!(
                    frame_bytes = chunk.bitstream.len(),
                    "skipping AV1 frame: bitstream is not valid low-overhead OBU"
                );
                return true;
            }
            &self.av1_scratch
        } else {
            if !starts_with_start_code(&chunk.bitstream) {
                warn!(
                    frame_bytes = chunk.bitstream.len(),
                    "skipping frame: bitstream is not Annex-B"
                );
                return true;
            }
            &chunk.bitstream
        };

        // A codec or frame-size change needs a fresh FFmpeg process with new input/output types.
        if self.running.as_ref().is_some_and(|r| !r.matches(&chunk)) {
            Self::shutdown_running_for_restart(
                &mut self.running,
                &self.slot,
                &self.publish_generation,
            );
        }

        // Without a running process only an independently decodable frame can start one.
        let Some(decoder) = self.running.as_mut() else {
            let can_start = chunk.is_keyframe
                || chunk.is_intra_refresh
                || (chunk.codec == VideoCodec::Av1
                    && av1::parse_sequence_header(payload).is_some());
            if can_start {
                let generation = {
                    let mut current = self.publish_generation.lock();
                    *current = current.wrapping_add(1);
                    *current
                };
                match Running::spawn(
                    &self.ffmpeg,
                    &chunk,
                    payload,
                    &self.slot,
                    Arc::clone(&self.publish_generation),
                    generation,
                ) {
                    Ok(started) => {
                        info!(
                            width = chunk.width,
                            height = chunk.height,
                            codec = ?chunk.codec,
                            chroma = ?chunk.chroma,
                            "ffmpeg decoder started"
                        );
                        self.running = Some(started);
                    }
                    Err(err) => {
                        self.slot
                            .set_error(format!("无法启动 {}：{err}", self.ffmpeg.display()));
                        return false;
                    }
                }
            }
            return true;
        };

        if let Err(err) = decoder.write_chunk(&chunk, payload, &self.slot) {
            warn!("ffmpeg closed its input ({err}); waiting for the next keyframe");
            Self::shutdown_running_for_restart(
                &mut self.running,
                &self.slot,
                &self.publish_generation,
            );
        }
        true
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(decoder) = self.running.take() {
            decoder.shutdown();
        }
    }
}

/// Feeds encoded frames to FFmpeg until the channel closes or stop is set.
///
/// Sets an error in slot and returns immediately when no FFmpeg executable was found. If primed
/// is supplied (for example the newest keyframe preserved by a failed Media Foundation session)
/// it is fed before the loop so the process starts from a decodable picture. Frames whose format
/// the client did not declare decodable are dropped before reaching the process. The loop polls
/// the receiver with super::RECV_POLL so the stop flag is observed within that interval.
pub fn run(
    rx: impl Into<super::ChunkReceiver>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    ffmpeg: Option<PathBuf>,
    primed: Option<EncodedChunk>,
    declared: Option<prismadesk_client_core::ClientCodecCapabilitiesSpec>,
) {
    let rx = rx.into();
    let Some(ffmpeg) = ffmpeg else {
        slot.set_error("未找到 ffmpeg：请安装后加入 PATH，或在设置里填写路径");
        return;
    };
    let mut gate = DecodeGate::from_capabilities(declared);
    let mut session = Session {
        ffmpeg,
        slot,
        running: None,
        av1_scratch: Vec::new(),
        publish_generation: Arc::new(Mutex::new(0)),
    };
    if let Some(first) = primed
        && gate.accepts(&first)
        && !session.feed(first)
    {
        return;
    }
    loop {
        match recv_allowed(&rx, &stop, &mut gate) {
            RecvOutcome::Chunk(chunk) => {
                if !session.feed(chunk) {
                    break;
                }
            }
            RecvOutcome::Stopped | RecvOutcome::Disconnected => break,
        }
    }
}

/// Returns true when chunk has the same width, height and codec as the given stream; chroma
/// and track are not compared.
fn same_stream(width: u32, height: u32, codec: VideoCodec, chunk: &EncodedChunk) -> bool {
    width == chunk.width && height == chunk.height && codec == chunk.codec
}

/// Returns true when bitstream begins with a 3- or 4-byte Annex-B start code.
fn starts_with_start_code(bitstream: &[u8]) -> bool {
    bitstream.starts_with(&[0, 0, 0, 1]) || bitstream.starts_with(&[0, 0, 1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use prismadesk_proto::ChromaFormat;
    use std::collections::HashSet;
    use std::process::{Command, Stdio};
    use std::sync::mpsc::{self, Sender};
    use std::thread;

    fn chunk_with_codec(width: u32, height: u32, is_keyframe: bool, codec: VideoCodec) -> EncodedChunk {
        EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01]),
            aux_chroma_bitstream: None,
            width,
            height,
            is_keyframe,
            is_intra_refresh: false,
            codec,
            chroma: ChromaFormat::Yuv420,
        }
    }

    fn chunk(width: u32, height: u32, is_keyframe: bool) -> EncodedChunk {
        chunk_with_codec(width, height, is_keyframe, VideoCodec::Hevc)
    }

    /// Minimal H.264 chunk with one AUD and one IDR slice NAL for injection/mapping tests.
    fn h264_chunk_bytes() -> Vec<u8> {
        vec![
            0, 0, 0, 1, 0x09, 0x10, // AUD
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR slice
        ]
    }

    #[test]
    fn annex_b_start_codes_are_recognised() {
        assert!(starts_with_start_code(&[0, 0, 0, 1, 0x40]));
        assert!(starts_with_start_code(&[0, 0, 1, 0x40]));
        assert!(!starts_with_start_code(&[0, 0, 0, 2, 0x40]));
        assert!(!starts_with_start_code(&[]));
    }

    #[test]
    fn av1_low_overhead_obus_are_accepted_while_annex_b_check_only_applies_to_nal_codecs() {
        let av1_packet = [
            0x12, 0x00, // OBU_TEMPORAL_DELIMITER
            0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x61, 0xe7, 0xfd, 0xe0, 0x17, 0xc0, 0x02, // SEQ_HDR
            0x32, 0x02, 0xaa, 0xbb, // OBU_FRAME
            0x00, 0x00, 0x00, // trailing FEC zero padding
        ];
        assert!(!starts_with_start_code(&av1_packet));
        let mut clean = Vec::new();
        assert!(av1::sanitize_stream_for_ffmpeg(&av1_packet, &mut clean));
        assert_eq!(clean.len(), av1_packet.len() - 3);
    }

    #[test]
    fn chunks_match_only_within_one_stream() {
        assert!(same_stream(1920, 1080, VideoCodec::Hevc, &chunk(1920, 1080, true)));
        assert!(same_stream(1920, 1080, VideoCodec::Hevc, &chunk(1920, 1080, false)));
        assert!(!same_stream(1920, 1080, VideoCodec::Hevc, &chunk(1512, 949, false)));
        assert!(!same_stream(
            1920,
            1080,
            VideoCodec::Hevc,
            &chunk_with_codec(1920, 1080, false, VideoCodec::Av1)
        ));
    }

    #[test]
    fn ordinal_sei_is_inserted_before_the_first_vcl_nal() {
        let payload = h264_chunk_bytes();
        let mut out = Vec::new();
        let ordinal = 0x1122_3344_5566_7788u64;
        assert!(append_with_ordinal_sei(VideoCodec::H264, &payload, ordinal, &mut out));
        // Original AUD prefix (6 bytes) stays first; the SEI goes right before the IDR NAL.
        assert_eq!(&out[..6], &payload[..6]);
        assert_eq!(&out[6..11], &[0, 0, 0, 1, 0x06]);
        let mut expected_rbsp = vec![5, 24];
        expected_rbsp.extend_from_slice(&ORDINAL_SEI_UUID);
        expected_rbsp.extend_from_slice(&ordinal.to_be_bytes());
        expected_rbsp.push(0x80);
        assert_eq!(&out[11..11 + expected_rbsp.len()], expected_rbsp.as_slice());
        let idr_start = 11 + expected_rbsp.len();
        assert_eq!(&out[idr_start..], &payload[6..]);
        assert!(first_vcl_nal_start(&[], VideoCodec::H264).is_none());

        // Zero bytes in the ordinal are emulation-prevention escaped in the RBSP.
        let mut zero_out = Vec::new();
        assert!(append_with_ordinal_sei(VideoCodec::H264, &payload, 0, &mut zero_out));
        assert!(zero_out[11..].contains(&3));
        assert_eq!(&zero_out[zero_out.len() - (payload.len() - 6)..], &payload[6..]);

        let hevc_payload = [0, 0, 0, 1, 0x26, 0x01, 0xaa];
        let mut hevc_out = Vec::new();
        assert!(append_with_ordinal_sei(VideoCodec::Hevc, &hevc_payload, 1, &mut hevc_out));
        assert_eq!(&hevc_out[..8], &[0, 0, 0, 1, 0x4e, 0x01, 5, 24]);
        assert_eq!(&hevc_out[8..24], &ORDINAL_SEI_UUID);
        assert!(hevc_out.ends_with(&hevc_payload));

        // AV1 and non-VCL-only payloads are written unchanged by the caller.
        let mut av1_out = Vec::new();
        assert!(!append_with_ordinal_sei(VideoCodec::Av1, &[0, 0, 0, 1, 0x32], 0, &mut av1_out));
        assert!(av1_out.is_empty());
        let mut non_vcl_out = Vec::new();
        assert!(!append_with_ordinal_sei(
            VideoCodec::H264,
            &[0, 0, 0, 1, 0x67, 0x64],
            0,
            &mut non_vcl_out
        ));
        assert!(non_vcl_out.is_empty());
    }

    #[test]
    fn input_map_records_ordinals_looks_up_entries_and_skips_unknowns() {
        let mut map = InputPtsMap::new();
        assert_eq!(map.record_input(70, 100, true), 0);
        assert_eq!(map.record_input(71, 200, false), 1);
        assert_eq!(map.record_input(72, 300, false), 2);
        assert_eq!(
            map.lookup(0),
            Some(InputEntry {
                frame_id: 70,
                capture_pts_us: 100,
                is_keyframe: true
            })
        );
        assert_eq!(
            map.lookup(2),
            Some(InputEntry {
                frame_id: 72,
                capture_pts_us: 300,
                is_keyframe: false
            })
        );
        assert_eq!(map.lookup(3), None);
        assert_eq!(map.lookup(u64::MAX), None);
    }

    #[test]
    fn input_pts_map_supports_reordered_lookups_without_draining() {
        let mut map = InputPtsMap::new();
        for pts in [100u64, 200, 300, 400] {
            map.record_input(pts as u32 + 7, pts, false);
        }
        // B-frame output order can reference coded picture ordinals out of order.
        let meta = |ordinal| {
            map.lookup(ordinal)
                .map(|entry| (entry.frame_id, entry.capture_pts_us))
        };
        assert_eq!(meta(0), Some((107, 100)));
        assert_eq!(meta(2), Some((307, 300)));
        assert_eq!(meta(1), Some((207, 200)));
        assert_eq!(meta(3), Some((407, 400)));
        assert_eq!(map.lookup(4), None);
    }

    #[test]
    fn duplicated_probe_writes_share_one_pts_and_occupy_two_ordinals() {
        let slot = FrameSlot::new(None);
        let mut first = chunk_with_codec(16, 16, true, VideoCodec::H264);
        first.frame_id = 70;
        slot.record_pts_hint(first.track_id, first.frame_id, 123_456);
        let first_pts = slot.lookup_pts_hint(first.track_id, first.frame_id);
        let payload = h264_chunk_bytes();
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));
        let mut written = Vec::new();
        let mut scratch = Vec::new();

        write_payload(&mut written, &pts_map, first.frame_id, first_pts, true, VideoCodec::H264, &payload, &mut scratch).unwrap();
        write_payload(&mut written, &pts_map, first.frame_id, first_pts, true, VideoCodec::H264, &payload, &mut scratch).unwrap();

        let map = pts_map.lock();
        assert_eq!(map.next_ordinal, 2);
        assert_eq!(
            map.lookup(0),
            Some(InputEntry {
                frame_id: 70,
                capture_pts_us: 123_456,
                is_keyframe: true
            })
        );
        assert_eq!(
            map.lookup(1),
            Some(InputEntry {
                frame_id: 70,
                capture_pts_us: 123_456,
                is_keyframe: true
            })
        );
        assert!(written.len() > payload.len() * 2);
    }

    #[test]
    fn write_chunk_payload_resolves_hints_and_registers_keyframe_flags() {
        let slot = FrameSlot::new(None);
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));
        let mut written = Vec::new();
        let mut scratch = Vec::new();
        let payload = h264_chunk_bytes();
        for (frame_id, capture_pts_us, is_keyframe) in [(70, 100, true), (71, 200, false), (72, 300, false)] {
            let mut c = chunk_with_codec(16, 16, is_keyframe, VideoCodec::H264);
            c.frame_id = frame_id;
            slot.record_pts_hint(c.track_id, frame_id, capture_pts_us);
            write_chunk_payload(&mut written, &pts_map, &slot, &c, &payload, &mut scratch).unwrap();
        }
        let map = pts_map.lock();
        assert_eq!(map.lookup(0).map(|e| (e.frame_id, e.capture_pts_us)), Some((70, 100)));
        assert_eq!(map.lookup(0).map(|e| e.is_keyframe), Some(true));
        assert_eq!(map.lookup(1).map(|e| (e.frame_id, e.capture_pts_us)), Some((71, 200)));
        assert_eq!(map.lookup(1).map(|e| e.is_keyframe), Some(false));
        assert_eq!(map.lookup(2).map(|e| (e.frame_id, e.capture_pts_us)), Some((72, 300)));
        assert_eq!(map.lookup(3), None);
        assert_eq!(slot.lookup_pts_hint(1, 1), 0);
    }

    #[test]
    fn invalid_frame_is_skipped_before_spawning_or_consuming_its_hint() {
        let slot = FrameSlot::new(None);
        let mut session = Session {
            ffmpeg: PathBuf::from("not-spawned-by-this-test"),
            slot: Arc::clone(&slot),
            running: None,
            av1_scratch: Vec::new(),
            publish_generation: Arc::new(Mutex::new(0)),
        };
        let mut invalid = chunk(16, 16, true);
        invalid.frame_id = 9;
        invalid.bitstream = Bytes::from_static(&[1, 2, 3]);
        slot.record_pts_hint(invalid.track_id, invalid.frame_id, 999);

        assert!(session.feed(invalid));
        assert!(session.running.is_none());
        assert_eq!(slot.lookup_pts_hint(1, 9), 999);
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "injected"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn failed_stdin_write_clears_pending_pts_state() {
        let slot = FrameSlot::new(None);
        let mut c = chunk_with_codec(16, 16, false, VideoCodec::H264);
        c.frame_id = 2;
        slot.record_pts_hint(c.track_id, c.frame_id, 444);
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));
        pts_map.lock().record_input(70, 111, false);
        let payload = h264_chunk_bytes();
        let mut scratch = Vec::new();

        let err = write_chunk_payload(&mut FailingWriter, &pts_map, &slot, &c, &payload, &mut scratch)
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        let map = pts_map.lock();
        assert!(map.entries.is_empty());
        assert_eq!(map.next_ordinal, 0);
        assert_eq!(slot.lookup_pts_hint(c.track_id, c.frame_id), 0);
    }

    #[test]
    fn av1_uses_the_low_overhead_obu_demuxer() {
        assert_eq!(input_demuxer(VideoCodec::Av1), "obu");
        assert_eq!(input_demuxer(VideoCodec::H264), "h264");
        assert_eq!(input_demuxer(VideoCodec::Hevc), "hevc");
    }


fn child_with_piped_stdin(sleep_ms: u32) -> (Child, ChildStdin) {
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("pwsh");
        command.args([
            "-NoProfile",
            "-Command",
            &format!("Start-Sleep -Milliseconds {sleep_ms}"),
        ]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("sleep {}", sleep_ms.div_ceil(1_000))]);
        command
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn test child");
    let stdin = child.stdin.take().expect("test child stdin");
    (child, stdin)
}

fn running_with_reader(
    session: &Session,
    generation: u64,
    reader: thread::JoinHandle<()>,
    sleep_ms: u32,
) -> Running {
    let (child, stdin) = child_with_piped_stdin(sleep_ms);
    Running {
        child,
        stdin,
        pts_map: Arc::new(Mutex::new(InputPtsMap::new())),
        sei_scratch: Vec::new(),
        width: 1,
        height: 1,
        codec: VideoCodec::H264,
        reader: Some(reader),
        publish_generation: Arc::clone(&session.publish_generation),
        generation,
    }
}

    #[test]
    fn restart_discards_unread_old_generation_frame_and_blocks_detached_reader() {
        let slot = FrameSlot::new(None);
        let publish_generation = Arc::new(Mutex::new(1));
        let mut session = Session {
            ffmpeg: PathBuf::from("not-spawned-by-this-test"),
            slot: Arc::clone(&slot),
            running: None,
            av1_scratch: Vec::new(),
            publish_generation: Arc::clone(&publish_generation),
        };
        assert!(publish_color32_if_current(
            &slot,
            &publish_generation,
            1,
            7,
            70,
            1_000,
            1,
            1,
            vec![egui::Color32::RED],
        ));

        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let reader_slot = Arc::clone(&slot);
        let reader_generation = Arc::clone(&publish_generation);
        let reader = thread::spawn(move || {
            release_rx.recv().expect("release detached reader");
            let published = publish_color32_if_current(
                &reader_slot,
                &reader_generation,
                1,
                7,
                71,
                1_100,
                1,
                1,
                vec![egui::Color32::BLUE],
            );
            done_tx.send(published).expect("detached reader result");
        });
        session.running = Some(running_with_reader(&session, 1, reader, 5_000));

        // This is the production restart path: real Running::shutdown waits for the child, times
        // out joining this blocked reader, detaches it, revokes generation, and clears the slot.
        Session::shutdown_running_for_restart(
            &mut session.running,
            &session.slot,
            &session.publish_generation,
        );
        assert!(slot.take().is_none(), "old pending frame cannot cross restart");
        assert_eq!(slot.decoded(), 1, "decoded counter remains monotonic");
        assert!(!generation_allows_publish(&publish_generation, 1));

        release_tx.send(()).expect("release detached old reader");
        assert!(!done_rx.recv_timeout(Duration::from_secs(1)).expect("detached result"));
        assert!(slot.take().is_none(), "revoked detached reader cannot publish");

        // A final reader publishes during ordinary Drop. It joins normally and its flushed frame
        // remains available because only the restart helper discards pending output.
        let flush_slot = Arc::clone(&slot);
        let flush_generation = Arc::clone(&publish_generation);
        let reader = thread::spawn(move || {
            assert!(publish_color32_if_current(
                &flush_slot,
                &flush_generation,
                2,
                7,
                72,
                2_000,
                2,
                1,
                vec![egui::Color32::GREEN, egui::Color32::GREEN],
            ));
        });
        session.running = Some(running_with_reader(&session, 2, reader, 0));
        drop(session);
        let current = slot.take().expect("final Drop flush frame");
        assert_eq!((current.frame_id, current.capture_pts_us, current.width), (72, 2_000, 2));
        assert_eq!(slot.decoded(), 2);
    }


    #[test]
    fn process_restart_clears_and_restarts_the_input_ordinal_space() {
        let mut first = InputPtsMap::new();
        first.record_input(70, 100, true);
        first.record_input(71, 200, false);
        first.clear();
        assert!(first.entries.is_empty());
        assert_eq!(first.next_ordinal, 0);
        assert_eq!(first.record_input(72, 300, true), 0);
        assert_eq!(
            first.lookup(0),
            Some(InputEntry {
                frame_id: 72,
                capture_pts_us: 300,
                is_keyframe: true
            })
        );
        assert_eq!(first.lookup(1), None, "old ordinals must not leak after a restart");

        // A fresh process starts with its own empty map and restarted ordinals.
        let mut second = InputPtsMap::new();
        assert!(second.entries.is_empty());
        assert_eq!(second.record_input(900, 9_000, true), 0);
        assert_eq!(second.lookup(0).map(|entry| (entry.frame_id, entry.capture_pts_us)), Some((900, 9_000)));
        assert_eq!(second.lookup(1), None);
    }

    #[test]
    fn bounded_input_map_degrades_only_evicted_frames_to_unknown_pts() {
        let mut pts_map = InputPtsMap::new();
        for ordinal in 0..=INPUT_PTS_CAPACITY as u64 {
            pts_map.record_input(ordinal as u32 + 70, 1_000 + ordinal, false);
        }
        assert_eq!(pts_map.entries.len(), INPUT_PTS_CAPACITY);
        assert_eq!(pts_map.lookup(0), None, "the oldest input was evicted");
        assert_eq!(pts_map.lookup(1).map(|entry| (entry.frame_id, entry.capture_pts_us)), Some((71, 1_001)));
        assert_eq!(
            pts_map.lookup(INPUT_PTS_CAPACITY as u64).map(|entry| entry.capture_pts_us),
            Some(1_000 + INPUT_PTS_CAPACITY as u64)
        );
    }

    fn record(n: u64, iskey: bool, coded: Option<u64>, sei: Option<u64>) -> ShowInfoRecord {
        ShowInfoRecord {
            n,
            iskey,
            coded_picture_number: coded,
            sei_ordinal: sei,
        }
    }

    #[test]
    fn showinfo_parser_accepts_real_ffmpeg_lines_and_coded_picture_number() {
        let real_line = "[Parsed_showinfo_2 @ 000001c58e3eb440] n:   0 pts:      0 pts_time:0       duration:  40000 duration_time:0.0333333 fmt:rgba cl:unspecified sar:1/1 s:64x64 i:P iskey:1 type:I checksum:F2C3F0E1 plane_checksum:[F2C3F0E1] mean:[64] stdev:[110.4]";
        assert_eq!(
            parse_showinfo_record_line(real_line),
            Some(record(0, true, None, None))
        );
        let real_b = "[Parsed_showinfo_2 @ 000001c58e3eb440] n:  12 pts: 480000 pts_time:0.4 duration:  40000 duration_time:0.0333333 fmt:rgba cl:unspecified sar:1/1 s:128x128 i:P iskey:0 type:B checksum:0 stdev:[0.0]";
        assert_eq!(
            parse_showinfo_record_line(real_b),
            Some(record(12, false, None, None))
        );
        let with_coded = "[Parsed_showinfo_3 @ 000000000000] n:   7 pts:  40000 pts_time:0.0333333 fmt:rgba cl:left sar:1/1 s:64x64 i:P iskey:1 type:I coded_picture_number:5 display_picture_number:0 checksum:AA";
        assert_eq!(
            parse_showinfo_record_line(with_coded),
            Some(record(7, true, Some(5), None))
        );
    }

    #[test]
    fn showinfo_parser_rejects_truncated_config_and_unrelated_lines() {
        let truncated_n = "[Parsed_showinfo_0 @ 0] n:";
        assert_eq!(parse_showinfo_record_line(truncated_n), None);
        let truncated_iskey = "[Parsed_showinfo_0 @ 0] n:   1 pts: 0 pts_time:0 iskey:";
        assert_eq!(parse_showinfo_record_line(truncated_iskey), None);
        let bad_iskey = "[Parsed_showinfo_0 @ 0] n: 1 pts: 0 iskey:2 type:I ";
        assert_eq!(parse_showinfo_record_line(bad_iskey), None);
        let bad_n = "[Parsed_showinfo_0 @ 0] n: x pts: 0 iskey:1 ";
        assert_eq!(parse_showinfo_record_line(bad_n), None);
        let config = "[Parsed_showinfo_0 @ 0] config in time_base: 1/1200000, frame_rate: 60/1";
        assert_eq!(parse_showinfo_record_line(config), None);
        let side = "[Parsed_showinfo_0 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID=x";
        assert_eq!(parse_showinfo_record_line(side), None);
        let other_log = "[h264 @ 0] unrelated n: 4 iskey:1";
        assert_eq!(parse_showinfo_record_line(other_log), None);
        let prefixed = "warning [Parsed_showinfo_0 @ 0] n: 4 pts: 0 iskey:1 ";
        assert_eq!(parse_showinfo_record_line(prefixed), None);
        let bad_coded = "[Parsed_showinfo_0 @ 0] n: 4 pts: 0 iskey:1 coded_picture_number: display_picture_number:0";
        assert_eq!(parse_showinfo_record_line(bad_coded), None);
    }

    #[test]
    fn showinfo_builder_attaches_injected_sei_and_skips_malformed_records() {
        let mut builder = ShowInfoBuilder::default();
        let frame = |n: u64, iskey: &str, typ: &str| {
            format!(
                "[Parsed_showinfo_2 @ 0] n: {n} pts: 0 pts_time:0 fmt:rgba iskey:{iskey} type:{typ} checksum:AA mean:[1] stdev:[0.0]"
            )
        };
        let lines = [
            "[Parsed_showinfo_2 @ 0] config in time_base: 1/1200000, frame_rate: 60/1".to_string(),
            frame(0, "1", "I"),
            "[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID=dc45e9bd-e6d9-48b7-962c-d820d923eeef".to_string(),
            "[Parsed_showinfo_2 @ 0] User Data=78323634".to_string(),
            format!("[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID={ORDINAL_SEI_UUID_TEXT}"),
            "[Parsed_showinfo_2 @ 0] User Data=0000000000000007".to_string(),
            "[Parsed_showinfo_2 @ 0] color_range:pc color_space:gbr".to_string(),
            // Malformed showinfo line is dropped; n matching self-heals on the next record.
            "[Parsed_showinfo_2 @ 0] n: 1 pts: 0 iskey:".to_string(),
            frame(1, "0", "B"),
            format!("[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID={ORDINAL_SEI_UUID_TEXT}"),
            "[Parsed_showinfo_2 @ 0] User Data=0000000000000008".to_string(),
            "[Parsed_showinfo_2 @ 0] color_range:unknown".to_string(),
            // A frame without our SEI still emits an unknown-ordinal record at block end.
            frame(2, "0", "P"),
            "[Parsed_showinfo_2 @ 0] color_range:unknown".to_string(),
        ];
        let mut emitted = Vec::new();
        for line in &lines {
            if let Some(record) = builder.push_line(line) {
                emitted.push(record);
            }
        }
        if let Some(record) = builder.finish() {
            emitted.push(record);
        }
        assert_eq!(
            emitted,
            vec![
                record(0, true, None, Some(7)),
                record(1, false, None, Some(8)),
                record(2, false, None, None),
            ]
        );
        assert_eq!(emitted[0].input_ordinal(), Some(7));
        assert_eq!(emitted[2].input_ordinal(), None);
    }

    #[test]
    fn showinfo_builder_parses_multiline_sei_dump_from_ffmpeg_5x() {
        let mut builder = ShowInfoBuilder::default();
        let frame = |n: u64, iskey: &str, typ: &str| {
            format!(
                "[Parsed_showinfo_2 @ 0] n: {n} pts: 0 pts_time:0 fmt:rgba iskey:{iskey} type:{typ} checksum:AA mean:[1] stdev:[0.0]"
            )
        };
        let lines = [
            frame(0, "1", "I"),
            "[Parsed_showinfo_2 @ 0]   side data - User Data Unregistered:".to_string(),
            "[Parsed_showinfo_2 @ 0] UUID=dc45e9bd-e6d9-48b7-962c-d820d923eeef".to_string(),
            "[Parsed_showinfo_2 @ 0] User Data=78323634".to_string(),
            // A second unregistered-SEI block starts fresh and delivers our ordinal on 5.x lines.
            "[Parsed_showinfo_2 @ 0]   side data - User Data Unregistered:".to_string(),
            format!("[Parsed_showinfo_2 @ 0] UUID={ORDINAL_SEI_UUID_TEXT}"),
            "[Parsed_showinfo_2 @ 0] User Data=0000000000000009".to_string(),
            "[Parsed_showinfo_2 @ 0] color_range:pc color_space:gbr".to_string(),
            frame(1, "0", "P"),
            "[Parsed_showinfo_2 @ 0]   side data - User Data Unregistered:".to_string(),
            format!("[Parsed_showinfo_2 @ 0] UUID={ORDINAL_SEI_UUID_TEXT}"),
            // The next side-data line clears the pending block before a stray User Data line.
            "[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID=dc45e9bd-e6d9-48b7-962c-d820d923eeef".to_string(),
            "[Parsed_showinfo_2 @ 0] User Data=78323634".to_string(),
            "[Parsed_showinfo_2 @ 0]   side data - User Data Unregistered:".to_string(),
            format!("[Parsed_showinfo_2 @ 0] UUID={ORDINAL_SEI_UUID_TEXT}"),
            "[Parsed_showinfo_2 @ 0] User Data=000000000000000A".to_string(),
            "[Parsed_showinfo_2 @ 0] alpha_mode:unspecified".to_string(),
            frame(2, "0", "P"),
            "[Parsed_showinfo_2 @ 0]   side data - User Data Unregistered:".to_string(),
            // color_range clears the pending block and emits the frame without our ordinal.
            "[Parsed_showinfo_2 @ 0] color_range:unknown".to_string(),
        ];
        let mut emitted = Vec::new();
        for line in &lines {
            if let Some(record) = builder.push_line(line) {
                emitted.push(record);
            }
        }
        if let Some(record) = builder.finish() {
            emitted.push(record);
        }
        assert_eq!(
            emitted,
            vec![
                record(0, true, None, Some(9)),
                record(1, false, None, Some(0xA)),
                record(2, false, None, None),
            ]
        );
    }

    #[test]
    fn showinfo_builder_parses_multiline_sei_dump_from_ffmpeg_6_1_and_8_1() {
        let mut builder = ShowInfoBuilder::default();
        let frame = |n: u64, iskey: &str, typ: &str| {
            format!(
                "[Parsed_showinfo_2 @ 0] n: {n} pts: 0 pts_time:0 fmt:rgba iskey:{iskey} type:{typ} checksum:AA mean:[1] stdev:[0.0]"
            )
        };
        let lines = [
            frame(0, "1", "I"),
            // 6.1+/7.1/8.1 prints the UUID on the side-data name line.
            format!("[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID={ORDINAL_SEI_UUID_TEXT}"),
            "[Parsed_showinfo_2 @ 0] User Data=000000000000000B".to_string(),
            "[Parsed_showinfo_2 @ 0] color_range:pc color_space:gbr".to_string(),
            frame(1, "0", "P"),
            // A pending block is cleared by the next frame line, so a later UUID cannot attach.
            "[Parsed_showinfo_2 @ 0]   side data - User Data Unregistered:".to_string(),
            frame(2, "0", "P"),
            format!("[Parsed_showinfo_2 @ 0] UUID={ORDINAL_SEI_UUID_TEXT}"),
            "[Parsed_showinfo_2 @ 0] User Data=000000000000000C".to_string(),
            "[Parsed_showinfo_2 @ 0] color_range:unknown".to_string(),
            frame(3, "0", "P"),
            "[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID=dc45e9bd-e6d9-48b7-962c-d820d923eeef".to_string(),
            "[Parsed_showinfo_2 @ 0] User Data=78323634".to_string(),
            "[Parsed_showinfo_2 @ 0] color_range:unknown".to_string(),
        ];
        let mut emitted = Vec::new();
        for line in &lines {
            if let Some(record) = builder.push_line(line) {
                emitted.push(record);
            }
        }
        if let Some(record) = builder.finish() {
            emitted.push(record);
        }
        assert_eq!(
            emitted,
            vec![
                record(0, true, None, Some(0xB)),
                record(1, false, None, None),
                record(2, false, None, None),
                record(3, false, None, None),
            ]
        );
    }

    #[test]
    fn probe_size_never_drops_below_the_ffmpeg_option_minimum() {
        assert_eq!(probe_size_for(1), MIN_PROBE_SIZE);
        assert_eq!(probe_size_for(31), MIN_PROBE_SIZE);
        assert_eq!(probe_size_for(32), 32);
        assert_eq!(probe_size_for(4096), 4096);
    }

    #[test]
    fn showinfo_builder_keeps_coded_picture_number_until_sei_is_attached() {
        let mut builder = ShowInfoBuilder::default();
        let frame = "[Parsed_showinfo_3 @ 0] n: 4 pts: 0 pts_time:0 fmt:rgba iskey:1 type:I coded_picture_number:7 display_picture_number:0 checksum:AA";
        assert_eq!(
            builder.push_line(frame),
            None,
            "coded_picture_number alone must not emit before the SEI block is parsed"
        );
        let side = format!(
            "[Parsed_showinfo_3 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID={ORDINAL_SEI_UUID_TEXT}"
        );
        assert_eq!(builder.push_line(&side), None);
        let emitted = builder
            .push_line("[Parsed_showinfo_3 @ 0] User Data=0000000000000002")
            .expect("User Data completes the record");
        assert_eq!(emitted, record(4, true, Some(7), Some(2)));
        assert_eq!(emitted.coded_picture_number, Some(7));
        assert_eq!(emitted.sei_ordinal, Some(2));
        assert_eq!(
            emitted.input_ordinal(),
            None,
            "disagreeing coded and SEI ordinals must resolve to unknown"
        );
        assert_eq!(
            builder.push_line("[Parsed_showinfo_3 @ 0] color_range:pc"),
            None
        );
        assert_eq!(builder.finish(), None);
    }

    #[test]
    fn our_sei_user_data_must_be_exactly_eight_bytes_of_hex() {
        assert_eq!(
            parse_our_user_data("[Parsed_showinfo_2 @ 0] User Data=0000000000000010"),
            Some(16)
        );
        assert_eq!(
            parse_our_user_data("[Parsed_showinfo_2 @ 0] User Data=ABCDEF0123456789"),
            Some(0xABCD_EF01_2345_6789)
        );
        assert_eq!(parse_our_user_data("User Data=0000"), None);
        assert_eq!(parse_our_user_data("User Data=000000000000000g"), None);
        assert_eq!(parse_our_user_data("unrelated line"), None);
    }

    #[test]
    fn input_ordinal_requires_sei_and_coded_agreement_when_both_exist() {
        assert_eq!(record(0, true, Some(4), None).input_ordinal(), None);
        assert_eq!(record(0, true, None, Some(4)).input_ordinal(), Some(4));
        assert_eq!(record(0, true, Some(4), Some(4)).input_ordinal(), Some(4));
        assert_eq!(record(0, true, Some(4), Some(5)).input_ordinal(), None);
        assert_eq!(record(0, true, None, None).input_ordinal(), None);
    }

    #[test]
    fn matching_record_by_n_discards_stale_records_and_bounds_attempts() {
        let (tx, rx) = mpsc::channel();
        for n in [0u64, 1, 2, 3] {
            tx.send(record(n, false, None, None)).unwrap();
        }
        let mut pending = VecDeque::new();
        let matched = take_matching_record(
            &rx,
            &mut pending,
            2,
            MAX_RECORD_PROBES,
            RECORD_WAIT_LIMIT,
        )
        .unwrap();
        assert_eq!(matched.n, 2, "stale n=0,1 are consumed before the match");
        // Only one record (n=3) remains; a two-attempt budget cannot find n=5 and discards the
        // stale n=3 record before the channel reports disconnect.
        assert_eq!(
            take_matching_record(&rx, &mut pending, 5, 2, Duration::from_millis(5)),
            None
        );
        assert!(pending.is_empty());
        drop(tx);
        assert_eq!(
            take_matching_record(&rx, &mut pending, 3, MAX_RECORD_PROBES, RECORD_WAIT_LIMIT),
            None,
            "disconnected channel returns unknown instead of blocking"
        );
    }

    #[test]
    fn matching_record_keeps_future_records_for_the_next_frame() {
        let (tx, rx) = mpsc::channel();
        for n in [0u64, 1, 3, 4] {
            tx.send(record(n, false, None, Some(n))).unwrap();
        }
        drop(tx);
        let mut pending = VecDeque::new();
        let mut map = InputPtsMap::new();
        for (index, pts) in [100u64, 200, 300, 400, 500].into_iter().enumerate() {
            map.record_input(70 + index as u32, pts, false);
        }
        let mut aligned = true;
        let meta = |frame_id: u32, capture_pts_us: u64| ResolvedFrameMeta {
            frame_id,
            capture_pts_us,
        };

        let first = take_matching_record(
            &rx,
            &mut pending,
            0,
            MAX_RECORD_PROBES,
            RECORD_WAIT_LIMIT,
        )
        .expect("n=0 matches");
        assert_eq!(resolve_record_meta(&first, &map, &mut aligned), meta(70, 100));
        let second = take_matching_record(
            &rx,
            &mut pending,
            1,
            MAX_RECORD_PROBES,
            RECORD_WAIT_LIMIT,
        )
        .expect("n=1 matches");
        assert_eq!(resolve_record_meta(&second, &map, &mut aligned), meta(71, 200));

        // n=3 arrives while n=2 is expected: keep n=3 and publish n=2 as unknown without waiting.
        let started = Instant::now();
        let missing = take_matching_record(
            &rx,
            &mut pending,
            2,
            MAX_RECORD_PROBES,
            RECORD_WAIT_LIMIT,
        );
        assert_eq!(missing, None);
        assert_eq!(
            missing
                .as_ref()
                .map_or(ResolvedFrameMeta::default(), |record| {
                    resolve_record_meta(record, &map, &mut aligned)
                }),
            ResolvedFrameMeta::default()
        );
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "a buffered future record must not wait for the record timeout"
        );

        // The next frame matches the retained future record immediately, even with no timeout.
        let third = take_matching_record(&rx, &mut pending, 3, MAX_RECORD_PROBES, Duration::ZERO)
            .expect("future record n=3 must stay buffered");
        assert_eq!(third.n, 3);
        assert_eq!(resolve_record_meta(&third, &map, &mut aligned), meta(73, 400));
        assert!(aligned);
        let fourth = take_matching_record(
            &rx,
            &mut pending,
            4,
            MAX_RECORD_PROBES,
            RECORD_WAIT_LIMIT,
        )
        .expect("record n=4 must remain in the channel");
        assert_eq!(fourth.n, 4);
        assert_eq!(resolve_record_meta(&fourth, &map, &mut aligned), meta(74, 500));
    }

    #[test]
    fn matching_record_times_out_within_its_budget() {
        let (tx, rx) = mpsc::channel::<ShowInfoRecord>();
        let mut pending = VecDeque::new();
        let started = Instant::now();
        let matched = take_matching_record(
            &rx,
            &mut pending,
            0,
            MAX_RECORD_PROBES,
            Duration::from_millis(15),
        );
        let elapsed = started.elapsed();
        assert_eq!(matched, None);
        assert!(
            elapsed < Duration::from_secs(1),
            "wait must stay bounded, took {elapsed:?}"
        );
        // A future record is retained immediately; the old implementation consumed it and waited.
        tx.send(record(1, false, None, None)).unwrap();
        tx.send(record(2, false, None, None)).unwrap();
        let started = Instant::now();
        assert_eq!(
            take_matching_record(&rx, &mut pending, 0, 2, Duration::from_millis(500)),
            None
        );
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "retaining a future record must return without waiting for the timeout"
        );
        assert_eq!(pending.front().map(|record| record.n), Some(1));
        assert_eq!(
            take_matching_record(&rx, &mut pending, 1, 2, Duration::ZERO).map(|record| record.n),
            Some(1)
        );
        assert!(pending.is_empty());
        assert_eq!(
            take_matching_record(&rx, &mut pending, 2, 2, Duration::ZERO).map(|record| record.n),
            Some(2)
        );
        drop(tx);
    }

    #[test]
    fn iskey_mismatch_trips_the_alignment_guard_for_the_rest_of_the_process() {
        let mut map = InputPtsMap::new();
        map.record_input(70, 100, true);
        map.record_input(71, 200, false);
        let mut aligned = true;
        let known = ResolvedFrameMeta {
            frame_id: 70,
            capture_pts_us: 100,
        };
        assert_eq!(
            resolve_record_meta(&record(0, true, None, Some(0)), &map, &mut aligned),
            known
        );
        assert!(aligned);
        // Ordinal 1 is mapped to a non-keyframe, but the record claims keyframe: misalignment.
        assert_eq!(
            resolve_record_meta(&record(1, true, None, Some(1)), &map, &mut aligned),
            ResolvedFrameMeta::default()
        );
        assert!(!aligned);
        // Even a later self-consistent record stays unknown until the process restarts.
        assert_eq!(
            resolve_record_meta(&record(2, false, None, Some(1)), &map, &mut aligned),
            ResolvedFrameMeta::default()
        );
        let mut restarted = true;
        assert_eq!(
            resolve_record_meta(&record(0, true, None, Some(0)), &map, &mut restarted),
            known
        );
    }

    #[test]
    fn missing_or_unknown_ordinal_yields_zero_without_tripping_the_guard() {
        let mut map = InputPtsMap::new();
        map.record_input(70, 100, false);
        map.record_input(71, 200, true);
        let mut aligned = true;
        // No ordinal at all (for example a frame whose record was lost).
        assert_eq!(
            resolve_record_meta(&record(0, false, None, None), &map, &mut aligned),
            ResolvedFrameMeta::default()
        );
        // Ordinal not in the map (dropped picture or evicted entry).
        assert_eq!(
            resolve_record_meta(&record(1, false, None, Some(9)), &map, &mut aligned),
            ResolvedFrameMeta::default()
        );
        assert!(aligned, "missing mappings must not poison later frames");
        assert_eq!(
            resolve_record_meta(&record(2, true, None, Some(1)), &map, &mut aligned),
            ResolvedFrameMeta {
                frame_id: 71,
                capture_pts_us: 200,
            }
        );
    }

    #[test]
    fn drain_stderr_survives_invalid_utf8_and_emits_records() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0xff, 0xfe, b' ', b'b', b'a', b'd', b'\n']);
        bytes.extend_from_slice(
            b"[Parsed_showinfo_2 @ 0] n: 0 pts: 0 pts_time:0 fmt:rgba iskey:1 type:I checksum:AA\r\n",
        );
        bytes.extend_from_slice(
            format!("[Parsed_showinfo_2 @ 0]   side data - H.26[45] User Data Unregistered SEI message: UUID={ORDINAL_SEI_UUID_TEXT}\n").as_bytes(),
        );
        bytes.extend_from_slice(b"[Parsed_showinfo_2 @ 0] User Data=0000000000000003\n");
        bytes.extend_from_slice(b"[Parsed_showinfo_2 @ 0] color_range:unknown\n");
        bytes.extend_from_slice(&[0xc3, 0x28, b'\n']);
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        drain_stderr(std::io::Cursor::new(bytes), tx);
        let emitted = rx.try_iter().collect::<Vec<_>>();
        assert_eq!(emitted, vec![record(0, true, None, Some(3))]);
    }

    // --- Real FFmpeg integration helpers ---

    #[derive(Debug, Clone)]
    struct TestAu {
        bytes: Vec<u8>,
        is_keyframe: bool,
    }

    #[derive(Debug)]
    struct PreparedStream {
        codec: VideoCodec,
        width: u32,
        height: u32,
        chunks: Vec<TestAu>,
        pts_by_chunk: Vec<u64>,
        ref_luma: Vec<u32>,
        expected_pts_by_content: Vec<Option<u64>>,
    }

    impl PreparedStream {
        fn content_index_for_luma(&self, luma: u32) -> Option<usize> {
            self.ref_luma
                .iter()
                .enumerate()
                .map(|(index, &reference)| {
                    (index, luma.abs_diff(reference))
                })
                .min_by_key(|&(_, diff)| diff)
                .and_then(|(index, diff)| (diff <= CONTENT_LUMA_TOLERANCE).then_some(index))
        }
    }

    #[derive(Debug, Clone)]
    struct CapturedFrame {
        width: u32,
        height: u32,
        frame_id: u32,
        capture_pts_us: u64,
        luma: u32,
    }

    fn mean_r(rgba: &[u8]) -> u32 {
        let mut sum = 0u64;
        let mut count = 0u64;
        for pixel in rgba.chunks_exact(4) {
            sum += u64::from(pixel[0]);
            count += 1;
        }
        if count == 0 {
            0
        } else {
            (sum / count) as u32
        }
    }

    fn encode_test_stream(
        ffmpeg: &Path,
        codec: VideoCodec,
        width: u32,
        height: u32,
        frames: u32,
        bframes: u32,
        all_intra: bool,
    ) -> Vec<u8> {
        let source = format!(
            "nullsrc=s={width}x{height}:r=30,geq=lum='16+N*8':cb=128:cr=128"
        );
        let mut command = Command::new(ffmpeg);
        command
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg(&source)
            .arg("-frames:v")
            .arg(frames.to_string())
            .arg("-c:v");
        match codec {
            VideoCodec::H264 => {
                command
                    .arg("libx264")
                    .arg("-preset")
                    .arg("medium")
                    .arg("-bf")
                    .arg(bframes.to_string())
                    .arg("-g")
                    .arg(if all_intra { 1 } else { frames }.to_string())
                    .arg("-qp")
                    .arg("1")
                    .arg("-pix_fmt")
                    .arg("yuv420p")
                    .arg("-x264-params")
                    .arg("aud=1:repeat-headers=1")
                    .arg("-f")
                    .arg("h264");
            }
            VideoCodec::Hevc => {
                let keyint = if all_intra { 1 } else { frames };
                command
                    .arg("libx265")
                    .arg("-preset")
                    .arg("fast")
                    .arg("-pix_fmt")
                    .arg("yuv420p")
                    .arg("-x265-params")
                    .arg(format!(
                        "keyint={keyint}:min-keyint={keyint}:bframes={bframes}:b-adapt=0:scenecut=0:aud=1:repeat-headers=1:log-level=error"
                    ))
                    .arg("-f")
                    .arg("hevc");
            }
            VideoCodec::Av1 => panic!("test encoder does not support AV1"),
        }
        let output = command
            .arg("pipe:1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("spawn test encoder ffmpeg");
        assert!(
            output.status.success() && !output.stdout.is_empty(),
            "test encoder for {codec:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn split_access_units(stream: &[u8], codec: VideoCodec) -> Vec<TestAu> {
        assert!(
            matches!(codec, VideoCodec::H264 | VideoCodec::Hevc),
            "Annex-B splitting only applies to H.264 and HEVC"
        );
        let mut nals: Vec<(usize, u8)> = Vec::new();
        let mut i = 0usize;
        while i + 3 <= stream.len() {
            if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
                let start = if i > 0 && stream[i - 1] == 0 { i - 1 } else { i };
                let header = i + 3;
                if header < stream.len() {
                    let nal_type = match codec {
                        VideoCodec::H264 => stream[header] & 0x1f,
                        VideoCodec::Hevc => (stream[header] >> 1) & 0x3f,
                        VideoCodec::Av1 => unreachable!(),
                    };
                    nals.push((start, nal_type));
                }
                i = header.max(i + 1);
            } else {
                i += 1;
            }
        }
        let aud_type = match codec {
            VideoCodec::H264 => 9,
            VideoCodec::Hevc => 35,
            VideoCodec::Av1 => unreachable!(),
        };
        let aud_starts: Vec<usize> = nals
            .iter()
            .filter_map(|&(start, nal_type)| (nal_type == aud_type).then_some(start))
            .collect();
        assert!(
            !aud_starts.is_empty(),
            "{codec:?} test stream must contain AUD NAL units"
        );
        let mut chunks = Vec::with_capacity(aud_starts.len());
        for (index, &start) in aud_starts.iter().enumerate() {
            let end = aud_starts.get(index + 1).copied().unwrap_or(stream.len());
            let is_keyframe = nals.iter().any(|&(nal_start, nal_type)| {
                if nal_start < start || nal_start >= end {
                    return false;
                }
                match codec {
                    VideoCodec::H264 => nal_type == 5,
                    VideoCodec::Hevc => matches!(nal_type, 19 | 20),
                    VideoCodec::Av1 => false,
                }
            });
            chunks.push(TestAu {
                bytes: stream[start..end].to_vec(),
                is_keyframe,
            });
        }
        chunks
    }

    fn run_reference_ffmpeg(
        ffmpeg: &Path,
        codec: VideoCodec,
        width: u32,
        height: u32,
        input: &[u8],
    ) -> (Vec<u8>, String) {
        let demuxer = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => panic!("reference decoder does not exercise AV1"),
        };
        let filter = format!(
            "scale={width}:{height}:flags=lanczos+accurate_rnd+full_chroma_int+full_chroma_inp,format=rgba,showinfo"
        );
        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "info",
                "-nostats",
                "-f",
                demuxer,
                "-framerate",
                "60",
                "-flags",
                "low_delay",
                "-i",
                "pipe:0",
                "-fps_mode",
                "passthrough",
                "-vf",
                &filter,
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn reference ffmpeg");
        child
            .stdin
            .take()
            .expect("reference stdin")
            .write_all(input)
            .expect("write reference input");
        let output = child.wait_with_output().expect("reference ffmpeg output");
        assert!(
            output.status.success(),
            "reference ffmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        (
            output.stdout,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    fn reference_means(raw: &[u8], frame_bytes: usize) -> Vec<u32> {
        raw.chunks_exact(frame_bytes).map(mean_r).collect()
    }

    fn oracle_ordinals(stderr: &str) -> Vec<u64> {
        let mut ordinals = Vec::new();
        let mut waiting = false;
        for line in stderr.lines() {
            if line.contains("side data - ") {
                waiting = line.contains(ORDINAL_SEI_UUID_TEXT);
            } else if line.contains("User Data=") {
                if waiting {
                    if let Some(ordinal) = parse_our_user_data(line) {
                        ordinals.push(ordinal);
                    }
                }
                waiting = false;
            }
        }
        ordinals
    }

    fn prepare_stream(
        ffmpeg: &Path,
        codec: VideoCodec,
        width: u32,
        height: u32,
        frames: u32,
        bframes: u32,
        all_intra: bool,
        base_pts: u64,
        skip_fed_index: Option<usize>,
    ) -> PreparedStream {
        let stream = encode_test_stream(ffmpeg, codec, width, height, frames, bframes, all_intra);
        let all_chunks = split_access_units(&stream, codec);
        assert_eq!(
            all_chunks.len(),
            frames as usize,
            "{codec:?} encoder must emit one AUD per frame"
        );
        let frame_bytes = width as usize * height as usize * 4;

        // Reference brightness of each presentation-order source picture (content index N).
        let (reference_raw, _) = run_reference_ffmpeg(ffmpeg, codec, width, height, &stream);
        let ref_luma = reference_means(&reference_raw, frame_bytes);
        assert_eq!(ref_luma.len(), frames as usize);

        // Fed chunks keep their relative order; one decode-order chunk may be dropped.
        let mut chunks = Vec::new();
        for (index, chunk) in all_chunks.into_iter().enumerate() {
            if skip_fed_index == Some(index) {
                continue;
            }
            chunks.push(chunk);
        }
        let pts_by_chunk: Vec<u64> = (0..chunks.len())
            .map(|index| base_pts + index as u64 * 10_000)
            .collect();

        // Ground truth: inject the same ordinal SEI into a reference CLI decode and read back
        // which chunk ordinal each presentation-order picture came from. No production reader or
        // guard is involved, so the production test detects mapping bugs independently.
        let mut decorated_stream = Vec::new();
        let mut scratch = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let decorated = append_with_ordinal_sei(codec, &chunk.bytes, index as u64, &mut scratch);
            assert!(decorated, "test chunk must contain a VCL NAL unit");
            decorated_stream.extend_from_slice(&scratch);
        }
        let (oracle_raw, oracle_stderr) =
            run_reference_ffmpeg(ffmpeg, codec, width, height, &decorated_stream);
        let oracle_luma = reference_means(&oracle_raw, frame_bytes);
        let ordinals = oracle_ordinals(&oracle_stderr);
        assert_eq!(
            oracle_luma.len(),
            chunks.len(),
            "{codec:?} reference decode must emit one frame per fed chunk"
        );
        if ordinals.len() != oracle_luma.len() {
            let diag: Vec<&str> = oracle_stderr
                .lines()
                .filter(|line| {
                    line.contains("side data")
                        || line.contains("User Data")
                        || line.contains(" n:")
                })
                .take(12)
                .collect();
            eprintln!("oracle stderr diagnostic:\n{}", diag.join("\n"));
        }
        assert_eq!(
            ordinals.len(),
            oracle_luma.len(),
            "every {codec:?} reference frame must carry the injected SEI ordinal"
        );

        let mut expected_pts_by_content = vec![None; frames as usize];
        for (&luma, &ordinal) in oracle_luma.iter().zip(ordinals.iter()) {
            let content = ref_luma
                .iter()
                .enumerate()
                .map(|(index, &reference)| (index, luma.abs_diff(reference)))
                .min_by_key(|&(_, diff)| diff)
                .and_then(|(index, diff)| (diff <= CONTENT_LUMA_TOLERANCE).then_some(index))
                .expect("reference frame brightness must match a source content index");
            let chunk_index = usize::try_from(ordinal).expect("ordinal fits usize");
            expected_pts_by_content[content] = Some(pts_by_chunk[chunk_index]);
        }

        PreparedStream {
            codec,
            width,
            height,
            chunks,
            pts_by_chunk,
            ref_luma,
            expected_pts_by_content,
        }
    }

    fn feed_stream(
        tx: &Sender<EncodedChunk>,
        slot: &FrameSlot,
        track_id: u16,
        stream: &PreparedStream,
        next_frame_id: &mut u32,
    ) {
        for (index, chunk) in stream.chunks.iter().enumerate() {
            let frame_id = *next_frame_id;
            *next_frame_id = next_frame_id.wrapping_add(1);
            slot.record_pts_hint(track_id, frame_id, stream.pts_by_chunk[index]);
            tx.send(EncodedChunk {
                track_id,
                frame_id,
                bitstream: Bytes::copy_from_slice(&chunk.bytes),
                aux_chroma_bitstream: None,
                width: stream.width,
                height: stream.height,
                is_keyframe: chunk.is_keyframe,
                is_intra_refresh: false,
                codec: stream.codec,
                chroma: ChromaFormat::Yuv420,
            })
            .expect("receiver must stay alive");
        }
    }

    fn run_production_and_collect(ffmpeg: &Path, streams: &[&PreparedStream]) -> Vec<CapturedFrame> {
        let slot = FrameSlot::new(None);
        let (captured_tx, captured_rx) = mpsc::channel::<CapturedFrame>();
        let sink_tx = captured_tx.clone();
        slot.set_rgba_sink(Some(Arc::new(move |view| {
            let _ = sink_tx.send(CapturedFrame {
                width: view.width,
                height: view.height,
                frame_id: view.frame_id,
                capture_pts_us: view.capture_pts_us,
                luma: mean_r(view.rgba),
            });
        })));
        let stop = Arc::new(AtomicBool::new(false));
        let (chunk_tx, chunk_rx) = mpsc::channel();
        let run_slot = Arc::clone(&slot);
        let run_ffmpeg = ffmpeg.to_path_buf();
        let handle = thread::spawn(move || {
            run(chunk_rx, run_slot, stop, Some(run_ffmpeg), None, None);
        });

        let mut next_frame_id = 1u32;
        for (index, stream) in streams.iter().enumerate() {
            let track_id = (index + 1) as u16;
            feed_stream(&chunk_tx, &slot, track_id, stream, &mut next_frame_id);
        }
        drop(chunk_tx);
        handle.join().expect("production decoder thread must exit");
        drop(captured_tx);
        drop(slot);

        // Frames decoded while FFmpeg flushes at EOF may be published after the decoder thread
        // joins; drain until the slot sink disconnects so unexpected extra frames fail the exact
        // count assertions instead of silently passing early.
        let mut frames = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        let disconnected = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break false;
            }
            match captured_rx.recv_timeout(remaining) {
                Ok(frame) => frames.push(frame),
                Err(RecvTimeoutError::Disconnected) => break true,
                Err(RecvTimeoutError::Timeout) => break false,
            }
        };
        assert!(
            disconnected,
            "frame sink must disconnect after the decoder exits"
        );
        frames
    }

    fn assert_frames_match_content(
        frames: &[CapturedFrame],
        streams: &[&PreparedStream],
    ) -> usize {
        let mut nonzero = 0usize;
        for frame in frames {
            let (stream_index, stream) = streams
                .iter()
                .enumerate()
                .find(|(_, stream)| stream.width == frame.width && stream.height == frame.height)
                .unwrap_or_else(|| {
                    panic!(
                        "published frame {}x{} does not match any fed stream",
                        frame.width, frame.height
                    )
                });
            let content = stream
                .content_index_for_luma(frame.luma)
                .unwrap_or_else(|| {
                    panic!(
                        "frame {}x{} luma {} does not match generated content",
                        frame.width, frame.height, frame.luma
                    )
                });
            let expected = stream.expected_pts_by_content[content].unwrap_or_else(|| {
                panic!("decoded content {content} was not present in the fed stream")
            });
            if frame.capture_pts_us == 0 {
                continue;
            }
            let chunk_index = stream
                .pts_by_chunk
                .iter()
                .position(|&pts| pts == expected)
                .expect("expected PTS must belong to a fed chunk");
            let fed_offset: usize = streams[..stream_index]
                .iter()
                .map(|stream| stream.chunks.len())
                .sum();
            let expected_frame_id = (fed_offset + chunk_index + 1) as u32;
            assert_eq!(
                frame.frame_id, expected_frame_id,
                "frame content {content} ({}x{}, PTS {}) published host frame_id {} but belongs to fed chunk {}",
                frame.width, frame.height, frame.capture_pts_us, frame.frame_id, expected_frame_id
            );
            assert_eq!(
                frame.capture_pts_us, expected,
                "frame content {content} ({}x{}, frame_id {}) published PTS {} but belongs to chunk with PTS {}",
                frame.width, frame.height, frame.frame_id, frame.capture_pts_us, expected
            );
            nonzero += 1;
        }
        nonzero
    }

    fn require_ffmpeg() -> PathBuf {
        crate::decode::find_ffmpeg("")
            .expect("real FFmpeg integration test requires an ffmpeg executable in PATH or settings")
    }

    fn assert_first_frame_without_eof(ffmpeg: &Path, stream: &PreparedStream) {
        let slot = FrameSlot::new(None);
        let (captured_tx, captured_rx) = mpsc::channel::<CapturedFrame>();
        let sink_tx = captured_tx.clone();
        slot.set_rgba_sink(Some(Arc::new(move |view| {
            let _ = sink_tx.send(CapturedFrame {
                width: view.width,
                height: view.height,
                frame_id: view.frame_id,
                capture_pts_us: view.capture_pts_us,
                luma: mean_r(view.rgba),
            });
        })));
        let stop = Arc::new(AtomicBool::new(false));
        let run_stop = Arc::clone(&stop);
        let (chunk_tx, chunk_rx) = mpsc::channel();
        let run_slot = Arc::clone(&slot);
        let run_ffmpeg = ffmpeg.to_path_buf();
        let handle = thread::spawn(move || {
            run(chunk_rx, run_slot, run_stop, Some(run_ffmpeg), None, None);
        });

        let first = &stream.chunks[0];
        let track_id = 7u16;
        slot.record_pts_hint(track_id, 1, stream.pts_by_chunk[0]);
        let started = Instant::now();
        chunk_tx
            .send(EncodedChunk {
                track_id,
                frame_id: 1,
                bitstream: Bytes::copy_from_slice(&first.bytes),
                aux_chroma_bitstream: None,
                width: stream.width,
                height: stream.height,
                is_keyframe: first.is_keyframe,
                is_intra_refresh: false,
                codec: stream.codec,
                chroma: ChromaFormat::Yuv420,
            })
            .expect("decoder receiver must stay alive");

        // Keep chunk_tx alive (stdin stays open) and do not join the decoder thread while waiting.
        let frame = captured_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|err| {
                panic!(
                    "first {:?} frame must be published without EOF: {err}",
                    stream.codec
                )
            });
        let elapsed = started.elapsed();
        eprintln!(
            "first frame published without EOF in {} ms ({:?})",
            elapsed.as_millis(),
            stream.codec
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "first frame must arrive within the 2s deadline, took {elapsed:?}"
        );
        assert!(
            !handle.is_finished(),
            "decoder must still be running with stdin open when the first frame arrives"
        );
        assert_eq!(frame.width, stream.width);
        assert_eq!(frame.height, stream.height);
        assert_eq!(frame.frame_id, 1);
        assert_eq!(frame.capture_pts_us, stream.pts_by_chunk[0]);
        assert_eq!(
            stream.content_index_for_luma(frame.luma),
            Some(0),
            "first published picture must be the first source frame"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(chunk_tx);
        handle.join().expect("decoder thread must exit after stop");
        drop(captured_tx);
        drop(slot);
    }

    #[test]
    #[ignore = "requires ffmpeg with libx264"]
    fn real_ffmpeg_maps_pts_by_picture_content_across_reorder_drops_and_restart() {
        let ffmpeg = require_ffmpeg();

        // Scenario 1: normal presentation order (no B-frames), 12 frames.
        let normal = prepare_stream(
            &ffmpeg,
            VideoCodec::H264,
            128,
            128,
            12,
            0,
            false,
            1_000_000,
            None,
        );
        let frames = run_production_and_collect(&ffmpeg, &[&normal]);
        assert_eq!(frames.len(), normal.chunks.len() + 1, "normal stream frames");
        let nonzero = assert_frames_match_content(&frames, &[&normal]);
        assert_eq!(nonzero, frames.len(), "normal stream should resolve every PTS");

        // Scenario 2: B-frame reordering. The ground-truth oracle confirms the stream reordered.
        let reordered = prepare_stream(
            &ffmpeg,
            VideoCodec::H264,
            128,
            128,
            12,
            2,
            false,
            2_000_000,
            None,
        );
        let reordered_oracle: HashSet<usize> = reordered
            .expected_pts_by_content
            .iter()
            .enumerate()
            .filter_map(|(content, &pts)| {
                let chunk = reordered
                    .pts_by_chunk
                    .iter()
                    .position(|&candidate| Some(candidate) == pts)?;
                (chunk != content).then_some(content)
            })
            .collect();
        assert!(
            !reordered_oracle.is_empty(),
            "encoder must produce B-frame reordering for this scenario"
        );
        let frames = run_production_and_collect(&ffmpeg, &[&reordered]);
        assert_eq!(
            frames.len(),
            reordered.chunks.len() + 1,
            "reordered stream frames"
        );
        let nonzero = assert_frames_match_content(&frames, &[&reordered]);
        assert_eq!(nonzero, frames.len(), "reordered stream should resolve every PTS");

        // Scenario 3: one chunk is deliberately skipped (all-intra so remaining pictures stay
        // independently decodable and the dropped content must never appear).
        let dropped = prepare_stream(
            &ffmpeg,
            VideoCodec::H264,
            128,
            128,
            12,
            0,
            true,
            3_000_000,
            Some(5),
        );
        assert!(dropped.expected_pts_by_content[5].is_none());
        let expected_dropped_frames = dropped.chunks.len() + 1;
        let frames = run_production_and_collect(&ffmpeg, &[&dropped]);
        assert_eq!(
            frames.len(),
            expected_dropped_frames,
            "dropped-chunk stream frames"
        );
        let nonzero = assert_frames_match_content(&frames, &[&dropped]);
        assert_eq!(
            nonzero,
            frames.len(),
            "dropped-chunk stream should resolve every PTS"
        );

        // Scenario 4: changing width restarts the FFmpeg process; both streams must keep exact
        // PTS mapping across the restart.
        let first = prepare_stream(
            &ffmpeg,
            VideoCodec::H264,
            128,
            128,
            8,
            2,
            false,
            4_000_000,
            None,
        );
        let second = prepare_stream(
            &ffmpeg,
            VideoCodec::H264,
            160,
            96,
            10,
            2,
            false,
            5_000_000,
            None,
        );
        let expected = first.chunks.len() + 1 + second.chunks.len() + 1;
        let frames = run_production_and_collect(&ffmpeg, &[&first, &second]);
        assert_eq!(frames.len(), expected, "restarted stream frames");
        let nonzero = assert_frames_match_content(&frames, &[&first, &second]);
        assert_eq!(
            nonzero,
            frames.len(),
            "restarted streams should resolve every PTS"
        );
    }

    #[test]
    #[ignore = "requires ffmpeg with libx264"]
    fn real_ffmpeg_publishes_the_first_frame_without_closing_stdin() {
        let ffmpeg = require_ffmpeg();
        let stream = prepare_stream(
            &ffmpeg,
            VideoCodec::H264,
            128,
            128,
            4,
            0,
            false,
            6_000_000,
            None,
        );
        assert_first_frame_without_eof(&ffmpeg, &stream);
    }

    #[test]
    #[ignore = "requires ffmpeg with libx265"]
    fn real_ffmpeg_hevc_maps_pts_by_picture_content_and_publishes_the_first_frame() {
        let ffmpeg = require_ffmpeg();

        // Reordered HEVC: the injected ordinal SEI must preserve each picture's input PTS.
        let reordered = prepare_stream(
            &ffmpeg,
            VideoCodec::Hevc,
            128,
            128,
            10,
            2,
            false,
            7_000_000,
            None,
        );
        let reordered_oracle: HashSet<usize> = reordered
            .expected_pts_by_content
            .iter()
            .enumerate()
            .filter_map(|(content, &pts)| {
                let chunk = reordered
                    .pts_by_chunk
                    .iter()
                    .position(|&candidate| Some(candidate) == pts)?;
                (chunk != content).then_some(content)
            })
            .collect();
        assert!(
            !reordered_oracle.is_empty(),
            "HEVC encoder must produce reordering for this scenario"
        );
        let frames = run_production_and_collect(&ffmpeg, &[&reordered]);
        assert_eq!(
            frames.len(),
            reordered.chunks.len() + 1,
            "HEVC reordered stream frames"
        );
        let nonzero = assert_frames_match_content(&frames, &[&reordered]);
        assert_eq!(
            nonzero,
            frames.len(),
            "HEVC reordered stream should resolve every PTS"
        );

        // No-reorder HEVC proves the probe double write publishes a first frame without EOF.
        let plain = prepare_stream(
            &ffmpeg,
            VideoCodec::Hevc,
            128,
            128,
            4,
            0,
            false,
            8_000_000,
            None,
        );
        assert_first_frame_without_eof(&ffmpeg, &plain);
    }
}
