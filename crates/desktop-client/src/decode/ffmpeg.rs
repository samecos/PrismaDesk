//! FFmpeg subprocess decoder: Annex-B bitstream in, raw BGRA frames out.
//!
//! Decoding stays off the network callback: a writer thread feeds encoded frames to `ffmpeg`'s
//! stdin and a reader thread turns its stdout into decoded pictures. Encoded frames are never
//! dropped, so the reference chain stays intact; when the decoder is slower than the network the
//! queue (and the latency) grows.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use prismadesk_proto::VideoCodec;
use tracing::{info, warn};

use super::{DecodedFrame, FrameSlot, RECV_POLL};
use crate::viewer::EncodedChunk;

/// One running `ffmpeg` process: raw bitstream on stdin, raw BGRA frames on stdout.
struct Running {
    child: Child,
    stdin: ChildStdin,
    width: u32,
    height: u32,
    codec: VideoCodec,
}

impl Running {
    /// Starts FFmpeg on a keyframe and writes it twice.
    ///
    /// FFmpeg's stream probe does not stop on its own for a live bitstream: by default it waits
    /// for 5 MB or 5 s of stream time. It does stop once it has read `probesize` bytes, and it
    /// needs two frames to fill in the stream parameters. The keyframe is therefore written
    /// twice (the probe size is set to exactly those two copies), so the picture appears at once
    /// even when the remote screen is static and no second frame follows for seconds.
    fn spawn(ffmpeg: &Path, first: &EncodedChunk, slot: &Arc<FrameSlot>) -> std::io::Result<Self> {
        let demuxer = match first.codec {
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
            VideoCodec::H264 => "h264",
        };
        let probe_size = first.bitstream.len() * 2 + 1;
        let filter = format!("scale={}:{},format=bgra", first.width, first.height);
        let mut child = Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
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
            .write_all(&first.bitstream)
            .and_then(|()| stdin.write_all(&first.bitstream));
        if let Err(err) = written {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let (width, height) = (first.width, first.height);
        let frame_bytes = width as usize * height as usize * 4;
        let slot = Arc::clone(slot);
        std::thread::Builder::new()
            .name("prisma-ffmpeg-reader".into())
            .spawn(move || {
                let started = Instant::now();
                let mut first = true;
                loop {
                    let mut pixels = vec![0u8; frame_bytes];
                    if stdout.read_exact(&mut pixels).is_err() {
                        break;
                    }
                    if first {
                        info!(width, height, startup_ms = started.elapsed().as_millis() as u64, "first frame decoded");
                        first = false;
                    }
                    slot.publish(DecodedFrame {
                        width,
                        height,
                        pixels,
                    });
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

    fn matches(&self, chunk: &EncodedChunk) -> bool {
        same_stream(self.width, self.height, self.codec, chunk)
    }

    fn shutdown(mut self) {
        // Closing stdin lets FFmpeg decode what it has and exit on its own; killing it instead
        // makes it report a broken output pipe on stderr. Kill only if it does not finish.
        drop(self.stdin);
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One FFmpeg decoding session: the process plus what it was started for.
struct Session {
    ffmpeg: PathBuf,
    slot: Arc<FrameSlot>,
    running: Option<Running>,
}

impl Session {
    /// Feeds one encoded frame. Returns false when FFmpeg cannot be started at all.
    fn feed(&mut self, chunk: EncodedChunk) -> bool {
        if !starts_with_start_code(&chunk.bitstream) {
            warn!(frame_bytes = chunk.bitstream.len(), "skipping frame: bitstream is not Annex-B");
            return true;
        }

        // A new size or codec needs a new FFmpeg process, and a decoder can only start on a
        // keyframe (parameter sets are repeated on every IDR).
        if self.running.as_ref().is_some_and(|r| !r.matches(&chunk))
            && let Some(previous) = self.running.take()
        {
            previous.shutdown();
        }

        let Some(decoder) = self.running.as_mut() else {
            if chunk.is_keyframe {
                match Running::spawn(&self.ffmpeg, &chunk, &self.slot) {
                    Ok(started) => {
                        info!(width = chunk.width, height = chunk.height, codec = ?chunk.codec, "ffmpeg decoder started on keyframe");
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

        if let Err(err) = decoder.stdin.write_all(&chunk.bitstream) {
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

/// Feeds encoded frames to FFmpeg until the channel closes or stop is set. primed is a frame that
/// was already taken from the channel by another decoder (used when switching over to FFmpeg).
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
    let mut session = Session {
        ffmpeg,
        slot,
        running: None,
    };
    if let Some(first) = primed
        && !session.feed(first)
    {
        return;
    }
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let chunk = match rx.recv_timeout(RECV_POLL) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if !session.feed(chunk) {
            break;
        }
    }
}

/// True when `chunk` belongs to the stream of the given size and codec (one decoder can take it).
fn same_stream(width: u32, height: u32, codec: VideoCodec, chunk: &EncodedChunk) -> bool {
    width == chunk.width && height == chunk.height && codec == chunk.codec
}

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
            bitstream: Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01]),
            width,
            height,
            is_keyframe,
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
