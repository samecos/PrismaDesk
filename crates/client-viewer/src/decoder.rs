//! FFmpeg subprocess decoder: Annex-B bitstream in, raw BGRA frames out.
//!
//! Decoding stays out of the network callback: `on_video_frame` only hands the encoded bytes to
//! a channel, a writer thread feeds them to `ffmpeg`'s stdin, and a reader thread turns
//! `ffmpeg`'s stdout into decoded frames. Encoded frames are never dropped, so the HEVC
//! reference chain stays intact; when the decoder is slower than the network the queue (and the
//! latency) grows, which the stats line reports as `queued`.
//!
//! `run` owns the decoder lifecycle: it waits for a keyframe plus the next frame of the same
//! stream, starts one `ffmpeg` process per size/codec combination, and closes the `FrameSlot`
//! when it exits. `ffmpeg` stderr is inherited so codec errors appear on the viewer console.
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
    /// Annex-B bitstream of the frame, starting with a start code.
    pub bitstream: Bytes,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// `true` for an IDR/key frame that can start a new decoder.
    pub is_keyframe: bool,
    /// Codec of the stream; selects the `ffmpeg` demuxer and decoder.
    pub codec: VideoCodec,
}

impl VideoChunk {
    /// Returns `true` when both chunks share width, height and codec.
    fn matches(&self, other: &VideoChunk) -> bool {
        self.width == other.width && self.height == other.height && self.codec == other.codec
    }
}

/// A decoded top-down BGRA frame ready for GDI.
pub struct DecodedFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Pixel buffer in top-down BGRA order, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

/// Pipeline counters shared by the network callback, the decoder threads and the UI thread.
///
/// All fields use relaxed atomic ordering: they are statistics only and guard no data.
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
    /// Mutex-protected frame slot and closed flag.
    state: Mutex<SlotState>,
    /// Signalled whenever a frame is published or the slot is closed.
    ready: Condvar,
}

/// Contents of the [`FrameSlot`] mutex.
#[derive(Default)]
struct SlotState {
    /// Newest unpainted frame, if any.
    frame: Option<DecodedFrame>,
    /// Set once the decoder thread has exited.
    closed: bool,
}

impl FrameSlot {
    /// Creates an empty, open slot.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SlotState::default()),
            ready: Condvar::new(),
        }
    }

    /// Replaces any unpainted frame with `frame` and wakes waiting readers.
    fn publish(&self, frame: DecodedFrame) {
        self.state.lock().unwrap().frame = Some(frame);
        self.ready.notify_all();
    }

    /// Marks the slot closed and wakes waiting readers.
    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_all();
    }

    /// Returns `true` once the decoder thread has closed the slot.
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    /// Takes the newest decoded frame, waiting up to `timeout` for one.
    ///
    /// Returns `None` on timeout or once the slot is closed and empty.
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
    /// Child process handle used by [`Running::shutdown`].
    child: Child,
    /// Pipe to `ffmpeg` stdin where encoded frames are written.
    stdin: ChildStdin,
    /// Width of the frames this process was started with.
    width: u32,
    /// Height of the frames this process was started with.
    height: u32,
    /// Codec of the stream this process was started with.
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
    ///
    /// Spawns a `ffmpeg-reader` thread that reads fixed-size BGRA frames from stdout and
    /// publishes each one into `slot`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `ffmpeg` cannot be spawned, its pipes are missing, or writing
    /// the two initial frames fails (the child is killed and reaped in that case).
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
        // One byte past both frames: FFmpeg stops probing once it has these two frames.
        let probe_size = first.bitstream.len() + second.bitstream.len() + 1;
        // Scale to the source size (a no-op when it already matches) and emit top-down BGRA.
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

        // Feed both frames before the reader thread starts so FFmpeg's probe sees complete
        // input; on failure kill and reap the child so no process is left behind.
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
                // Every frame is exactly `width * height * 4` bytes of top-down BGRA; EOF or
                // a short read (ffmpeg exited) ends the loop.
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

    /// Returns `true` when this process can decode `chunk` without restarting.
    fn matches(&self, chunk: &VideoChunk) -> bool {
        self.width == chunk.width && self.height == chunk.height && self.codec == chunk.codec
    }

    /// Stops the child process, closing stdin first and killing it after a 300 ms grace period.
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
///
/// Frames whose bitstream does not start with an Annex-B start code are skipped. A decoder
/// process is (re)started only on a keyframe followed by the next frame of the same
/// dimensions and codec; a size or codec change shuts the old process down. If `ffmpeg`
/// cannot be spawned the loop stops, and on exit the process is shut down and `slot` is
/// closed.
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

        // FFmpeg's raw demuxer needs Annex-B start codes; feeding it anything else would
        // desynchronise the parser.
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
                            // No decoder can run; leave the loop and close the slot below so
                            // the UI stops waiting for frames.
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

/// Returns `true` when `bitstream` starts with a 3-byte or 4-byte Annex-B start code.
fn starts_with_start_code(bitstream: &[u8]) -> bool {
    bitstream.starts_with(&[0, 0, 0, 1]) || bitstream.starts_with(&[0, 0, 1])
}

/// Unit tests for Annex-B detection, stream matching and [`FrameSlot`] waits.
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
