//! FFmpeg subprocess decoder: Annex-B H.264/HEVC or low-overhead AV1 OBU in, raw RGBA8 out.
//!
//! This is the fallback backend: on Windows it takes over when Media Foundation refuses the
//! stream, on macOS when VideoToolbox fails, and on other targets it is the only backend. The
//! decoder loop feeds encoded frames to the `ffmpeg` process's stdin while a detached reader
//! thread turns its decoded stdout into raw `RGBA8` pictures.
//!
//! Input is validated per frame: H.264/HEVC chunks must start with an Annex-B start code, and
//! AV1 chunks are sanitized to a valid low-overhead OBU stream (stripping trailing FEC zero
//! padding) before being written. The process starts on the first keyframe, intra-refresh frame,
//! or AV1 chunk with a sequence header, and restarts when codec, width or height changes.
//! Decoded frames are published with monotonically increasing sequence numbers as `frame_id`.
//! Capture timestamps are resolved from the original encoded-frame hints before each stdin write;
//! FFmpeg's output-side `metadata` filter reports the corresponding input ordinal on stderr.
//!
//! Decoding stays off the network callback: output is produced directly as `RGBA8` using
//! full-chroma accurate `swscale` flags so 4:4:4 chroma precision is preserved and no main-thread
//! `BGRA -> RGBA` swizzle is required.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_proto::VideoCodec;
use tracing::{info, warn};

use super::{DecodeGate, FrameSlot, RecvOutcome, recv_allowed};
use crate::av1;
use crate::viewer::EncodedChunk;

/// Maximum number of written inputs awaiting an output-side timestamp.
const INPUT_PTS_CAPACITY: usize = 128;
/// Maximum number of parsed output ordinals buffered between the stderr and stdout readers.
const OUTPUT_PTS_CHANNEL_CAPACITY: usize = 8;

/// Associates FFmpeg input ordinals with host capture timestamps.
///
/// Raw RGBA output carries no timestamps, so the `metadata` filter reports each output frame's
/// demuxer PTS. With a 60 fps raw input and `settb=1/60`, that PTS is the zero-based stdin frame
/// ordinal. Entries skipped by the decoder are drained when a later ordinal arrives, preventing a
/// permanent FIFO shift. Evicted, missing, duplicate and out-of-order entries return unknown (0).
struct InputPtsMap {
    /// Ordinal assigned to the next stdin write.
    next_ordinal: u64,
    /// Contiguous suffix of input ordinals and their capture timestamps; zero means unknown.
    pending: VecDeque<(u64, u64)>,
}

impl InputPtsMap {
    fn new() -> Self {
        Self {
            next_ordinal: 0,
            pending: VecDeque::with_capacity(INPUT_PTS_CAPACITY),
        }
    }

    /// Reserves the next input ordinal before the corresponding write starts.
    fn record_input(&mut self, capture_pts_us: u64) -> u64 {
        let ordinal = self.next_ordinal;
        self.next_ordinal = self.next_ordinal.wrapping_add(1);
        if self.pending.len() >= INPUT_PTS_CAPACITY {
            self.pending.pop_front();
        }
        self.pending.push_back((ordinal, capture_pts_us));
        ordinal
    }

    /// Resolves one output ordinal, discarding older inputs that the decoder will no longer emit.
    fn take_output(&mut self, output_ordinal: u64) -> u64 {
        let Some(&(first_ordinal, _)) = self.pending.front() else {
            return 0;
        };
        if output_ordinal < first_ordinal || output_ordinal >= self.next_ordinal {
            return 0;
        }
        let Ok(skip) = usize::try_from(output_ordinal - first_ordinal) else {
            return 0;
        };
        if skip >= self.pending.len() {
            return 0;
        }
        self.pending.drain(..skip);
        self.pending
            .pop_front()
            .map(|(_, capture_pts_us)| capture_pts_us)
            .unwrap_or(0)
    }

    /// Forgets all input state when its FFmpeg process is torn down.
    fn clear(&mut self) {
        self.next_ordinal = 0;
        self.pending.clear();
    }
}

/// Writes one access unit after reserving its timestamp, avoiding a stdout/stderr reader race.
fn write_payload(
    stdin: &mut impl Write,
    pts_map: &Arc<Mutex<InputPtsMap>>,
    capture_pts_us: u64,
    payload: &[u8],
) -> std::io::Result<()> {
    pts_map.lock().record_input(capture_pts_us);
    if let Err(err) = stdin.write_all(payload) {
        // A partial write cannot have a useful timestamp mapping; the caller terminates FFmpeg.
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
) -> std::io::Result<()> {
    let capture_pts_us = slot.lookup_pts_hint(chunk.track_id, chunk.frame_id);
    write_payload(stdin, pts_map, capture_pts_us, payload)
}

/// Parses a `metadata=mode=print` frame header, preserving an unknown-PTS placeholder.
///
/// The outer `Option` identifies a frame header; the inner value is `None` for negative, `NOPTS`
/// or malformed timestamps. Sending that placeholder keeps stderr records aligned with raw frames.
fn parse_output_ordinal(line: &str) -> Option<Option<u64>> {
    if !line.contains("[Parsed_metadata_") || !line.contains("frame:") {
        return None;
    }
    let ordinal = line
        .split(" pts:")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next())
        .and_then(|pts| pts.parse().ok());
    Some(ordinal)
}

/// One running `ffmpeg` process: raw bitstream on stdin, raw RGBA8 frames on stdout.
struct Running {
    /// Running `ffmpeg` child process.
    child: Child,
    /// Connected stdin pipe used to write encoded access units.
    stdin: ChildStdin,
    /// Timestamp mapping shared by the stdin writer and stdout reader.
    pts_map: Arc<Mutex<InputPtsMap>>,
    /// Stream width in pixels the process was started for.
    width: u32,
    /// Stream height in pixels the process was started for.
    height: u32,
    /// Codec the process was started for.
    codec: VideoCodec,
}

impl Running {
    /// Starts FFmpeg on a keyframe and writes the sanitized frame twice so stream probing finishes
    /// immediately even when the remote desktop is static.
    ///
    /// The process reads the raw codec demuxer from stdin (`hevc`, `av1` or `h264`), decodes with
    /// low-delay flags, scales to `width x height` `RGBA8` with accurate full-chroma `swscale`
    /// flags and writes raw frames to stdout. Detached stderr/stdout readers pair each complete
    /// frame with its original capture timestamp, using 0 when that timestamp is unknown. If the
    /// initial duplicated write fails the child is killed and reaped before returning the error.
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
    ) -> std::io::Result<Self> {
        let demuxer = match first.codec {
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
            VideoCodec::H264 => "h264",
        };
        let probe_size = first_bytes.len() * 2 + 1;
        let filter = format!(
            "scale={}:{}:flags=lanczos+accurate_rnd+full_chroma_int+full_chroma_inp,format=rgba,settb=expr=1/60,metadata=mode=print",
            first.width, first.height
        );
        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "info",
                "-nostats",
                "-fflags",
                "nobuffer",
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
        // The probe duplicate has a distinct FFmpeg ordinal but the same host capture timestamp.
        let first_pts = slot.lookup_pts_hint(first.track_id, first.frame_id);

        let written = write_payload(&mut stdin, &pts_map, first_pts, first_bytes)
            .and_then(|()| write_payload(&mut stdin, &pts_map, first_pts, first_bytes));
        if let Err(err) = written {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let (output_pts_tx, output_pts_rx) =
            std::sync::mpsc::sync_channel(OUTPUT_PTS_CHANNEL_CAPACITY);
        let stderr_reader = std::thread::Builder::new()
            .name("prisma-ffmpeg-stderr".into())
            .spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    if let Some(ordinal) = parse_output_ordinal(&line) {
                        if output_pts_tx.send(ordinal).is_err() {
                            break;
                        }
                    } else {
                        info!("ffmpeg: {line}");
                    }
                }
            });
        if let Err(err) = stderr_reader {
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
        let reader = std::thread::Builder::new()
            .name("prisma-ffmpeg-reader".into())
            .spawn(move || {
                let started = Instant::now();
                let mut first_out = true;
                let mut seq = 0u32;
                loop {
                    let read_started = Instant::now();
                    let mut pixels = Vec::<egui::Color32>::with_capacity(pixel_count);
                    // SAFETY: `egui::Color32` is `#[repr(C, align(4))]` `[u8; 4]`, and `read_exact`
                    // initializes every byte (`frame_bytes == pixel_count * 4`) before `set_len`.
                    let read_res = unsafe {
                        let buf =
                            std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), frame_bytes);
                        let res = stdout.read_exact(buf);
                        if res.is_ok() {
                            pixels.set_len(pixel_count);
                        }
                        res
                    };
                    if read_res.is_err() {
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
                    // Keep the local sequence used by existing sinks; only the PTS comes from
                    // the input-ordinal map. A missing side-channel record means unknown, never a
                    // guessed timestamp. The record is emitted before its raw frame, so waiting
                    // here cannot reorder the two streams.
                    seq = seq.wrapping_add(1);
                    slot.record_decode_us(read_started.elapsed().as_micros() as u32);
                    let capture_pts_us = output_pts_rx
                        .recv()
                        .ok()
                        .flatten()
                        .map(|ordinal| reader_pts_map.lock().take_output(ordinal))
                        .unwrap_or(0);
                    slot.publish_color32_with_meta(
                        track_id,
                        seq,
                        capture_pts_us,
                        width,
                        height,
                        pixels,
                    );
                }
            });
        if let Err(err) = reader {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        Ok(Self {
            child,
            stdin,
            pts_map,
            width,
            height,
            codec: first.codec,
        })
    }

    /// Writes one encoded chunk and carries its original capture timestamp into the input map.
    fn write_chunk(
        &mut self,
        chunk: &EncodedChunk,
        payload: &[u8],
        slot: &FrameSlot,
    ) -> std::io::Result<()> {
        write_chunk_payload(&mut self.stdin, &self.pts_map, slot, chunk, payload)
    }

    /// Returns `true` when `chunk` belongs to the same codec and frame size as this process.
    fn matches(&self, chunk: &EncodedChunk) -> bool {
        same_stream(self.width, self.height, self.codec, chunk)
    }

    /// Closes `ffmpeg` stdin and waits up to 300 ms for a clean exit before killing and reaping.
    fn shutdown(mut self) {
        self.pts_map.lock().clear();
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One FFmpeg decoding session: the process plus what it was started for.
struct Session {
    /// Path to the `ffmpeg` executable.
    ffmpeg: PathBuf,
    /// Shared frame slot decoded pictures are published to.
    slot: Arc<FrameSlot>,
    /// Currently running decoder process, if any.
    running: Option<Running>,
    /// Reusable buffer for sanitized AV1 OBU access units.
    av1_scratch: Vec<u8>,
}

impl Session {
    /// Feeds one encoded frame, starting or restarting the FFmpeg process as needed.
    ///
    /// AV1 frames are sanitized into `av1_scratch`; H.264/HEVC frames must start with an Annex-B
    /// start code. Invalid frames are skipped with a warning. When the stream's codec, width or
    /// height no longer matches the running process, the old process is shut down first. A new
    /// process starts only on a keyframe, an intra-refresh frame, or an AV1 chunk containing a
    /// sequence header; a broken stdin pipe tears the process down and waits for the next
    /// startable frame.
    ///
    /// Returns `false` only when the FFmpeg process could not be spawned, after storing the error
    /// in the slot; non-fatal skips and normal frames return `true`.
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
        if self.running.as_ref().is_some_and(|r| !r.matches(&chunk))
            && let Some(previous) = self.running.take()
        {
            previous.shutdown();
        }

        // Without a running process only an independently decodable frame can start one.
        let Some(decoder) = self.running.as_mut() else {
            let can_start = chunk.is_keyframe
                || chunk.is_intra_refresh
                || (chunk.codec == VideoCodec::Av1
                    && av1::parse_sequence_header(payload).is_some());
            if can_start {
                match Running::spawn(&self.ffmpeg, &chunk, payload, &self.slot) {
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
            if let Some(decoder) = self.running.take() {
                decoder.shutdown();
            }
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

/// Feeds encoded frames to FFmpeg until the channel closes or `stop` is set.
///
/// Sets an error in `slot` and returns immediately when no FFmpeg executable was found. If
/// `primed` is supplied (for example the newest keyframe preserved by a failed Media Foundation
/// session) it is fed before the loop so the process starts from a decodable picture. Frames
/// whose format the client did not declare decodable are dropped before reaching the process.
/// The loop polls the receiver with [`super::RECV_POLL`] so the stop flag is observed within
/// that interval.
pub fn run(
    rx: Receiver<EncodedChunk>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    ffmpeg: Option<PathBuf>,
    primed: Option<EncodedChunk>,
) {
    let Some(ffmpeg) = ffmpeg else {
        slot.set_error("未找到 ffmpeg：请安装后加入 PATH，或在设置里填写路径");
        return;
    };
    let mut gate = DecodeGate::from_declared();
    let mut session = Session {
        ffmpeg,
        slot,
        running: None,
        av1_scratch: Vec::new(),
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

/// Returns `true` when `chunk` has the same width, height and codec as the given stream; chroma
/// and track are not compared.
fn same_stream(width: u32, height: u32, codec: VideoCodec, chunk: &EncodedChunk) -> bool {
    width == chunk.width && height == chunk.height && codec == chunk.codec
}

/// Returns `true` when `bitstream` begins with a 3- or 4-byte Annex-B start code.
fn starts_with_start_code(bitstream: &[u8]) -> bool {
    bitstream.starts_with(&[0, 0, 0, 1]) || bitstream.starts_with(&[0, 0, 1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use prismadesk_proto::ChromaFormat;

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
    fn input_pts_map_matches_written_frames_in_order() {
        let slot = FrameSlot::new(None);
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));
        let mut written = Vec::new();
        for (frame_id, capture_pts_us) in [(1, 100), (2, 200), (3, 300)] {
            let mut chunk = chunk(16, 16, false);
            chunk.frame_id = frame_id;
            slot.record_pts_hint(chunk.track_id, frame_id, capture_pts_us);
            write_chunk_payload(
                &mut written,
                &pts_map,
                &slot,
                &chunk,
                &chunk.bitstream,
            )
            .unwrap();
        }

        assert_eq!(written.len(), 3 * 6);
        let mut pts_map = pts_map.lock();
        assert_eq!(pts_map.take_output(0), 100);
        assert_eq!(pts_map.take_output(1), 200);
        assert_eq!(pts_map.take_output(2), 300);
        assert_eq!(pts_map.take_output(3), 0);
    }

    #[test]
    fn duplicated_probe_writes_share_one_original_capture_pts() {
        let slot = FrameSlot::new(None);
        let first = chunk(16, 16, true);
        slot.record_pts_hint(first.track_id, first.frame_id, 123_456);
        let first_pts = slot.lookup_pts_hint(first.track_id, first.frame_id);
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));
        let mut written = Vec::new();

        write_payload(&mut written, &pts_map, first_pts, &first.bitstream).unwrap();
        write_payload(&mut written, &pts_map, first_pts, &first.bitstream).unwrap();

        let mut pts_map = pts_map.lock();
        assert_eq!(pts_map.take_output(0), 123_456);
        assert_eq!(pts_map.take_output(1), 123_456);
    }

    #[test]
    fn invalid_frame_is_skipped_before_spawning_or_consuming_its_hint() {
        let slot = FrameSlot::new(None);
        let mut session = Session {
            ffmpeg: PathBuf::from("not-spawned-by-this-test"),
            slot: Arc::clone(&slot),
            running: None,
            av1_scratch: Vec::new(),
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
        let chunk = chunk(16, 16, false);
        slot.record_pts_hint(chunk.track_id, chunk.frame_id, 444);
        let pts_map = Arc::new(Mutex::new(InputPtsMap::new()));
        pts_map.lock().record_input(111);

        let err = write_chunk_payload(
            &mut FailingWriter,
            &pts_map,
            &slot,
            &chunk,
            &chunk.bitstream,
        )
        .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(pts_map.lock().pending.is_empty());
        assert_eq!(pts_map.lock().next_ordinal, 0);
        assert_eq!(slot.lookup_pts_hint(chunk.track_id, chunk.frame_id), 0);
    }

    #[test]
    fn process_restart_clears_and_restarts_the_input_ordinal_space() {
        let mut pts_map = InputPtsMap::new();
        pts_map.record_input(100);
        pts_map.record_input(200);

        pts_map.clear();

        assert!(pts_map.pending.is_empty());
        assert_eq!(pts_map.record_input(300), 0);
        assert_eq!(pts_map.take_output(0), 300);
    }

    #[test]
    fn dropped_decoder_output_is_skipped_without_shifting_later_pts() {
        let mut pts_map = InputPtsMap::new();
        for capture_pts_us in [100, 200, 300, 400] {
            pts_map.record_input(capture_pts_us);
        }

        assert_eq!(pts_map.take_output(0), 100);
        assert_eq!(pts_map.take_output(2), 300, "input 1 was dropped");
        assert_eq!(pts_map.take_output(3), 400, "later frames stay aligned");
        assert_eq!(pts_map.take_output(1), 0, "late duplicates remain unknown");
    }

    #[test]
    fn bounded_input_map_degrades_only_evicted_frames_to_unknown_pts() {
        let mut pts_map = InputPtsMap::new();
        for ordinal in 0..=INPUT_PTS_CAPACITY as u64 {
            pts_map.record_input(1_000 + ordinal);
        }

        assert_eq!(pts_map.pending.len(), INPUT_PTS_CAPACITY);
        assert_eq!(pts_map.take_output(0), 0, "the oldest input was evicted");
        assert_eq!(pts_map.take_output(1), 1_001);
        assert_eq!(
            pts_map.take_output(INPUT_PTS_CAPACITY as u64),
            1_000 + INPUT_PTS_CAPACITY as u64
        );
    }

    #[test]
    fn ffmpeg_metadata_lines_supply_output_input_ordinals() {
        assert_eq!(
            parse_output_ordinal(
                "[Parsed_metadata_2 @ 000000000000] frame:7    pts:42       pts_time:0.7"
            ),
            Some(Some(42))
        );
        assert_eq!(
            parse_output_ordinal(
                "[Parsed_metadata_2 @ 000000000000] frame:8    pts:-1      pts_time:-0.016667"
            ),
            Some(None)
        );
        assert_eq!(
            parse_output_ordinal(
                "[Parsed_metadata_2 @ 000000000000] frame:9    pts:NOPTS  pts_time:NOPTS"
            ),
            Some(None)
        );
        assert_eq!(parse_output_ordinal(" unrelated pts:42"), None);
    }
}
