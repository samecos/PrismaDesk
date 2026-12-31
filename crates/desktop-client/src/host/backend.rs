//! Platform boundary of the host side: screen capture, video encoding, input injection,
//! power management, virtual displays / privacy mode, clipboard, and audio loopback.
//!
//! Everything above this trait (signaling, session protocol, FEC, retransmission) is shared by
//! all platforms; Windows (`win.rs`, with the Media Foundation fallback in `win_mf.rs`) and macOS
//! (`macos.rs`) each provide one implementation. Default trait methods cover optional
//! capabilities so a backend that lacks a feature can leave it unimplemented.
//!
//! Entry point: the session loop in `host::session` creates one backend per inbound session and
//! calls it on that session's media thread. The shared data types (`ClientCaps`, `TrackProfile`,
//! `EncodedFrame` and the `format_tag` wire encoding) are produced or consumed there.

use bytes::Bytes;
use prismadesk_proto::{
    AudioCodec, AudioPacket, Chroma420Caps, ChromaFormat, ClipboardFormatKind, ClipboardPayload,
    ColorBitDepth, CursorFastUpdate, DisplayMappingReport, DisplayTopology, EncodeQualityMode,
    HostPowerCommand, InputEvent, VideoCodec, VirtualDisplayCommand,
};

/// Decoder capabilities the connecting side advertises.
///
/// The session starts with [`ClientCaps::default`] and replaces it when the peer sends
/// `VideoFeedback::ClientCodecCapabilities` or `ClientCodecCapabilitiesV2`; backends use it in
/// [`HostBackend::configure_track`] to choose a codec and chroma pipeline the peer can decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientCaps {
    /// Whether the peer can hardware-decode native HEVC 4:4:4.
    pub supports_hevc_444_hw: bool,
    /// Whether the peer can hardware-decode native AV1 4:4:4.
    pub supports_av1_444_hw: bool,
    /// Whether the peer can reconstruct 4:4:4 from the two-substream Dual-NV12 shader path.
    pub supports_dual_nv12_shader: bool,
    /// Whether the peer can decode 10-bit HDR streams.
    pub supports_hdr10: bool,
    /// Highest refresh rate in hertz the peer reports it can decode.
    pub max_refresh_hz: u16,
    /// Per-codec 4:2:0 decode capability from `ClientCodecCapabilitiesV2`; `None` for legacy
    /// clients.
    pub supports_420: Option<Chroma420Caps>,
}

impl Default for ClientCaps {
    /// Returns conservative defaults (every codec feature disabled, `max_refresh_hz` 160) until
    /// the peer states what it can decode.
    fn default() -> Self {
        Self {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 160,
            supports_420: None,
        }
    }
}

/// What one display's encoder is configured to produce; sent to the peer as `VideoTrackConfig`.
///
/// Returned by [`HostBackend::configure_track`] after the backend has applied its own limit
/// checks, so the values here are the negotiated profile rather than the raw request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackProfile {
    /// Video codec selected for this track.
    pub codec: VideoCodec,
    /// Chroma pipeline the encoder produces.
    pub chroma: ChromaFormat,
    /// Color bit depth and dynamic-range class of the encoded stream.
    pub bit_depth: ColorBitDepth,
    /// Quality / rate-control mode requested for this track.
    pub quality_mode: EncodeQualityMode,
    /// Encoded frame width in pixels.
    pub width: u32,
    /// Encoded frame height in pixels.
    pub height: u32,
    /// Configured frame rate in frames per second (after any backend clamping).
    pub target_fps: u16,
    /// Bitrate ceiling in kbit/s.
    pub max_bitrate_kbps: u32,
    /// Whether the encoder emits periodic intra-refresh updates instead of relying only on full
    /// keyframes.
    pub intra_refresh: bool,
}

/// Capture/encode failure with an explicit non-attempt backoff variant.
///
/// RetryDeferred means no capture target was touched; it never consumes the failure budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoCaptureError {
    RetryDeferred(String),
    Failed(String),
}

impl VideoCaptureError {
    pub fn message(&self) -> &str {
        match self {
            Self::RetryDeferred(message) | Self::Failed(message) => message,
        }
    }

    pub fn into_message(self) -> String {
        match self {
            Self::RetryDeferred(message) | Self::Failed(message) => message,
        }
    }

    pub fn is_retry_deferred(&self) -> bool {
        matches!(self, Self::RetryDeferred(_))
    }
}

impl From<String> for VideoCaptureError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for VideoCaptureError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_string())
    }
}

impl std::fmt::Display for VideoCaptureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

/// Returns the first frame id a replacement encoder must use on the same wire track.
pub(crate) fn replacement_next_frame_id(previous_last_frame_id: Option<u32>) -> u32 {
    previous_last_frame_id.map_or(1, |last| last.wrapping_add(1))
}

/// One encoded frame of one display. Dual-NV12 produces two of these (substream 0 and 1).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// Dual-NV12 substream index (`0` or `1`); `0` for single-stream formats.
    pub substream_id: u8,
    /// Frame identifier within the track; video feedback refers to frames by this id.
    pub frame_id: u32,
    /// Whether this frame is an independently decodable keyframe.
    pub is_keyframe: bool,
    /// Whether this frame carries an intra-refresh update instead of a full keyframe.
    pub is_intra_refresh: bool,
    /// Host-side encode duration in microseconds.
    pub host_encode_us: u32,
    /// `(codec << 4) | chroma` as carried in `VideoShardHeader::format_tag`.
    pub format_tag: u16,
    /// Annex-B bitstream (start-code delimited) for H.264 / HEVC.
    pub bitstream: Bytes,
}

/// Encodes a codec / chroma pair into the wire `format_tag`.
///
/// The high nibble holds the codec code (`Hevc` = 0, `Av1` = 1, `H264` = 2) and the low nibble
/// the chroma code (`Yuv444Native` = 0, `Yuv444DualNv12` = 1, `Yuv420` = 2,
/// `LosslessDirtyTile` = 3), matching `VideoShardHeader::format_tag`. The layout is pinned by
/// the `format_tags_match_the_wire_layout` test in this module.
pub fn format_tag(codec: VideoCodec, chroma: ChromaFormat) -> u16 {
    let c: u16 = match codec {
        VideoCodec::Hevc => 0,
        VideoCodec::Av1 => 1,
        VideoCodec::H264 => 2,
    };
    let ch: u16 = match chroma {
        ChromaFormat::Yuv444Native => 0,
        ChromaFormat::Yuv444DualNv12 => 1,
        ChromaFormat::Yuv420 => 2,
        ChromaFormat::LosslessDirtyTile => 3,
    };
    (c << 4) | ch
}

/// Prefix of the terminal error reported by a callback-driven capture lifecycle once the stream
/// has stopped or failed to start.
#[cfg(any(target_os = "macos", test))]
pub(crate) const CAPTURE_STOPPED_PREFIX: &str = "屏幕采集已停止";

/// Reason reported when capture startup does not confirm within its timeout and no late start or
/// stop error arrives before the first media poll.
#[cfg(any(target_os = "macos", test))]
pub(crate) const CAPTURE_START_TIMEOUT_REASON: &str = "启动屏幕采集超时";

/// Formats the terminal capture error for `reason`.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn capture_stopped_error(reason: &str) -> String {
    format!("{CAPTURE_STOPPED_PREFIX}：{reason}")
}

/// Returns whether `message` is a terminal capture-stop error.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn is_terminal_capture_error(message: &str) -> bool {
    message.starts_with(CAPTURE_STOPPED_PREFIX)
}

/// Outcome of waiting for a capture stream's start completion signal.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CaptureStartOutcome {
    /// The start completion handler reported success within the timeout.
    Started,
    /// The start completion handler reported an error within the timeout.
    Failed(String),
    /// No completion arrived before the timeout.
    TimedOut,
    /// The completion channel closed without delivering a result.
    Disconnected,
}

/// Maps a start completion wait into a [`CaptureStartOutcome`].
#[cfg(any(target_os = "macos", test))]
pub(crate) fn classify_start_wait(
    signal: Result<Result<(), String>, std::sync::mpsc::RecvTimeoutError>,
) -> CaptureStartOutcome {
    match signal {
        Ok(Ok(())) => CaptureStartOutcome::Started,
        Ok(Err(reason)) => CaptureStartOutcome::Failed(reason),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => CaptureStartOutcome::TimedOut,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => CaptureStartOutcome::Disconnected,
    }
}

/// Lifecycle state shared by a callback-driven capture stream's start handler, stop delegate
/// and media-thread capture polls.
///
/// The first start or stop error becomes a sticky terminal message: every later poll returns
/// the same error instead of an empty frame. A startup timeout marks the lifecycle so polling
/// still reports a terminal error; a late start error recorded before the first poll takes
/// precedence over the timeout message.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Default)]
pub(crate) struct CaptureLifecycle {
    /// Sticky terminal message returned by every poll once set.
    terminal_error: Option<String>,
    /// True when the start completion signal missed its timeout.
    start_timed_out: bool,
}

#[cfg(any(target_os = "macos", test))]
impl CaptureLifecycle {
    /// Records the first start or stop error; later reports are ignored so the terminal
    /// message stays stable across polls.
    pub(crate) fn record_error(&mut self, reason: impl Into<String>) {
        if self.terminal_error.is_none() {
            self.terminal_error = Some(capture_stopped_error(&reason.into()));
        }
    }

    /// Marks that the start completion signal did not arrive before its timeout.
    pub(crate) fn mark_start_timed_out(&mut self) {
        self.start_timed_out = true;
    }

    /// Returns the terminal error on every poll, latching the timeout message on first poll.
    pub(crate) fn poll_terminal_error(&mut self) -> Option<String> {
        if self.terminal_error.is_none() && self.start_timed_out {
            self.terminal_error = Some(capture_stopped_error(CAPTURE_START_TIMEOUT_REASON));
        }
        self.terminal_error.clone()
    }
}

/// Maximum number of forced encodes accepted by the encoder for one keyframe request before
/// the tracker stops resubmitting and records [`KeyframeRequestState::Exhausted`].
///
/// The first submission answers a newly armed or re-armed request; the remaining ones are
/// bounded retries for an asynchronous encoder that has not produced a confirming IDR output
/// yet. VideoToolbox normally answers within a poll or two, so three accepted submissions cover
/// ordinary callback jitter without re-encoding a static desktop forever.
#[cfg(any(target_os = "macos", test))]
pub(crate) const MAX_FORCED_KEYFRAME_SUBMISSIONS: u32 = 3;

/// Lifecycle state of one forced-keyframe request on a host track.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum KeyframeRequestState {
    /// No keyframe request is outstanding.
    #[default]
    Idle,
    /// A keyframe was requested (armed) and still has to be submitted to the encoder.
    Requested,
    /// The encoder accepted a forced submission; its asynchronous output has not confirmed a
    /// real IDR yet.
    Submitted,
    /// A real IDR output confirmed the request.
    Confirmed,
    /// The bounded forced-submission budget ran out without a confirming IDR output. No more
    /// forced submissions are made until a new request arms the tracker again, while late
    /// encoder output is still drained and a late IDR still confirms the request.
    Exhausted,
}

/// Tracks one display's forced-keyframe request from `Requested` through `Submitted` to
/// `Confirmed`, with a bounded retry budget for asynchronous encoders.
///
/// A request is armed by [`Self::request`] (or starts armed through
/// [`Self::initially_requested`] for a fresh encoder whose first output is a keyframe) and is
/// only confirmed by [`Self::observe_output`] when the encoder reports a real keyframe output.
/// Predicted frames never confirm it; a rejected submission re-arms it; an in-flight request is
/// retried through at most [`MAX_FORCED_KEYFRAME_SUBMISSIONS`] accepted submissions before
/// [`Self::settle_unconfirmed`] moves it to [`KeyframeRequestState::Exhausted`].
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ForcedKeyframeTracker {
    /// Current lifecycle state.
    state: KeyframeRequestState,
    /// Forced submissions accepted by the encoder for the current request.
    submissions: u32,
}

#[cfg(any(target_os = "macos", test))]
impl ForcedKeyframeTracker {
    /// Creates a tracker whose first encoded output must be a keyframe.
    pub(crate) fn initially_requested() -> Self {
        Self {
            state: KeyframeRequestState::Requested,
            submissions: 0,
        }
    }

    /// Arms a keyframe request.
    ///
    /// Repeated requests coalesce: a request already in flight keeps its remaining budget
    /// because its forced output still answers the request. An idle, confirmed or exhausted
    /// tracker starts a fresh bounded attempt sequence.
    pub(crate) fn request(&mut self) {
        if self.state != KeyframeRequestState::Submitted {
            self.state = KeyframeRequestState::Requested;
            self.submissions = 0;
        }
    }

    /// Returns the current lifecycle state.
    #[cfg(test)]
    pub(crate) fn state(&self) -> KeyframeRequestState {
        self.state
    }

    /// Returns whether the track still owes a confirming IDR output.
    pub(crate) fn owed(&self) -> bool {
        matches!(
            self.state,
            KeyframeRequestState::Requested
                | KeyframeRequestState::Submitted
                | KeyframeRequestState::Exhausted
        )
    }

    /// Returns whether the next available image should be submitted with the forced-keyframe
    /// flag: always when `Requested`, and while the bounded retry budget lasts when
    /// `Submitted`.
    pub(crate) fn should_submit_forced(&self) -> bool {
        match self.state {
            KeyframeRequestState::Requested => true,
            KeyframeRequestState::Submitted => self.submissions < MAX_FORCED_KEYFRAME_SUBMISSIONS,
            KeyframeRequestState::Idle
            | KeyframeRequestState::Confirmed
            | KeyframeRequestState::Exhausted => false,
        }
    }

    /// Returns whether a forced submission is in flight awaiting output confirmation.
    pub(crate) fn is_in_flight(&self) -> bool {
        self.state == KeyframeRequestState::Submitted
    }

    /// Records that the encoder accepted a forced submission without confirming the request.
    ///
    /// Ignored when no forced submission is currently allowed.
    pub(crate) fn forced_submitted(&mut self) {
        if self.should_submit_forced() {
            self.state = KeyframeRequestState::Submitted;
            self.submissions = self.submissions.saturating_add(1);
        }
    }

    /// Re-arms the request after the encoder rejected a forced submission synchronously.
    ///
    /// The rejected frame never became an in-flight sample, so the accepted-submission budget
    /// is not consumed; the next poll submits the request again.
    pub(crate) fn submission_failed(&mut self) {
        if matches!(
            self.state,
            KeyframeRequestState::Requested | KeyframeRequestState::Submitted
        ) {
            self.state = KeyframeRequestState::Requested;
        }
    }

    /// Observes one encoder output and returns whether it confirmed the request.
    ///
    /// Only a real keyframe output confirms an owed request (`Requested`, `Submitted` or
    /// `Exhausted`); a predicted frame leaves the state untouched.
    pub(crate) fn observe_output(&mut self, is_keyframe: bool) -> bool {
        if is_keyframe && self.owed() {
            self.state = KeyframeRequestState::Confirmed;
            self.submissions = 0;
            true
        } else {
            false
        }
    }

    /// Observes a batch of encoder outputs; returns `true` when any of them confirmed the
    /// request.
    #[cfg(test)]
    pub(crate) fn observe_outputs(&mut self, keyframes: impl IntoIterator<Item = bool>) -> bool {
        let mut confirmed = false;
        for is_keyframe in keyframes {
            confirmed |= self.observe_output(is_keyframe);
        }
        confirmed
    }

    /// Marks an unconfirmed in-flight request as [`KeyframeRequestState::Exhausted`] once the
    /// bounded submission budget is used up.
    ///
    /// Returns `true` only on the transition into `Exhausted`, so the caller can record the
    /// explicit status once instead of waiting forever.
    pub(crate) fn settle_unconfirmed(&mut self) -> bool {
        if self.state == KeyframeRequestState::Submitted
            && self.submissions >= MAX_FORCED_KEYFRAME_SUBMISSIONS
        {
            self.state = KeyframeRequestState::Exhausted;
            true
        } else {
            false
        }
    }
}

/// Capture + encode + input + host control boundary for the machine this client runs on.
///
/// All methods run on one dedicated media thread (`prisma-media-<session_id>` in
/// `host::session`), so implementations need not be `Sync` and may keep thread-affine GPU / COM
/// objects.
///
/// Methods with default implementations represent optional capabilities; the defaults report
/// "not supported" or do nothing.
pub trait HostBackend: Send {
    /// Returns the human-readable encoder / GPU name shown on the connecting side.
    ///
    /// The session forwards this string as `AuthResult.host_gpu_name`; when
    /// [`Self::supports_display_reconciliation`] is true the session tags it with the
    /// `DisplayReconcileV1` capability marker.
    fn name(&self) -> String;

    /// Returns the displays that can currently be streamed.
    ///
    /// Called once at session startup for `AuthResult`; later changes arrive through
    /// [`Self::apply_virtual_display`] and committed physical hotplug updates through
    /// [`Self::apply_physical_topology`].
    fn topology(&self) -> DisplayTopology;

    /// Re-enumerates the physical displays currently attached to the operating system.
    ///
    /// Called on the media thread at a fixed interval during an authenticated session. The
    /// returned topology feeds the session's two-poll debounce: implementations must not modify
    /// the committed session topology, session-owned virtual IDD outputs or their ownership.
    /// They may refresh backend-private capture routing state as part of a complete snapshot
    /// (for example DXGI output bindings and display identity / rectangle lookup tables).
    /// Returning an error, including for an incomplete snapshot, tells the session to keep its
    /// previous topology, clear any unconfirmed physical candidate and retry on the next fixed
    /// poll. The default implementation reports the cached [`Self::topology`], so platforms
    /// without OS polling produce no hotplug events.
    fn enumerate_physical_topology(&mut self) -> Result<DisplayTopology, String> {
        Ok(self.topology())
    }

    /// Commits a merged physical-topology update produced by the session.
    ///
    /// `topology` already carries the session's virtual IDD outputs, privacy flag and Seamless
    /// sandbox markers verbatim. Implementations must apply it without creating, removing or
    /// taking ownership of virtual outputs. The default implementation does nothing.
    fn apply_physical_topology(&mut self, topology: DisplayTopology) {
        let _ = topology;
    }

    /// Creates the encoder for `display_id`, or reconfigures it when it already exists.
    ///
    /// `caps` is what the peer can decode; the returned [`TrackProfile`] is what was actually
    /// chosen and is forwarded to the peer in `ConfigureVideoTrack`.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific error message when `display_id` is unknown or the encoder
    /// cannot be created or reconfigured (for example missing capture permission or an
    /// unsupported mode).
    fn configure_track(
        &mut self,
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
    ) -> Result<TrackProfile, String>;

    /// Drops the encoder and capture resources of `display_id`, if any.
    fn close_track(&mut self, display_id: u32);

    /// Captures the newest frame of `display_id` and encodes it.
    ///
    /// Waits up to `timeout_ms` for a new frame; an empty result means the screen did not change
    /// within that timeout. Implementations may ignore the timeout and poll without blocking
    /// (macOS uses it only to bound its wait for asynchronous encoder output, because capture is
    /// callback-driven). A pending keyframe request on a static screen is answered by
    /// re-encoding the last captured frame with a forced keyframe; the request is confirmed only
    /// by a real keyframe output and is retried a bounded number of times before it is recorded
    /// as exhausted. If no frame has ever been captured the request stays pending and the call
    /// returns an empty result without an error.
    ///
    /// # Errors
    ///
    /// Returns a typed error when capture or encode fails. RetryDeferred is not an attempt and
    /// never consumes the failure budget; repeated real failures eventually isolate the track.
    fn capture_and_encode(
        &mut self,
        display_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<EncodedFrame>, VideoCaptureError>;

    /// Returns `true` when this backend can capture and encode multiple displays in parallel
    /// through [`Self::capture_and_encode_batch`].
    ///
    /// Defaults to `false` so sequential backends and deterministic scheduling tests keep exact
    /// per-track timing order.
    fn supports_parallel_batch_capture(&self) -> bool {
        false
    }

    /// Captures and encodes multiple displays in one tick, returning one `(result, elapsed)` pair
    /// per `(display_id, timeout_ms)` request in the same order.
    ///
    /// The default implementation polls each display sequentially. Hardware multi-display backends
    /// (such as Windows DXGI + NVENC) override this to capture ready frames first and encode them
    /// concurrently across multiple NVENC engines.
    fn capture_and_encode_batch(
        &mut self,
        requests: &[(u32, u32)],
    ) -> Vec<(
        Result<Vec<EncodedFrame>, VideoCaptureError>,
        std::time::Duration,
    )> {
        requests
            .iter()
            .map(|&(display_id, timeout_ms)| {
                let started = std::time::Instant::now();
                let res = self.capture_and_encode(display_id, timeout_ms);
                (res, started.elapsed())
            })
            .collect()
    }

    /// Takes the profile that must be re-announced via `ConfigureVideoTrack` after the encoder
    /// fell back to a different codec/chroma on its first frame.
    ///
    /// Returns `Some` at most once per successful fallback. The session calls this after
    /// `capture_and_encode` succeeds and sends `ConfigureVideoTrack` before the frame from the
    /// same capture call. The default implementation returns `None`.
    fn take_profile_update(&mut self, _display_id: u32) -> Option<TrackProfile> {
        None
    }

    /// Updates bitrate and/or frame rate for `display_id` in-place without rebuilding the encoder
    /// or forcing a client decoder reset (`ConfigureVideoTrack`).
    ///
    /// Returns `true` when the active encoder accepted the live update; returns `false` when the
    /// backend does not support in-place rate control for this track and the caller should fall
    /// back to [`Self::configure_track`].
    fn update_track_rate(
        &mut self,
        _display_id: u32,
        _target_fps: u16,
        _max_bitrate_kbps: u32,
    ) -> bool {
        false
    }

    /// Returns whether `message` from `capture_and_encode` is a terminal video error that must
    /// not be counted against the failure budget or retried/rebuilt.
    ///
    /// The default implementation returns `false`.
    fn is_terminal_video_error(&self, _message: &str) -> bool {
        false
    }

    /// Takes the newest 0 ms fast-path cursor update for `display_id`, if any.
    ///
    /// The default implementation returns `None` for backends that do not send cursor updates
    /// separately from the video frame.
    fn take_cursor(&mut self, _display_id: u32) -> Option<CursorFastUpdate> {
        None
    }

    /// Takes the cached fast-path cursor updates for the active displays after one media tick's
    /// cursor sampling round.
    ///
    /// Backends that sample one global cursor per tick return at most one update regardless of
    /// how many displays are active; backends with per-display buffered snapshots can drain
    /// every active display from the current tick instead of rotating a single anchor across
    /// ticks. The default implementation samples at most the first active display, which is the
    /// conservative choice for backends whose `take_cursor` samples one global cursor per call;
    /// a backend that buffers per-display updates must override this method.
    fn take_cursor_updates(&mut self, active_displays: &[u32]) -> Vec<CursorFastUpdate> {
        active_displays
            .first()
            .and_then(|display_id| self.take_cursor(*display_id))
            .into_iter()
            .collect()
    }

    /// Makes the next encoded frame of `display_id` a keyframe.
    fn force_keyframe(&mut self, display_id: u32);

    /// Asks the encoder to stop referencing `damaged_frame_id` (peer lost it).
    ///
    /// `last_good_frame_id` is the newest frame the peer confirmed receiving. Backends without
    /// reference invalidation may fall back to [`Self::force_keyframe`].
    fn invalidate_reference(
        &mut self,
        display_id: u32,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    );

    /// Injects remote mouse / keyboard events into the local desktop session.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific error message when the platform cannot post an event batch.
    fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String>;

    /// Optional lock-independent input injector handle so a dedicated OS input thread can deliver
    /// mouse and keyboard events without waiting behind screen capture, encoding, or display
    /// reconfiguration on the media thread.
    fn input_fast_path(
        &self,
    ) -> Option<std::sync::Arc<dyn Fn(&[InputEvent]) -> Result<(), String> + Send + Sync>> {
        None
    }

    /// Returns whether this backend supports atomic `ControlMessage::PasteText` + `PasteResult`
    /// (`;caps=clipboardpastev1`).
    fn supports_clipboard_paste_v1(&self) -> bool {
        false
    }

    /// Returns the operating system this host explicitly advertises in `AuthResult`.
    fn host_platform(&self) -> Option<prismadesk_proto::HostPlatform> {
        None
    }

    /// Optional off-media-thread handler executing `PasteText` serially on the input worker.
    fn paste_fast_path(
        &self,
    ) -> Option<std::sync::Arc<dyn Fn(u64, &str) -> prismadesk_proto::PasteTextStatus + Send + Sync>>
    {
        None
    }

    /// Fallback synchronous execution of `PasteText` on the media thread when no fast input
    /// worker is active.
    fn execute_paste_text(
        &mut self,
        _request_id: u64,
        _text: &str,
    ) -> prismadesk_proto::PasteTextStatus {
        prismadesk_proto::PasteTextStatus::Rejected
    }

    /// Optional notification hook invoked immediately when an emergency `ReleaseAllKeys` arrives
    /// so any in-progress `PasteText` aborts before injecting `Ctrl+V`.
    fn emergency_release_notifier(&self) -> Option<std::sync::Arc<dyn Fn() + Send + Sync>> {
        None
    }

    /// Returns how many input events have been injected so far (diagnostics).
    ///
    /// The default implementation returns `0` for backends that do not count events.
    fn injected_input_count(&self) -> u64 {
        0
    }

    /// Executes an authenticated OS power / SAS command (`SendCtrlAltDel`, `LockWorkstation`,
    /// etc.).
    ///
    /// The default implementation rejects every command as unsupported.
    ///
    /// # Errors
    ///
    /// Returns an error message when the command is unsupported or the OS rejects it.
    fn execute_power(&mut self, cmd: HostPowerCommand) -> Result<(), String> {
        let _ = cmd;
        Err("power commands are not supported on this host backend".into())
    }

    /// Returns whether this backend can execute `ReconcileClientDisplays` and return a real
    /// report.
    ///
    /// When true, the session tags [`Self::name`] with the `DisplayReconcileV1` capability so
    /// controllers know to send `ReconcileClientDisplays` instead of the legacy
    /// `MatchClientDisplays`. The default is `false`.
    fn supports_display_reconciliation(&self) -> bool {
        false
    }

    /// Applies a virtual display / privacy mode / client display matching command.
    ///
    /// Returns the display topology after the command. The default implementation returns the
    /// current [`Self::topology`] unchanged for every command except `ReconcileClientDisplays`,
    /// which it rejects.
    ///
    /// # Errors
    ///
    /// Returns an error message when the command is unsupported or the platform rejects it.
    fn apply_virtual_display(
        &mut self,
        cmd: VirtualDisplayCommand,
    ) -> Result<DisplayTopology, String> {
        if matches!(cmd, VirtualDisplayCommand::ReconcileClientDisplays { .. }) {
            return Err(
                "this host backend does not support full client-display topology reconciliation"
                    .into(),
            );
        }
        Ok(self.topology())
    }

    /// Takes the report produced by the newest full-topology reconciliation, if any.
    ///
    /// The session calls this right after a successful [`Self::apply_virtual_display`] command;
    /// the default returns `None`.
    fn take_display_mapping_report(&mut self) -> Option<DisplayMappingReport> {
        None
    }

    /// Returns `(active, curtain_monitors, physical_input_blocked, local_speakers_muted)` when
    /// privacy mode status reporting is supported.
    ///
    /// The default returns `None`, which tells the session not to send `PrivacyModeStatus`.
    fn privacy_mode_status(&self) -> Option<(bool, u32, bool, bool)> {
        None
    }

    /// Writes `payload` to the local host clipboard on request from the authenticated operator.
    ///
    /// The default implementation accepts and discards the payload.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific error message when the clipboard cannot be updated.
    fn set_clipboard(&mut self, payload: ClipboardPayload) -> Result<(), String> {
        let _ = payload;
        Ok(())
    }

    /// Reads the local host clipboard in `format` when explicitly requested by the operator.
    ///
    /// `Ok(None)` means the clipboard holds no data in the requested format. The default
    /// implementation always returns `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific error message when the clipboard cannot be read.
    fn get_clipboard(
        &mut self,
        format: ClipboardFormatKind,
    ) -> Result<Option<ClipboardPayload>, String> {
        let _ = format;
        Ok(None)
    }

    /// Polls for new local host clipboard changes (`(sequence, formats, byte_len, payload)`),
    /// suppressing self-writes so no echo loop occurs.
    ///
    /// `sequence` is the platform clipboard sequence number, `formats` the available formats,
    /// `byte_len` the payload size advertised in `ClipboardOffer`, and `payload` the data sent as
    /// `Clipboard`. The default returns `None`.
    fn poll_clipboard_change(
        &mut self,
    ) -> Option<(u64, Vec<ClipboardFormatKind>, u64, ClipboardPayload)> {
        None
    }

    /// Configures or mutes/unmutes host audio loopback capture.
    ///
    /// `enabled` turns capture on or off; `codec`, `sample_rate_hz` and `channels` select the
    /// packet encoding and format. The default does nothing.
    ///
    /// # Errors
    ///
    /// Returns a backend-specific error message when the audio capture device cannot be
    /// configured.
    fn configure_audio(
        &mut self,
        enabled: bool,
        codec: AudioCodec,
        sample_rate_hz: u32,
        channels: u8,
    ) -> Result<(), String> {
        let _ = (enabled, codec, sample_rate_hz, channels);
        Ok(())
    }

    /// Polls the next captured host audio packet, if available.
    ///
    /// The session rebases every packet onto its monotonic clock and tags the capture generation.
    /// The default returns `None`.
    fn poll_audio(&mut self) -> Option<AudioPacket> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tags_match_the_wire_layout() {
        assert_eq!(format_tag(VideoCodec::Hevc, ChromaFormat::Yuv420), 2);
        assert_eq!(format_tag(VideoCodec::H264, ChromaFormat::Yuv420), 0x22);
        assert_eq!(
            format_tag(VideoCodec::Av1, ChromaFormat::Yuv444Native),
            0x10
        );
        assert_eq!(
            format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444DualNv12),
            1
        );
    }

    #[test]
    fn capture_lifecycle_keeps_the_first_stop_error_across_polls() {
        let mut lifecycle = CaptureLifecycle::default();
        assert_eq!(lifecycle.poll_terminal_error(), None);

        lifecycle.record_error("stream stopped by the system");
        let expected = capture_stopped_error("stream stopped by the system");
        assert!(is_terminal_capture_error(&expected));
        for _ in 0..3 {
            assert_eq!(
                lifecycle.poll_terminal_error().as_deref(),
                Some(expected.as_str())
            );
        }

        lifecycle.record_error("a later error must not replace the terminal state");
        assert_eq!(
            lifecycle.poll_terminal_error().as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn start_wait_outcomes_distinguish_started_failed_timeout_and_disconnect() {
        use std::sync::mpsc::RecvTimeoutError;

        assert_eq!(
            classify_start_wait(Ok(Ok(()))),
            CaptureStartOutcome::Started
        );
        assert_eq!(
            classify_start_wait(Ok(Err("screen recording denied".into()))),
            CaptureStartOutcome::Failed("screen recording denied".into())
        );
        assert_eq!(
            classify_start_wait(Err(RecvTimeoutError::Timeout)),
            CaptureStartOutcome::TimedOut
        );
        assert_eq!(
            classify_start_wait(Err(RecvTimeoutError::Disconnected)),
            CaptureStartOutcome::Disconnected
        );
    }

    #[test]
    fn late_start_error_is_read_by_the_normal_capture_poll() {
        let mut lifecycle = CaptureLifecycle::default();
        assert_eq!(
            classify_start_wait(Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            CaptureStartOutcome::TimedOut
        );
        lifecycle.mark_start_timed_out();
        lifecycle.record_error("screen recording permission denied");

        let expected = capture_stopped_error("screen recording permission denied");
        assert_eq!(
            lifecycle.poll_terminal_error().as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            lifecycle.poll_terminal_error().as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn start_timeout_without_a_late_error_stays_terminal() {
        let mut lifecycle = CaptureLifecycle::default();
        lifecycle.mark_start_timed_out();

        let expected = capture_stopped_error(CAPTURE_START_TIMEOUT_REASON);
        assert_eq!(
            lifecycle.poll_terminal_error().as_deref(),
            Some(expected.as_str())
        );
        lifecycle.record_error("error arriving after the timeout was already polled");
        assert_eq!(
            lifecycle.poll_terminal_error().as_deref(),
            Some(expected.as_str())
        );
    }
    #[test]
    fn replacement_fake_encoder_continues_after_last_successful_output() {
        struct FakeEncoder {
            next: u32,
        }
        impl FakeEncoder {
            fn emit(&mut self) -> u32 {
                let emitted = self.next;
                self.next = self.next.wrapping_add(1);
                emitted
            }
        }

        let mut original = FakeEncoder {
            next: replacement_next_frame_id(None),
        };
        assert_eq!(original.emit(), 1);
        let last = original.emit();
        assert_eq!(last, 2);
        let mut replacement = FakeEncoder {
            next: replacement_next_frame_id(Some(last)),
        };
        assert_eq!(replacement.emit(), 3);
        assert_eq!(replacement_next_frame_id(Some(u32::MAX)), 0);
    }

    #[test]
    fn forced_keyframe_submission_failure_rearms_the_request() {
        let mut request = ForcedKeyframeTracker::initially_requested();
        assert_eq!(request.state(), KeyframeRequestState::Requested);
        assert!(request.should_submit_forced());

        // A rejected first submission keeps the request armed for the next poll.
        request.submission_failed();
        assert_eq!(request.state(), KeyframeRequestState::Requested);
        assert!(request.should_submit_forced());
        assert!(request.owed());

        // An accepted submission is in flight; if a retry submission is rejected the request
        // must be armed again instead of being dropped.
        request.forced_submitted();
        assert_eq!(request.state(), KeyframeRequestState::Submitted);
        assert!(request.is_in_flight());
        request.submission_failed();
        assert_eq!(request.state(), KeyframeRequestState::Requested);
        assert!(request.should_submit_forced());
        assert!(request.owed());
    }

    #[test]
    fn predicted_encoder_output_does_not_confirm_a_forced_keyframe() {
        let mut request = ForcedKeyframeTracker::initially_requested();
        request.forced_submitted();

        assert!(!request.observe_output(false));
        assert_eq!(request.state(), KeyframeRequestState::Submitted);
        assert!(request.owed());
        assert!(request.should_submit_forced());

        assert!(request.observe_output(true));
        assert_eq!(request.state(), KeyframeRequestState::Confirmed);
        assert!(!request.owed());
        assert!(!request.should_submit_forced());
        assert!(!request.observe_output(true));
    }

    #[test]
    fn late_idr_output_is_harvested_on_the_next_poll_and_confirms_the_request() {
        let mut request = ForcedKeyframeTracker::initially_requested();

        // Round one submits the forced frame, but the encoder callback misses the poll wait.
        request.forced_submitted();
        assert!(!request.settle_unconfirmed());
        assert_eq!(request.state(), KeyframeRequestState::Submitted);
        assert!(request.is_in_flight());

        // Round two drains the callback queue: predicted output does not confirm, the late IDR
        // harvested from the same queue does.
        assert!(request.observe_outputs([false, true]));
        assert_eq!(request.state(), KeyframeRequestState::Confirmed);
        assert!(!request.owed());
        assert!(!request.is_in_flight());
        assert!(!request.should_submit_forced());
    }

    #[test]
    fn bounded_forced_keyframe_submissions_end_in_exhausted_state() {
        let mut request = ForcedKeyframeTracker::initially_requested();
        for attempt in 1..=MAX_FORCED_KEYFRAME_SUBMISSIONS {
            assert!(
                request.should_submit_forced(),
                "attempt {attempt} must be allowed"
            );
            request.forced_submitted();
            assert_eq!(request.state(), KeyframeRequestState::Submitted);
            let exhausted = request.settle_unconfirmed();
            assert_eq!(
                exhausted,
                attempt == MAX_FORCED_KEYFRAME_SUBMISSIONS,
                "only the last allowed submission exhausts the request"
            );
        }

        assert_eq!(request.state(), KeyframeRequestState::Exhausted);
        assert!(request.owed());
        assert!(!request.is_in_flight());
        assert!(!request.should_submit_forced());
        assert!(!request.observe_output(false));
        assert_eq!(request.state(), KeyframeRequestState::Exhausted);
        // Late output is still observed while exhausted: a real IDR confirms the request.
        assert!(!request.settle_unconfirmed());
        assert!(request.observe_output(true));
        assert_eq!(request.state(), KeyframeRequestState::Confirmed);
    }

    #[test]
    fn new_keyframe_request_rearms_an_exhausted_tracker_with_a_fresh_budget() {
        let mut request = ForcedKeyframeTracker::default();
        assert_eq!(request.state(), KeyframeRequestState::Idle);
        assert!(!request.owed());
        // A keyframe output with no outstanding request confirms nothing and stays idle.
        assert!(!request.observe_output(true));
        assert_eq!(request.state(), KeyframeRequestState::Idle);

        request.request();
        assert_eq!(request.state(), KeyframeRequestState::Requested);
        for _ in 0..MAX_FORCED_KEYFRAME_SUBMISSIONS {
            request.forced_submitted();
            request.settle_unconfirmed();
        }
        assert_eq!(request.state(), KeyframeRequestState::Exhausted);

        request.request();
        assert_eq!(request.state(), KeyframeRequestState::Requested);
        assert!(request.should_submit_forced());

        // In-flight requests coalesce with a repeated request instead of resetting the budget.
        let mut attempts = 0;
        while request.should_submit_forced() {
            request.forced_submitted();
            attempts += 1;
            request.request();
            assert_eq!(request.state(), KeyframeRequestState::Submitted);
            assert!(attempts <= MAX_FORCED_KEYFRAME_SUBMISSIONS);
            request.settle_unconfirmed();
        }
        assert_eq!(attempts, MAX_FORCED_KEYFRAME_SUBMISSIONS);
        assert_eq!(request.state(), KeyframeRequestState::Exhausted);
    }
}
