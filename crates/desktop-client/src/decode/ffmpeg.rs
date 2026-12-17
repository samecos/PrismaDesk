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
//! Decoded frames are published with monotonically increasing sequence numbers as `frame_id` and
//! no capture timestamp (`0`); the subprocess offers no A/V timestamp passthrough.
//!
//! Decoding stays off the network callback: output is produced directly as `RGBA8` using
//! full-chroma accurate `swscale` flags so 4:4:4 chroma precision is preserved and no main-thread
//! `BGRA -> RGBA` swizzle is required.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use prismadesk_proto::VideoCodec;
use tracing::{info, warn};

use super::{DecodeGate, FrameSlot, RecvOutcome, recv_allowed};
use crate::av1;
use crate::viewer::EncodedChunk;

/// One running `ffmpeg` process: raw bitstream on stdin, raw RGBA8 frames on stdout.
struct Running {
    /// Running `ffmpeg` child process.
    child: Child,
    /// Connected stdin pipe used to write encoded access units.
    stdin: ChildStdin,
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
    /// flags and writes raw frames to stdout. A detached reader thread publishes each complete
    /// frame to `slot` with `capture_pts_us` 0. If the initial duplicated write fails the child is
    /// killed and reaped before the I/O error is returned.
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
            "scale={}:{}:flags=lanczos+accurate_rnd+full_chroma_int+full_chroma_inp,format=rgba",
            first.width, first.height
        );
        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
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
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut stdout = child.stdout.take().expect("stdout is piped");

        let written = stdin
            .write_all(first_bytes)
            .and_then(|()| stdin.write_all(first_bytes));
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
        std::thread::Builder::new()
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
                    // Raw `rawvideo` output has no timestamps; number pictures monotonically.
                    seq = seq.wrapping_add(1);
                    slot.record_decode_us(read_started.elapsed().as_micros() as u32);
                    slot.publish_color32_with_meta(track_id, seq, 0, width, height, pixels);
                }
            })?;

        Ok(Self {
            child,
            stdin,
            width,
            height,
            codec: first.codec,
        })
    }

    /// Returns `true` when `chunk` belongs to the same codec and frame size as this process.
    fn matches(&self, chunk: &EncodedChunk) -> bool {
        same_stream(self.width, self.height, self.codec, chunk)
    }

    /// Closes `ffmpeg` stdin and waits up to 300 ms for a clean exit before killing and reaping.
    fn shutdown(mut self) {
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

        if let Err(err) = decoder.stdin.write_all(payload) {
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
}
