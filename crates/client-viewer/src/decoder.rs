//! FFmpeg subprocess decoder: Annex-B bitstream in, raw BGRA frames out.
//!
//! Decoding stays out of the network callback: `on_video_frame` only hands the encoded bytes to
//! a channel, a writer thread feeds them to `ffmpeg`'s stdin, and a reader thread turns
//! `ffmpeg`'s stdout into decoded frames. Encoded frames are never dropped, so the HEVC
//! reference chain stays intact; when the decoder is slower than the network the queue (and the
//! latency) grows, which the stats line reports as `queued`.
#![allow(dead_code)]
 
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use prismadesk_proto::VideoCodec;
use tracing::{error, info, warn};

/// One encoded frame as delivered by `SessionCallbacks::on_video_frame`.
pub struct VideoChunk {
    pub bitstream: Bytes,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
}

impl VideoChunk {
    /// True when both frames belong to the same stream (one decoder can take them).
    fn matches(&self, other: &VideoChunk) -> bool {
        self.width == other.width && self.height == other.height && self.codec == other.codec
    }
}

/// A decoded top-down BGRA frame ready for GDI.
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Pipeline counters shared by the network callback, the decoder threads and the UI thread.
#[derive(Default)]
pub struct Counters {
    /// Encoded frames handed over by `on_video_frame`.
    pub received: AtomicU64,
    /// Encoded frames waiting for the decoder.
    pub queue_depth: AtomicU64,
    /// Frames decoded by FFmpeg.
    pub decoded: AtomicU64,
    /// Frames painted into the window.
    pub displayed: AtomicU64,
    /// Mouse and keyboard events sent to the host.
    pub input_sent: AtomicU64,
}

/// Latest-frame handoff from the decoder's reader thread to the UI thread.
///
/// The UI thread always paints the newest decoded picture; an older decoded frame that was
/// never painted is replaced. Only decoded pictures are skipped here, never encoded ones.
pub struct FrameSlot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

#[derive(Default)]
struct SlotState {
    frame: Option<DecodedFrame>,
    closed: bool,
}

impl FrameSlot {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::default()),
            ready: Condvar::new(),
        }
    }

    fn publish(&self, frame: DecodedFrame) {
        self.state.lock().unwrap().frame = Some(frame);
        self.ready.notify_all();
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    /// Takes the newest decoded frame, waiting up to `timeout` for one.
    pub fn take(&self, timeout: Duration) -> Option<DecodedFrame> {
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(frame) = state.frame.take() {
                return Some(frame);
            }
            if state.closed {
                return None;
            }
            let (next, result) = self.ready.wait_timeout(state, timeout).unwrap();
            state = next;
            if result.timed_out() {
                return state.frame.take();
            }
        }
    }
}

/// One running `ffmpeg` process: raw bitstream on stdin, raw BGRA frames on stdout.
struct Running {
    child: Child,
    stdin: ChildStdin,
    width: u32,
    height: u32,
    codec: VideoCodec,
}

impl Running {
    /// Starts FFmpeg on a keyframe plus the frame that follows it, and writes both.
    ///
    /// FFmpeg's stream probe does not stop on its own for this bitstream: by default it waits
    /// for 5 MB or 5 s of stream time, which on a quiet desktop means minutes without a
    /// picture. It does stop as soon as it has read `probesize` bytes, and it needs two frames
    /// to fill in the stream parameters, so the probe size is set to exactly the two frames
    /// written here. From then on FFmpeg emits each frame once the next one starts arriving.
    fn spawn(
        ffmpeg: &str,
        first: &VideoChunk,
        second: &VideoChunk,
        slot: &Arc<FrameSlot>,
        counters: &Arc<Counters>,
    ) -> std::io::Result<Self> {
        let demuxer = match first.codec {
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "av1",
            VideoCodec::H264 => "h264",
        };
        let probe_size = first.bitstream.len() + second.bitstream.len() + 1;
        // The framerate only seeds timestamps; passthrough keeps every decoded frame.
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
            .and_then(|()| stdin.write_all(&second.bitstream));
        if let Err(err) = written {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let (width, height) = (first.width, first.height);
        let frame_bytes = width as usize * height as usize * 4;
        let slot = Arc::clone(slot);
        let counters = Arc::clone(counters);
        std::thread::Builder::new()
            .name("ffmpeg-reader".into())
            .spawn(move || {
                let started = Instant::now();
                let mut first = true;
                loop {
                    let mut pixels = vec![0u8; frame_bytes];
                    if stdout.read_exact(&mut pixels).is_err() {
                        break;
                    }
                    if first {
                        info!(
                            width,
                            height,
                            startup_ms = started.elapsed().as_millis() as u64,
                            "first frame decoded"
                        );
                        first = false;
                    }
                    counters.decoded.fetch_add(1, Ordering::Relaxed);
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

    fn matches(&self, chunk: &VideoChunk) -> bool {
        self.width == chunk.width && self.height == chunk.height && self.codec == chunk.codec
    }

    fn shutdown(mut self) {
        // Closing stdin lets FFmpeg decode what it has and exit on its own; killing it instead
        // makes it report a broken output pipe on stderr. Kill only if it does not finish.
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

/// Feeds encoded frames to FFmpeg until the channel closes or `stop` is set.
pub fn run(
    rx: Receiver<VideoChunk>,
    slot: Arc<FrameSlot>,
    counters: Arc<Counters>,
    ffmpeg: &str,
    stop: Arc<AtomicBool>,
) {
    let mut running: Option<Running> = None;
    let mut pending_keyframe: Option<VideoChunk> = None;

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let chunk = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        counters.queue_depth.fetch_sub(1, Ordering::Relaxed);

        if !starts_with_start_code(&chunk.bitstream) {
            warn!(
                frame_bytes = chunk.bitstream.len(),
                "skipping frame: bitstream is not Annex-B"
            );
            continue;
        }

        // A new size or codec needs a new FFmpeg process, and a decoder can only start on a
        // keyframe (VPS/SPS/PPS are repeated on every IDR).
        if running.as_ref().is_none_or(|r| !r.matches(&chunk))
            && let Some(previous) = running.take()
        {
            previous.shutdown();
        }

        let Some(decoder) = running.as_mut() else {
            match pending_keyframe.take() {
                Some(first) if first.matches(&chunk) => {
                    match Running::spawn(ffmpeg, &first, &chunk, &slot, &counters) {
                        Ok(started) => {
                            info!(
                                width = chunk.width,
                                height = chunk.height,
                                codec = ?chunk.codec,
                                "ffmpeg decoder started on keyframe"
                            );
                            running = Some(started);
                        }
                        Err(err) => {
                            error!("cannot start '{ffmpeg}': {err}");
                            break;
                        }
                    }
                }
                _ => {
                    // Hold this keyframe until the next frame of the same stream arrives.
                    if chunk.is_keyframe {
                        pending_keyframe = Some(chunk);
                    }
                }
            }
            continue;
        };

        if let Err(err) = decoder.stdin.write_all(&chunk.bitstream) {
            warn!("ffmpeg closed its input ({err}); waiting for the next keyframe");
            if let Some(decoder) = running.take() {
                decoder.shutdown();
            }
        }
    }

    if let Some(decoder) = running.take() {
        decoder.shutdown();
    }
    slot.close();
}

fn starts_with_start_code(bitstream: &[u8]) -> bool {
    bitstream.starts_with(&[0, 0, 0, 1]) || bitstream.starts_with(&[0, 0, 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(width: u32, height: u32, is_keyframe: bool) -> VideoChunk {
        VideoChunk {
            bitstream: Bytes::from_static(&[0, 0, 0, 1, 0x40, 0x01]),
            width,
            height,
            is_keyframe,
            codec: VideoCodec::Hevc,
        }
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
        let base = chunk(1920, 1080, true);
        assert!(base.matches(&chunk(1920, 1080, false)));
        assert!(!base.matches(&chunk(1512, 949, false)));
        let mut other_codec = chunk(1920, 1080, false);
        other_codec.codec = VideoCodec::Av1;
        assert!(!base.matches(&other_codec));
    }

    #[test]
    fn frame_slot_keeps_only_the_newest_frame() {
        let slot = FrameSlot::new();
        slot.publish(DecodedFrame {
            width: 2,
            height: 1,
            pixels: vec![1; 8],
        });
        slot.publish(DecodedFrame {
            width: 2,
            height: 1,
            pixels: vec![2; 8],
        });
        let frame = slot.take(Duration::from_millis(10)).expect("newest frame");
        assert_eq!(frame.pixels[0], 2);
        assert!(slot.take(Duration::from_millis(10)).is_none());
        slot.close();
        assert!(slot.is_closed());
        assert!(slot.take(Duration::from_millis(10)).is_none());
    }
}
