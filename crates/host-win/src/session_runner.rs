//! Async Windows host runtime for the standalone `prismadesk-host` daemon.
//!
//! The module has two layers. `HostSessionEngine` is a synchronous per-session media and control
//! engine: it owns the capture backend, one encoder track per active display, audio capture, the
//! IDD virtual-display controller, Seamless RemoteApp state, input injection, power and clipboard.
//! Because it performs no socket I/O, its feedback loops (authentication, NACK/RFI, view mode,
//! track negotiation) can be unit-tested with synthetic or dry-run backends.
//!
//! `HostRuntime` is the async entry point: it connects to `prismadesk-serverd`, registers this
//! Windows host after dual-port STUN probing, and spawns a `run_peer_session` task for every
//! `SignalingMessage::PunchCoordinate`. Each session derives its own end-to-end `SessionCipher`
//! (the host is the responder), races UDP hole punching against Relay hot-standby through
//! `HybridSessionTransport`, and drives three task pipelines: an ordered egress task, a 5 ms audio
//! and clipboard auxiliary task, and a frame-paced media task that captures, encodes,
//FEC-packetizes
//! (GF(2^8) Cauchy Reed-Solomon, off the engine lock) and sends per-track shards.
//!
//! Wire compatibility: the control-message handling and per-track video layout mirror the desktop
//! client's host session (`desktop-client/src/host/session.rs`); both must stay in sync with
//! `prismadesk-proto`. Authentication uses `ControlMessage::Authenticate` with a SHA-256 password
//! proof; `AuthResult.host_gpu_name` advertises the `DisplayReconcileV1` and `;caps=420v2`
//! (`ClientCodecCapabilitiesV2`) capability suffixes.
//!
//! Platform support: capture, NVENC, WASAPI, input injection and virtual displays are Windows
//! backends; off Windows, and when DXGI initialization fails, the runtime falls back to the
//! synthetic test capture/encoder/audio backends. In that synthetic mode input injection,
//! virtual displays and clipboard access run in dry-run mode; power commands follow
//! `HostConfig::dry_run_power` (forced dry-run off Windows) and seamless-window OS calls are
//! dry-run only off Windows.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::c_void;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use prismadesk_net::{
    ActivePathState, DeviceIdentity, EncodedVideoShard, FecVideoPacketizer, HybridSessionTransport,
    InboundMediaEvent, OutboundShardRetransmitCache, SessionCipher,
    probe_nat_and_reflexive_candidates, read_maybe_encrypted_signaling_frame,
    write_signaling_frame_auto,
};
use prismadesk_proto::{
    AudioCaptureScope, AudioPacket, ChromaFormat, ClipboardFormatKind, ClipboardPayload,
    ColorBitDepth, ControlMessage, CursorFastUpdate, DEFAULT_SIGNALING_PORT,
    DEFAULT_STUN_PRIMARY_PORT, DEFAULT_STUN_SECONDARY_PORT, DeviceRole, DisplayDescriptor,
    DisplayMappingReport, DisplayMappingStatus, DisplayTopology, EncodeQualityMode,
    SeamlessClientCommand, SeamlessWindowEvent, SessionViewMode, SignalingMessage, VideoCodec,
    VideoFeedback, VideoTrackConfig, VirtualDisplayCommand,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::audio_wasapi::{
    AudioCaptureBackend, AudioCaptureConfig, VirtualSilentAudioCapturer, create_best_audio_capturer,
};
use crate::capture_dxgi_wgc::{
    BatchDisplayBinding, CaptureError, CaptureTarget, FrameCaptureBackend, IddOsIdentity,
    PhysicalTopologyObservation, PhysicalTopologyRefresh, SyntheticTestCaptureBackend,
};
use crate::clipboard_win::{ClipboardError, WinClipboardManager};
use crate::control_banner::{ControlBannerGuard, show_control_banner};
use crate::encode_nvenc::{
    ClientCodecCaps, EncodedFrameOutput, EncoderError, GpuCapabilityProfile, NvencSessionConfig,
    VideoEncoderBackend, create_best_encoder_checked, probe_nvenc_driver_caps,
};
use crate::input_power::{PowerManager, Win32InputInjector};
use crate::net_info::local_mac_addresses;
use crate::seamless_app::SeamlessAppController;
use crate::virtual_display::VirtualDisplayController;

/// Errors returned by the host engine, the peer-session runtime and their backends.
#[derive(Debug, Error)]
pub enum HostError {
    /// Transport, framing or protocol error from `prismadesk-net`.
    #[error("network error: {0}")]
    Net(#[from] prismadesk_net::NetError),
    /// OS socket or pipe I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Frame capture backend error.
    #[error("capture error: {0}")]
    Capture(#[from] crate::capture_dxgi_wgc::CaptureError),
    /// Encoder creation, reconfiguration or encoding error.
    #[error("encoder error: {0}")]
    Encoder(#[from] crate::encode_nvenc::EncoderError),
    /// Every active video track exhausted its independent capture/encode failure budget.
    #[error("host capture/encode failed: {0}")]
    AllVideoTracksFailed(String),
    /// A critical reliable control message could not be admitted into the reliable queue after
    /// its bounded retry budget, so the host ended its own session instead of dropping it.
    #[error("critical control admission failed: {0}")]
    ControlAdmission(String),
    /// Virtual-display / IDD control error.
    #[error("virtual display error: {0}")]
    VirtualDisplay(#[from] crate::virtual_display::VirtualDisplayError),
    /// Audio capture error.
    #[error("audio error: {0}")]
    Audio(#[from] crate::audio_wasapi::AudioError),
    /// Input injection or power command error.
    #[error("input/power error: {0}")]
    InputPower(#[from] crate::input_power::InputPowerError),
    /// Clipboard access error.
    #[error("clipboard error: {0}")]
    Clipboard(#[from] ClipboardError),
    /// Signaling server rejected the host registration with this message.
    #[error("signaling rejected registration: {0}")]
    SignalingRejected(String),
    /// Persistent device identity could not be loaded, created or rotated.
    #[error("device identity error: {0}")]
    Identity(String),
    /// A `host:port` address in the configuration could not be parsed.
    ///
    /// `addr` is the rejected address string and `reason` is the parser error message.
    #[error("invalid address '{addr}': {reason}")]
    InvalidAddress { addr: String, reason: String },
}

/// Persistent / CLI configuration for `prismadesk-host`.
///
/// The same struct is loaded from `--config-json`, defaulted and overridden by the CLI flags in
/// `main.rs`, and held by each session engine. It is serialized as JSON, so the field names are
/// part of the host configuration file format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    /// Signaling server (`prismadesk-serverd`) address as `host:port`.
    pub server_addr: String,
    /// Primary STUN endpoint (`host:port`) used for NAT probing.
    pub stun_primary: String,
    /// Secondary STUN endpoint (`host:port`) used for symmetric-NAT stride probing.
    pub stun_secondary: String,
    /// Unique device ID registered with signaling and used as the host-device ownership key.
    pub device_id: String,
    /// Human-readable host name sent in the signaling registration.
    pub device_name: String,
    /// Optional private cluster key used to wrap signaling frames and sent in `Register`.
    pub cluster_key: Option<String>,
    /// Optional host access password; `None` or empty means passwordless access.
    pub access_password: Option<String>,
    /// Default encode quality profile passed to encoder negotiation.
    pub default_quality: EncodeQualityMode,
    /// Target frame rate in hertz (clamped to `15..=360` when pacing frames).
    pub target_fps: u16,
    /// Maximum video bitrate budget in kbps.
    pub max_bitrate_kbps: u32,
    /// FEC overhead percentage handed to the video packetizer.
    pub fec_overhead_percent: u8,
    /// Number of video shards kept in the outbound retransmit cache for NACK replies.
    pub retransmit_cache_size: usize,
    /// Marks a Windows Session 0 service deployment; set from `--service-mode` and logged by the
    /// CLI, but not branched on by the session engine.
    pub service_mode: bool,
    /// When true, `PowerManager` performs no real OS power side effects.
    pub dry_run_power: bool,
    /// Legacy config flag kept for configuration-file compatibility.
    ///
    /// Production sessions now always require hardware-encoded tracks: `new_platform_best`,
    /// track creation and track reconfiguration fail with a concrete error instead of streaming
    /// synthetic test bitstreams, regardless of this flag. Defaults to `false`.
    #[serde(default)]
    pub require_hardware_encoder: bool,
}

impl HostConfig {
    /// Returns the access password enforced for incoming peers.
    ///
    /// `None` (or an empty string) means the host allows passwordless access; the blank case is
    /// normalized to `None` so callers only check one condition.
    pub fn effective_access_password(&self) -> Option<&str> {
        self.access_password.as_deref().filter(|pw| !pw.is_empty())
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            server_addr: format!("127.0.0.1:{DEFAULT_SIGNALING_PORT}"),
            stun_primary: format!("127.0.0.1:{DEFAULT_STUN_PRIMARY_PORT}"),
            stun_secondary: format!("127.0.0.1:{DEFAULT_STUN_SECONDARY_PORT}"),
            device_id: "win-host-rtx5070ti".into(),
            device_name: "Windows RTX 5070 Ti Workstation".into(),
            cluster_key: None,
            access_password: None,
            default_quality: EncodeQualityMode::VisualLossless444,
            target_fps: 120,
            max_bitrate_kbps: 150_000,
            fec_overhead_percent: 20,
            retransmit_cache_size: 2048,
            service_mode: false,
            dry_run_power: false,
            require_hardware_encoder: false,
        }
    }
}

/// Immediate outbound actions produced while handling a `ControlMessage`.
#[derive(Debug)]
pub enum SessionOutboundAction {
    /// Control reply to send back to the client.
    Control(ControlMessage),
    /// Cached video shard to resend in response to a selective NACK.
    RetransmitShard(EncodedVideoShard),
    /// Close the session once earlier replies are flushed (for example after a rejected
    /// `Authenticate`). The session loop stops reading and releases the transport.
    CloseSession,
}

/// Output produced by one streaming media tick.
///
/// `cursor` and `audio` are single-value convenience views of `RawMediaTick::cursors` and
/// `RawMediaTick::audio_packets`; the session runner uses the raw per-display cursor list and
/// packet list instead.
#[derive(Debug, Default)]
pub struct MediaTickOutput {
    /// First cursor fast-path update collected during the tick, if any.
    pub cursor: Option<CursorFastUpdate>,
    /// FEC-packetized video shards for every encoded frame of the tick.
    pub video_shards: Vec<EncodedVideoShard>,
    /// First audio packet drained during the tick, if any.
    pub audio: Option<AudioPacket>,
    /// All audio packets drained during the tick.
    pub audio_packets: Vec<AudioPacket>,
    /// Seamless window diff events observed during the tick.
    pub seamless_events: Vec<SeamlessWindowEvent>,
}

/// One encoded frame tagged with the video track it belongs to.
#[derive(Debug, Clone)]
pub struct TrackFrame {
    /// Identifier of the video track that produced the frame.
    pub track_id: u16,
    /// Encoded frame payload and metadata (including `substream_id` for Dual-NV12).
    pub frame: EncodedFrameOutput,
}

/// Phase A of one media tick: GPU capture and encode are done, FEC is not applied yet.
#[derive(Debug, Default)]
pub struct RawMediaTick {
    /// Hardware cursor updates collected from every capture target.
    pub cursors: Vec<CursorFastUpdate>,
    /// Encoded video frames, each tagged with the track that produced it.
    pub frames: Vec<TrackFrame>,
    /// First audio packet drained during the tick, if any.
    pub audio: Option<AudioPacket>,
    /// All audio packets drained during the tick.
    pub audio_packets: Vec<AudioPacket>,
    /// Seamless window diff events observed during the tick.
    pub seamless_events: Vec<SeamlessWindowEvent>,
    /// FEC overhead percentage copied from the host configuration for Phase B.
    pub fec_overhead_percent: u8,
}

/// Computes microsecond-precision frame pacing interval for `15Hz`–`360Hz` high-refresh displays
/// (`160Hz` -> exact `6_250 µs`, `240Hz` -> `4_166 µs`, `360Hz` -> `2_777 µs`).
///
/// `target_fps` is clamped to `15..=360`; the result is floored at `2_500 µs` and truncates the
/// fractional microsecond from `1_000_000 / fps`.
pub fn compute_frame_period(target_fps: u16) -> Duration {
    let clamped_fps = target_fps.clamp(15, 360) as u64;
    Duration::from_micros((1_000_000 / clamped_fps).max(2_500))
}

/// Constant-time 32-byte digest comparison (XOR fold with `black_box` barrier against timing side channels).
///
/// Returns `true` only when all 32 bytes are equal. The XOR accumulator is evaluated over the whole
/// input without short-circuiting, and `black_box` plus `#[inline(never)]` keep the optimizer from
/// reintroducing an early exit.
#[inline(never)]
pub fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut acc = 0u8;
    for i in 0..32 {
        acc |= std::hint::black_box(a[i] ^ b[i]);
    }
    std::hint::black_box(acc) == 0
}

/// Phase B of a media tick: GF(256) FEC packetization. CPU-bound and independent of the engine,
/// so the session runner runs it off the async workers without holding the engine lock.
///
/// Every encoded frame is split into shards carrying its track, substream, frame ID, keyframe /
/// intra-refresh flags, encode time, format tag, shared `capture_pts_us` and bitstream.
///
/// # Errors
///
/// Returns a `prismadesk_net::NetError` when a frame cannot be packetized (for example an empty
/// or oversized bitstream).
pub fn packetize_media_tick(
    tick: &RawMediaTick,
) -> Result<Vec<EncodedVideoShard>, prismadesk_net::NetError> {
    let packetizer = FecVideoPacketizer::new(tick.fec_overhead_percent);
    let mut shards = Vec::new();
    for track_frame in &tick.frames {
        let frame = &track_frame.frame;
        shards.extend(packetizer.packetize_frame_with_pts(
            track_frame.track_id,
            frame.substream_id,
            frame.frame_id,
            frame.is_keyframe,
            frame.is_intra_refresh,
            frame.host_encode_us,
            frame.format_tag,
            frame.capture_pts_us,
            &frame.bitstream,
        )?);
    }
    Ok(shards)
}

/// One video track: a capture target (one display or seamless window) and its own encoder.
struct TrackState {
    /// Display ID reported in `VideoTrackConfig::target_id`.
    display_id: u32,
    /// Capture target polled each media tick for this track.
    target: CaptureTarget,
    /// Dedicated encoder session; dropping it closes the encoder.
    encoder: Box<dyn VideoEncoderBackend>,
    /// Independent capture/encode health and quarantine state.
    health: TrackHealth,
    /// Set by a media fence until this track actually emits a complete keyframe batch.
    /// While set, every encode attempt re-requests a keyframe and incomplete output is dropped.
    recovery_pending: bool,
    /// Explicit host-side request state, independent of encoder-internal one-shot flags.
    keyframe_requested: bool,
    /// Consecutive forced recovery attempts that returned an empty or incomplete keyframe batch.
    incomplete_recovery_attempts: u32,
}

impl TrackState {
    /// Returns whether this track still owes an independently decodable keyframe.
    fn needs_keyframe(&self) -> bool {
        self.recovery_pending || self.keyframe_requested
    }
}

/// Consecutive capture / encode failures before one track is quarantined.
const MAX_MEDIA_FAILURES: u32 = 60;

/// Forced keyframe recovery attempts allowed to return empty or incomplete keyframe batches before
/// the track is terminated with an explicit reason instead of retrying forever.
const MAX_INCOMPLETE_RECOVERY_ATTEMPTS: u32 = 8;

/// Per-track media health. Quarantined tracks are skipped until track configuration is refreshed.
#[derive(Debug, Default)]
struct TrackHealth {
    attempts: u64,
    failures: u64,
    consecutive_failures: u32,
    last_capture: Option<Duration>,
    max_capture: Duration,
    last_error: Option<String>,
    quarantined: bool,
    /// Set after a terminal encoder failure; such a track is never retried or rebuilt.
    terminal: bool,
}

impl TrackHealth {
    /// Records polling work without erasing a previous capture or encode failure.
    fn record_attempt(&mut self, elapsed: Duration) {
        self.attempts = self.attempts.saturating_add(1);
        self.last_capture = Some(elapsed);
        self.max_capture = self.max_capture.max(elapsed);
    }

    fn record_success(&mut self, elapsed: Duration) {
        self.record_attempt(elapsed);
        self.consecutive_failures = 0;
        self.last_error = None;
    }

    /// Records one failed attempt and returns true only when this crosses the quarantine budget.
    fn record_failure(&mut self, elapsed: Duration, error: &str) -> bool {
        self.attempts = self.attempts.saturating_add(1);
        self.failures = self.failures.saturating_add(1);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_capture = Some(elapsed);
        self.max_capture = self.max_capture.max(elapsed);
        self.last_error = Some(error.to_owned());
        if self.consecutive_failures >= MAX_MEDIA_FAILURES {
            let newly_quarantined = !self.quarantined;
            self.quarantined = true;
            newly_quarantined
        } else {
            false
        }
    }

    /// Immediately quarantines a track after a terminal encoder failure without spending the
    /// consecutive-failure budget. Terminal tracks are never retried or rebuilt.
    fn record_terminal_failure(&mut self, elapsed: Duration, error: &str) {
        self.attempts = self.attempts.saturating_add(1);
        self.failures = self.failures.saturating_add(1);
        self.last_capture = Some(elapsed);
        self.max_capture = self.max_capture.max(elapsed);
        self.last_error = Some(error.to_owned());
        self.terminal = true;
        self.quarantined = true;
    }

    fn failure_rate(&self) -> f64 {
        if self.attempts == 0 {
            0.0
        } else {
            self.failures as f64 / self.attempts as f64
        }
    }
}

/// Failed authentications tolerated per observed direct peer IP inside [`AUTH_FAILURE_WINDOW`]
/// before that source is temporarily throttled.
const AUTH_FAILURE_THRESHOLD: u32 = 5;
/// Window in which failed authentications accumulate toward the source/global thresholds.
const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Backoff applied to a directly observed peer IP the first time it crosses the source threshold.
const AUTH_SOURCE_BACKOFF_INITIAL: Duration = Duration::from_secs(15);
/// Upper bound of the per-source exponential backoff.
const AUTH_SOURCE_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
/// Failed authentications tolerated process-wide inside [`AUTH_FAILURE_WINDOW`] before the
/// global backoff engages. Catches device-id rotation and distributed source rotation.
const AUTH_GLOBAL_FAILURE_THRESHOLD: u32 = 20;
/// Short process-wide backoff applied after the global failure budget is exhausted.
const AUTH_GLOBAL_BACKOFF_INITIAL: Duration = Duration::from_secs(2);
/// Upper bound of the global exponential backoff; short enough that legitimate peers recover.
const AUTH_GLOBAL_BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Maximum distinct direct peer IPs tracked by [`AuthThrottle`] to bound memory use.
const AUTH_TRACKED_SOURCE_LIMIT: usize = 1024;
/// Consecutive rejected `Authenticate` messages allowed within one host session.
const AUTH_MAX_FAILURES_PER_SESSION: u32 = 3;
/// `AuthResult.reason` returned while an authentication throttle is active.
const AUTH_LOCKED_REASON: &str = "too many failed attempts; retry later";
/// `AuthResult.reason` / `AppLaunchFailed.reason` returned when a peer requests
/// `SessionViewMode::SeamlessApp`: WGC window, menu-tree and process-isolated audio capture are
/// not implemented, and falling back to a desktop display would expose the rest of the desktop.
const SEAMLESS_APP_UNSUPPORTED_REASON: &str =
    "application capture is not supported yet; choose full desktop mode";

/// Observed network origin of an inbound session, used as the rate-limit key.
///
/// `Authenticate.device_id` is self-reported and unauthenticated, so it is intentionally *not*
/// part of the throttle key: keying on it lets an attacker lock out a victim's device id or
/// evict penalized entries by rotating ids. Only the observed direct peer IP is keyed; under a
/// shared relay the remote address is the relay server, so those sessions rely on the global
/// failure budget instead of letting one relay client lock out every other relay client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthPeerSource {
    /// Directly observed peer IP from a non-relayed transport path.
    Direct(IpAddr),
    /// Relay-shared or not-yet-known source: only the global bucket applies.
    SharedOrUnknown,
}

/// Maps an active transport path to the authentication rate-limit key.
///
/// Direct tiers expose the peer's own address; relay tiers expose the shared relay address,
/// which must not be used as a per-client bucket.
fn auth_peer_source_from_path(path: Option<ActivePathState>) -> AuthPeerSource {
    match path {
        Some(path) if !path.is_relayed => AuthPeerSource::Direct(path.remote_addr.ip()),
        _ => AuthPeerSource::SharedOrUnknown,
    }
}

/// Failure bookkeeping for one authentication rate-limit bucket.
#[derive(Debug)]
struct AuthAttemptState {
    /// Failures accumulated in the current window.
    failures: u32,
    /// Start of the current failure-counting window.
    window_start: Instant,
    /// If set, this bucket rejects attempts until this instant.
    backoff_until: Option<Instant>,
    /// Number of backoffs triggered so far; drives the exponential delay.
    backoff_level: u32,
    /// Most recent failure time, used for expiry cleanup and eviction.
    last_failure: Instant,
}

impl AuthAttemptState {
    /// Creates an empty bucket starting at `now`.
    fn new(now: Instant) -> Self {
        Self {
            failures: 0,
            window_start: now,
            backoff_until: None,
            backoff_level: 0,
            last_failure: now,
        }
    }

    /// Returns the remaining backoff, clearing an expired backoff and starting a fresh window.
    fn backoff_remaining(&mut self, now: Instant) -> Option<Duration> {
        if let Some(until) = self.backoff_until {
            if now < until {
                return Some(until.saturating_duration_since(now));
            }
            self.backoff_until = None;
            self.failures = 0;
            self.window_start = now;
            if now.saturating_duration_since(self.last_failure) > AUTH_FAILURE_WINDOW {
                self.backoff_level = 0;
            }
            return None;
        }
        if now.saturating_duration_since(self.last_failure) > AUTH_FAILURE_WINDOW {
            self.backoff_level = 0;
        }
        if now.saturating_duration_since(self.window_start) > AUTH_FAILURE_WINDOW {
            self.failures = 0;
            self.window_start = now;
        }
        None
    }

    /// Records one failure and returns `true` when this failure crossed `threshold` and started
    /// a new backoff. Attempts arriving while a backoff is already active never extend it.
    fn record_failure(
        &mut self,
        now: Instant,
        threshold: u32,
        initial: Duration,
        max: Duration,
    ) -> bool {
        if let Some(until) = self.backoff_until {
            if now < until {
                return false;
            }
            self.backoff_until = None;
            self.failures = 0;
            self.window_start = now;
            if now.saturating_duration_since(self.last_failure) > AUTH_FAILURE_WINDOW {
                self.backoff_level = 0;
            }
        } else if now.saturating_duration_since(self.window_start) > AUTH_FAILURE_WINDOW {
            if now.saturating_duration_since(self.last_failure) > AUTH_FAILURE_WINDOW {
                self.backoff_level = 0;
            }
            self.failures = 0;
            self.window_start = now;
        }
        self.failures = self.failures.saturating_add(1);
        self.last_failure = now;
        if self.failures < threshold {
            return false;
        }
        let exponent = self.backoff_level.min(16);
        let backoff = initial.saturating_mul(1u32 << exponent).min(max);
        self.backoff_until = Some(now + backoff);
        self.backoff_level = self.backoff_level.saturating_add(1);
        self.failures = 0;
        self.window_start = now;
        true
    }
}

/// Outcome of recording one failed authentication attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AuthFailureOutcome {
    /// The observed direct source IP crossed its threshold and is now throttled.
    source_locked: bool,
    /// The process-wide failure budget was exhausted and global backoff started.
    global_locked: bool,
}

/// Process-wide authentication throttle keyed by observed direct peer IP plus a global budget.
///
/// Every host session in this process shares one table. The unauthenticated, client-supplied
/// `Authenticate.device_id` is never used as a throttle key. Gate checks happen *before*
/// credential verification and failures are only recorded after a wrong proof, so attempts
/// rejected by an active backoff never extend it (an attacker cannot hold the host throttled
/// forever by hammering). A successful authentication clears the source entry and the global
/// failure state. All methods take an explicit `now` so tests can drive time without sleeping.
#[derive(Debug, Default)]
struct AuthThrottle {
    global: Option<AuthAttemptState>,
    sources: BTreeMap<IpAddr, AuthAttemptState>,
}

impl AuthThrottle {
    /// Creates an empty throttle table.
    fn new() -> Self {
        Self::default()
    }

    /// Returns the remaining throttle for `source` (or the global bucket), or `None` when an
    /// authentication attempt may proceed to credential verification.
    fn gate_remaining(&mut self, source: AuthPeerSource, now: Instant) -> Option<Duration> {
        let mut remaining = None;
        if let AuthPeerSource::Direct(ip) = source {
            if let Some(entry) = self.sources.get_mut(&ip) {
                if let Some(left) = entry.backoff_remaining(now) {
                    remaining = Some(left);
                }
            }
        }
        if let Some(global) = self.global.as_mut() {
            if let Some(left) = global.backoff_remaining(now) {
                remaining = Some(remaining.map_or(left, |current: Duration| current.max(left)));
            }
        }
        remaining
    }

    /// Records one failed authentication attempt for `source` and the global bucket.
    fn record_failure(&mut self, source: AuthPeerSource, now: Instant) -> AuthFailureOutcome {
        self.prune_sources(now);
        let mut source_locked = false;
        if let AuthPeerSource::Direct(ip) = source {
            if !self.sources.contains_key(&ip) {
                while self.sources.len() >= AUTH_TRACKED_SOURCE_LIMIT {
                    // Never evict a source that is currently serving a backoff: an attacker
                    // rotating addresses must not push penalized entries out of the table.
                    if !self.evict_unlocked_source(now) {
                        break;
                    }
                }
            }
            if self.sources.len() < AUTH_TRACKED_SOURCE_LIMIT || self.sources.contains_key(&ip) {
                let entry = self
                    .sources
                    .entry(ip)
                    .or_insert_with(|| AuthAttemptState::new(now));
                source_locked = entry.record_failure(
                    now,
                    AUTH_FAILURE_THRESHOLD,
                    AUTH_SOURCE_BACKOFF_INITIAL,
                    AUTH_SOURCE_BACKOFF_MAX,
                );
            }
        }
        let global = self
            .global
            .get_or_insert_with(|| AuthAttemptState::new(now));
        let global_locked = global.record_failure(
            now,
            AUTH_GLOBAL_FAILURE_THRESHOLD,
            AUTH_GLOBAL_BACKOFF_INITIAL,
            AUTH_GLOBAL_BACKOFF_MAX,
        );
        AuthFailureOutcome {
            source_locked,
            global_locked,
        }
    }

    /// Clears the source bucket for `source` and resets the global bucket after a successful
    /// authentication.
    fn record_success(&mut self, source: AuthPeerSource) {
        if let AuthPeerSource::Direct(ip) = source {
            self.sources.remove(&ip);
        }
        self.global = None;
    }

    /// Drops source entries that are neither actively throttled nor recently failed.
    fn prune_sources(&mut self, now: Instant) {
        self.sources.retain(|_, entry| {
            let locked = entry.backoff_until.is_some_and(|until| now < until);
            let recent = now.saturating_duration_since(entry.last_failure) <= AUTH_FAILURE_WINDOW;
            locked || recent
        });
    }

    /// Evicts the oldest source that is not currently in backoff. Returns `false` when every
    /// tracked source is actively throttled, in which case a new source is simply not keyed
    /// per-IP (the global bucket still records its failures).
    fn evict_unlocked_source(&mut self, now: Instant) -> bool {
        let victim = self
            .sources
            .iter()
            .filter(|(_, entry)| !entry.backoff_until.is_some_and(|until| now < until))
            .min_by_key(|(_, entry)| entry.last_failure)
            .map(|(ip, _)| *ip);
        match victim {
            Some(ip) => {
                self.sources.remove(&ip);
                true
            }
            None => false,
        }
    }
}

/// Process-wide throttle shared by every host session in this process.
static PROCESS_AUTH_THROTTLE: LazyLock<Arc<Mutex<AuthThrottle>>> =
    LazyLock::new(|| Arc::new(Mutex::new(AuthThrottle::new())));

/// Self-contained per-session Host media & control engine.
///
/// Decoupled from socket I/O so every feedback loop (NACK, RFI, Virtual Display, Seamless App,
/// Auth, Input/Power, Privacy Mode, Clipboard) is directly unit-testable on any OS.
///
/// Invariants: there is one encoder track per active capture target; `tracks` is keyed by
/// increasing `track_id` starting at 1; video and audio timestamps share `session_origin`; and
/// no control message requiring an authenticated session is acted on before authentication.
pub struct HostSessionEngine {
    /// Configuration snapshot captured when the engine is created.
    config: HostConfig,
    /// Signaling session ID bound by `set_session_id`; `0` until a session binds one.
    session_id: u64,
    /// A passwordless host satisfies only this half of authentication at construction.
    password_verified: bool,
    /// Every bound peer must request a supported initial mode, including passwordless peers.
    initial_mode_accepted: bool,
    media: Arc<MediaGate>,
    /// Whether legacy unsalted proofs are accepted while a non-zero `session_id` is bound.
    allow_unsalted_auth: bool,
    /// Consecutive failed `Authenticate` attempts observed in this session.
    session_auth_failures: u32,
    /// Process-wide authentication failure throttle shared across sessions.
    auth_throttle: Arc<Mutex<AuthThrottle>>,
    /// Observed network source of this session used for authentication rate limiting.
    auth_peer_source: AuthPeerSource,
    /// Origin of the shared monotonic presentation clock for video and audio PTS.
    session_origin: Instant,
    /// Whether audio draining is enabled (updated by `ControlMessage::AudioConfig`).
    audio_enabled: bool,
    /// Transitions produced under the engine lock and submitted to the audio lifecycle executor
    /// only after the lock is released.
    pending_audio_transitions: Vec<PendingAudioTransition>,
    /// Optional background lifecycle executor attached by the peer session runtime.
    audio_lifecycle: Option<AudioLifecycle>,
    /// Sequence number of the latest drained audio packet, reported in `MediaSyncClock`.
    last_audio_seq: u32,
    /// Probed host GPU capability profile used for encoder negotiation.
    gpu_profile: GpuCapabilityProfile,
    /// Latest client codec capabilities from `VideoFeedback::ClientCodecCapabilities` or `ClientCodecCapabilitiesV2`.
    client_caps: ClientCodecCaps,
    /// Initial capability negotiation barrier, including the bounded post-legacy V2 grace.
    codec_negotiation: ClientCodecNegotiationState,
    /// Current view mode selected by `Authenticate` or `SwitchViewMode`.
    view_mode: SessionViewMode,
    /// Set when the peer requested unimplemented application capture through `SwitchViewMode`;
    /// while set, no track is selected and audio stays muted until an explicit desktop switch.
    application_capture_rejected: bool,
    /// A reconciled selection may deliberately be empty; legacy `None` keeps the old defaults.
    ///
    /// Set from the applied non-sandbox entries of the newest `DisplayMappingReport`; reset to
    /// `None` when the client switches view mode.
    mapped_display_ids: Option<Vec<u32>>,
    /// One track per active display. Declared before the capture backend so encoders are
    /// dropped first: NVENC must unregister the capture surface before the D3D11 device is released.
    tracks: BTreeMap<u16, TrackState>,
    /// Next session-unique track ID. Starts at 1 and only advances so a removed track ID is
    /// never reused within this session.
    next_track_id: u32,
    /// D3D11 device used to create per-track hardware encoders (`None` = synthetic encoders).
    d3d11_device: Option<*mut c_void>,
    /// Capture backend polled for every track and read off-lock for OS topology polling.
    capture: Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    /// Last differing complete physical observation awaiting a second consistent poll.
    ///
    /// A physical hotplug commits only after two consecutive complete observations agree, so
    /// a single transient omission cannot remove a live display.
    pending_physical_topology: Option<PhysicalTopologyObservation>,
    /// Old physical bindings quarantined on their first changed observation.
    suspended_physical_displays: BTreeSet<u32>,
    /// Virtual outputs removed by reconciliation that must never return through OS enumeration.
    excluded_display_ids: BTreeSet<u32>,
    /// IDs whose creation was initiated by this session, excluding pre-existing IDD outputs.
    owned_virtual_display_ids: BTreeSet<u32>,
    /// Single ordered FIFO for order-sensitive control messages waiting behind an earlier
    /// deferred command. Entries keep global arrival order; `needs_capture` marks IDD/seamless
    /// commands that require the capture guard. The queue is bounded: at most
    /// MAX_DEFERRED_IDD_COMMANDS capture-needing entries, at most
    /// MAX_DEFERRED_AUTHENTICATE_COMMANDS `Authenticate` entries and at most
    /// MAX_DEFERRED_CONTROL_COMMANDS entries in total. Coalescible idempotent messages merge in
    /// place; overflow fails closed instead of growing without bound while capture stays busy.
    deferred_control: VecDeque<DeferredControlMessage>,
    /// Last visible physical polling degradation warning, rate limited to one per five seconds.
    last_physical_degradation_warning: Option<Instant>,
    /// Shared with the media pipeline so shards are recorded without the engine lock.
    retransmit_cache: Arc<Mutex<OutboundShardRetransmitCache>>,
    /// Display topology, IDD virtual monitors, privacy curtains and display-mode restore guard.
    virtual_display: VirtualDisplayController,
    /// Seamless RemoteApp scanner, launcher and window tracker.
    seamless: SeamlessAppController,
    /// Audio capture backend shared with blocking-pool drain and lifecycle operations.
    audio: Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
    /// Latest requested scope, including a request still waiting for the lifecycle executor.
    audio_scope: AudioCaptureScope,
    /// Scope change and its generation deferred so WASAPI COM calls never run under the engine lock.
    pending_audio_scope: Option<(u64, AudioCaptureScope)>,
    /// Remote input injector.
    input: Win32InputInjector,
    /// Host power command handler.
    power: PowerManager,
    /// Win32 clipboard manager (or isolated dry-run memory).
    clipboard: WinClipboardManager,
    /// Most recent clipboard payload written from the remote or polled from the local OS.
    last_clipboard: Option<ClipboardPayload>,
    /// Queued per-track control messages (`ConfigureVideoTrack` fallback announcements and
    /// `RemoveVideoTrack` failures) produced by encoder fallback and failure paths.
    ///
    /// Drained by the session media task and sent on the reliable control FIFO before the
    /// frame encoded with the new configuration is queued for egress.
    pending_track_configs: Vec<ControlMessage>,
}

// SAFETY: the raw D3D11 device pointer is only used to create encoders while the engine lock is held.
unsafe impl Send for HostSessionEngine {}

/// The engine lock pairs a capture (or NACK lookup) with its epoch and cache. Video and
/// control share one sender, but direct audio/cursor sends must also finish before rejection.
struct MediaGate {
    epoch: AtomicU64,
    /// Independent wire generation; changing video tracks must not restart audio.
    audio_epoch: AtomicU64,
    /// Backend generation whose enable/disable transition has completed on the lifecycle
    /// executor. Draining is gated on this matching the current audio generation.
    audio_applied_epoch: AtomicU64,
    direct_sends: tokio::sync::RwLock<()>,
    /// Per-track dependency recovery requested by the egress task after logical-frame loss.
    recovery_tracks: Mutex<BTreeSet<u16>>,
    /// Reason the egress task ended because a critical reliable control message could not be
    /// admitted after its bounded retry budget. Read by the control loop to end the host session.
    egress_termination_reason: Mutex<Option<String>>,
}

impl Default for MediaGate {
    fn default() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            // The capturer constructed with the engine is already generation one.
            audio_epoch: AtomicU64::new(1),
            audio_applied_epoch: AtomicU64::new(1),
            direct_sends: tokio::sync::RwLock::new(()),
            recovery_tracks: Mutex::new(BTreeSet::new()),
            egress_termination_reason: Mutex::new(None),
        }
    }
}

impl MediaGate {
    fn current(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn current_audio_epoch(&self) -> u64 {
        self.audio_epoch.load(Ordering::Acquire)
    }

    fn advance_audio_epoch(&self) -> u64 {
        self.audio_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn audio_applied_epoch(&self) -> u64 {
        self.audio_applied_epoch.load(Ordering::Acquire)
    }

    fn publish_audio_applied_epoch(&self, epoch: u64) {
        self.audio_applied_epoch.fetch_max(epoch, Ordering::AcqRel);
    }

    /// Returns whether the audio backend has finished applying the current audio generation.
    fn audio_is_ready(&self) -> bool {
        self.audio_applied_epoch() == self.current_audio_epoch()
    }

    fn request_recovery(&self, track_id: u16) {
        self.recovery_tracks.lock().insert(track_id);
    }

    fn take_recovery_request(&self, track_id: u16) -> bool {
        self.recovery_tracks.lock().remove(&track_id)
    }

    fn record_egress_termination(&self, reason: String) {
        let mut slot = self.egress_termination_reason.lock();
        if slot.is_none() {
            *slot = Some(reason);
        }
    }

    fn egress_termination_reason(&self) -> Option<String> {
        self.egress_termination_reason.lock().clone()
    }

    async fn send_if_current<T>(&self, epoch: u64, send: impl Future<Output = T>) -> Option<T> {
        if self.current() != epoch {
            return None;
        }
        Some(send.await)
    }

    async fn send_direct<T>(&self, epoch: u64, send: impl Future<Output = T>) -> Option<T> {
        let _sending = self.direct_sends.read().await;
        self.send_if_current(epoch, send).await
    }

    async fn send_audio_direct<T>(
        &self,
        audio_epoch: u64,
        send: impl Future<Output = T>,
    ) -> Option<T> {
        let _sending = self.direct_sends.read().await;
        if self.current_audio_epoch() != audio_epoch {
            return None;
        }
        Some(send.await)
    }

    async fn wait_for_direct_sends(&self) {
        // No engine lock is held across network I/O. Old work waiting for this lock will
        // re-check its epoch after acquiring it, so only already-started sends can delay us.
        drop(self.direct_sends.write().await);
    }
}

/// One audio enable/disable transition handed from the control loop to the background audio
/// lifecycle executor.
#[derive(Debug, Clone, Copy)]
struct PendingAudioTransition {
    epoch: u64,
    enabled: bool,
}

/// Request serialized by the background audio lifecycle executor.
enum AudioLifecycleRequest {
    /// Apply one generation transition after fencing already-started direct sends.
    SetEnabled {
        epoch: u64,
        enabled: bool,
        audio: Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
    },
    /// Reconfigure the capture source (for example seamless process-isolated audio).
    ReconfigureScope {
        epoch: u64,
        scope: AudioCaptureScope,
        audio: Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
    },
    /// Completes when every earlier request has finished (used by tests and synchronous helpers).
    #[cfg(test)]
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Background serial executor for slow audio backend lifecycle calls.
///
/// The control loop only advances the audio generation and publishes the enabled flag; it never
/// awaits WASAPI calls. Transitions preserve submission order and fence already-started sends
/// before touching the backend, while the applied-generation marker keeps draining closed until
/// the backend has fully applied the current generation.
#[derive(Clone)]
struct AudioLifecycle {
    tx: tokio::sync::mpsc::UnboundedSender<AudioLifecycleRequest>,
    task: Arc<tokio::task::JoinHandle<()>>,
}

impl AudioLifecycle {
    fn spawn(media: Arc<MediaGate>) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AudioLifecycleRequest>();
        let task = tokio::spawn(async move {
            loop {
                let Some(first) = rx.recv().await else {
                    break;
                };
                let mut batch = vec![first];
                while let Ok(next) = rx.try_recv() {
                    batch.push(next);
                }
                // Adjacent scope updates only care about the newest requested scope; never merge
                // or reorder enable transitions because mute/resume ordering is observable.
                let mut requests: Vec<AudioLifecycleRequest> = Vec::with_capacity(batch.len());
                for request in batch {
                    match request {
                        AudioLifecycleRequest::ReconfigureScope { epoch, scope, audio } => {
                            if let Some(AudioLifecycleRequest::ReconfigureScope {
                                epoch: previous_epoch,
                                scope: previous,
                                ..
                            }) = requests.last_mut()
                            {
                                *previous_epoch = epoch;
                                *previous = scope;
                            } else {
                                requests.push(AudioLifecycleRequest::ReconfigureScope {
                                    epoch,
                                    scope,
                                    audio,
                                });
                            }
                        }
                        other => requests.push(other),
                    }
                }
                for request in requests {
                    match request {
                        AudioLifecycleRequest::SetEnabled {
                            epoch,
                            enabled,
                            audio,
                        } => {
                            // Wait for sends that already started in the previous generation.
                            // New-generation sends are blocked by the applied-epoch gate until
                            // the backend operation below finishes.
                            media.wait_for_direct_sends().await;
                            match tokio::task::spawn_blocking(move || {
                                audio.lock().set_enabled(enabled)
                            })
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    warn!(enabled, "audio lifecycle set_enabled failed: {err}");
                                }
                                Err(err) => {
                                    warn!(enabled, "audio lifecycle task failed: {err}");
                                }
                            }
                            media.publish_audio_applied_epoch(epoch);
                        }
                        AudioLifecycleRequest::ReconfigureScope { epoch, scope, audio } => {
                            media.wait_for_direct_sends().await;
                            match tokio::task::spawn_blocking(move || {
                                audio.lock().reconfigure_scope(scope)
                            })
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(err)) => {
                                    warn!(?scope, "audio lifecycle scope reconfiguration failed: {err}");
                                }
                                Err(err) => {
                                    warn!(?scope, "audio lifecycle scope task failed: {err}");
                                }
                            }
                            media.publish_audio_applied_epoch(epoch);
                        }
                        #[cfg(test)]
                        AudioLifecycleRequest::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            }
        });
        Self {
            tx,
            task: Arc::new(task),
        }
    }

    fn request_transition(
        &self,
        epoch: u64,
        enabled: bool,
        audio: Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
    ) {
        let _ = self.tx.send(AudioLifecycleRequest::SetEnabled {
            epoch,
            enabled,
            audio,
        });
    }

    fn request_scope(
        &self,
        epoch: u64,
        scope: AudioCaptureScope,
        audio: Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
    ) {
        let _ = self.tx.send(AudioLifecycleRequest::ReconfigureScope {
            epoch, scope, audio,
        });
    }

    #[cfg(test)]
    fn flush_future(&self) -> impl Future<Output = ()> + Send + 'static {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let _ = self.tx.send(AudioLifecycleRequest::Flush(done_tx));
        async move {
            let _ = done_rx.await;
        }
    }

    fn abort(&self) {
        self.task.abort();
    }
}

/// Returns the terminal reason when a track encoder configuration would stream H.264 4:2:0
/// to a client that declared it cannot decode H.264 4:2:0 (`allow_h264_fallback == false`).
fn undecodable_h264_420_reason(track_id: u16, cfg: &NvencSessionConfig) -> Option<String> {
    if !cfg.allow_h264_fallback
        && cfg.codec == VideoCodec::H264
        && cfg.chroma == ChromaFormat::Yuv420
    {
        Some(format!(
            "video track {track_id} would stream H.264 4:2:0 but the client declared it cannot decode H.264 4:2:0"
        ))
    } else {
        None
    }
}

/// Maximum wait for the first legacy or V2 codec-capability message after authentication.
/// Two seconds covers the AuthResult round trip and scheduling delays while bounding the time
/// before an extremely old or abnormal client falls back to the legacy H.264 4:2:0 defaults.
const CAPS_WAIT: Duration = Duration::from_secs(2);

/// Bounded wait for V2 after legacy capabilities. Existing clients may send legacy first even
/// when they cannot decode H.264 4:2:0, so legacy feedback alone must never release media.
const CAPS_V2_GRACE: Duration = Duration::from_millis(500);

/// Interval between OS physical display-topology polls during an authenticated session.
///
/// 500 ms reports hotplug promptly at two low-cost enumerations per second, slower than the
/// 200 ms privacy poll and capture frame cadence so transient OS enumeration is not amplified.
/// A physical change is committed only after two consecutive complete polls agree.
const PHYSICAL_TOPOLOGY_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum time the control loop waits for one off-lock OS topology refresh.
///
/// A stalled enumeration is treated as a failed poll so privacy and inbound control traffic
/// keep flowing; an in-flight guard prevents timed-out blocking tasks from piling up.
const PHYSICAL_TOPOLOGY_POLL_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum time the control path waits for one off-lock IDD topology refresh attempt.
///
/// A hung driver or COM deadlock is treated as one failed refresh attempt; the bounded retry
/// budget and ownership-failure path still run, so applied commands are never lost or replayed.
/// Residual risk: an abandoned timed-out refresh task may keep holding the capture guard for as
/// long as the driver call blocks, stalling video while the control loop stays alive. This is
/// the same class of residual as a timed-out physical enumeration holding its in-flight guard;
/// the capture lock architecture is intentionally unchanged in this round.
///
/// Documented retry budget for one IDD command: 5 * 400 ms attempt timeouts + 4 * 50 ms retry
/// sleeps + 49 * 5 ms validation-lock sleeps = 2.445 s.
///
/// This is not a hard wall-clock ceiling for the whole command: the final topology read-back and
/// per-target capture binding confirmations are not wrapped in `timeout`, so a blocking driver
/// call there can push actual elapsed time past this value.
const IDD_REFRESH_ATTEMPT_TIMEOUT: Duration = Duration::from_millis(400);
/// Maximum off-lock OS topology refresh attempts for one IDD command.
const IDD_REFRESH_MAX_ATTEMPTS: u32 = 5;
/// Delay between failed IDD topology refresh attempts.
const IDD_REFRESH_RETRY_SLEEP: Duration = Duration::from_millis(50);
/// Maximum non-blocking capture-lock validation attempts for one refreshed IDD topology.
const IDD_VALIDATION_MAX_ATTEMPTS: u32 = 50;
/// Delay between non-blocking capture-lock validation attempts.
const IDD_VALIDATION_RETRY_SLEEP: Duration = Duration::from_millis(5);
/// Documented retry budget (attempt timeouts, retry sleeps and validation-lock waits) for one IDD
/// command; keep in sync with the comment above. Final read-back and binding confirmation are not
/// included.
#[cfg(test)]
const IDD_REFRESH_WORST_CASE: Duration = Duration::from_millis(2445);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientCodecNegotiationState {
    /// No bound peer has authenticated; constructor-time encoder validation is still permitted.
    Inactive,
    /// Authenticated, but neither capability variant has arrived.
    WaitingForCapabilities { deadline: Instant },
    /// Legacy capabilities are recorded; V2 must arrive before this one-shot bounded grace expires.
    WaitingForV2 { deadline: Instant },
    /// Initial negotiation settled; later capability messages use normal renegotiation.
    Ready,
}

fn host_advertises_client_codec_caps_v2() -> bool {
    prismadesk_proto::host_supports_client_codec_caps_v2(&prismadesk_proto::with_host_capabilities(
        "", true,
    ))
}

/// Returns the terminal reason when an explicit controller-supplied `ConfigureVideoTrack`
/// configuration falls outside the intersection of client-declared decoder capabilities and
/// host encoder capabilities.
///
/// Returns an explicit rejection when an explicit HEVC configuration needs host HEVC 4:2:0
/// encode support (Dual-NV12 or single-stream 4:2:0) that the NVENC driver did not confirm.
///
/// `supports_hevc_420` is a driver-confirmed capability bit and is never inferred from the
/// adapter name, so a host without it must reject the configuration instead of rebuilding its
/// encoder. Native HEVC 4:4:4 is governed by the separate `supports_hevc_444` checks.
fn hevc_420_host_capability_rejection_reason(
    track_id: u16,
    track: &VideoTrackConfig,
    host_gpu: &GpuCapabilityProfile,
) -> Option<String> {
    if track.codec != VideoCodec::Hevc || host_gpu.supports_hevc_420 {
        return None;
    }
    let chroma_name = match track.chroma {
        ChromaFormat::Yuv444DualNv12 => "Dual-NV12",
        ChromaFormat::Yuv420 => "4:2:0",
        _ => return None,
    };
    Some(format!(
        "video track {track_id} explicit configuration requests HEVC {chroma_name} but the host GPU does not support HEVC 4:2:0 encoding"
    ))
}

/// The check mirrors `NvencSessionConfig::negotiate` for codec, chroma, the Dual-NV12
/// reconstruction shader and bit depth. Legacy clients that only sent
/// `ClientCodecCapabilities` keep the historical compatibility rules (H.264 4:2:0 and H.264
/// Dual-NV12).
fn explicit_video_track_config_rejection_reason(
    track_id: u16,
    track: &VideoTrackConfig,
    host_gpu: &GpuCapabilityProfile,
    client: &ClientCodecCaps,
) -> Option<String> {
    let codec_name = match track.codec {
        VideoCodec::Hevc => "HEVC",
        VideoCodec::Av1 => "AV1",
        VideoCodec::H264 => "H.264",
    };
    let chroma_name = match track.chroma {
        ChromaFormat::Yuv444Native => "native 4:4:4",
        ChromaFormat::Yuv444DualNv12 => "Dual-NV12",
        ChromaFormat::Yuv420 => "4:2:0",
        ChromaFormat::LosslessDirtyTile => "LosslessDirtyTile",
    };
    if track.bit_depth == ColorBitDepth::Bit10Hdr {
        if track.chroma != ChromaFormat::Yuv444Native {
            return Some(format!(
                "video track {track_id} explicit configuration requests 10-bit HDR with {chroma_name}; 10-bit HDR requires native 4:4:4"
            ));
        }
        if !host_gpu.supports_10bit_hdr || !client.supports_hdr10 {
            return Some(format!(
                "video track {track_id} explicit configuration requests 10-bit HDR but the capability intersection lacks 10-bit HDR (host supports_10bit_hdr={}, client supports_hdr10={})",
                host_gpu.supports_10bit_hdr, client.supports_hdr10
            ));
        }
    }
    match track.chroma {
        ChromaFormat::Yuv444Native => match track.codec {
            VideoCodec::Hevc => {
                if !client.supports_hevc_444_hw {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests HEVC native 4:4:4 but the client did not declare HEVC 4:4:4 hardware decode"
                    ));
                }
                let host_supports_codec =
                    if track.quality_mode == EncodeQualityMode::HardwareLossless {
                        host_gpu.supports_hevc_lossless && host_gpu.supports_hevc_444
                    } else {
                        host_gpu.supports_hevc_444
                    };
                if !host_supports_codec {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests HEVC native 4:4:4 but the host GPU does not support that encode profile"
                    ));
                }
            }
            VideoCodec::Av1 => {
                if !client.supports_av1_444_hw {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests AV1 native 4:4:4 but the client did not declare AV1 4:4:4 hardware decode"
                    ));
                }
                if !host_gpu.supports_av1_444 {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests AV1 native 4:4:4 but the host GPU does not support AV1 4:4:4 encoding"
                    ));
                }
            }
            VideoCodec::H264 => {
                return Some(format!(
                    "video track {track_id} explicit configuration requests H.264 native 4:4:4, which is not a supported native 4:4:4 encode path"
                ));
            }
        },
        ChromaFormat::Yuv444DualNv12 => {
            if !client.supports_dual_nv12_shader {
                return Some(format!(
                    "video track {track_id} explicit configuration requests {codec_name} Dual-NV12 but the client did not declare the dual-NV12 reconstruction shader"
                ));
            }
            match track.codec {
                VideoCodec::H264 => {
                    let client_allows = client.supports_420.map_or(true, |caps| caps.h264);
                    if !client_allows {
                        return Some(format!(
                            "video track {track_id} explicit configuration requests H.264 Dual-NV12 but the client declared it cannot decode H.264 4:2:0"
                        ));
                    }
                }
                VideoCodec::Hevc => {
                    if !host_gpu.supports_hevc_420 {
                        return Some(format!(
                            "video track {track_id} explicit configuration requests HEVC Dual-NV12 but the host GPU does not support HEVC 4:2:0 encoding"
                        ));
                    }
                    let client_allows = client.supports_420.is_some_and(|caps| caps.hevc);
                    if !client_allows {
                        return Some(format!(
                            "video track {track_id} explicit configuration requests HEVC Dual-NV12 but the client did not declare HEVC 4:2:0 decode capability"
                        ));
                    }
                }
                VideoCodec::Av1 => {
                    if !host_gpu.supports_av1_420 {
                        return Some(format!(
                            "video track {track_id} explicit configuration requests AV1 Dual-NV12 but the host GPU does not support AV1 4:2:0 encoding"
                        ));
                    }
                    let client_allows = client.supports_420.is_some_and(|caps| caps.av1);
                    if !client_allows {
                        return Some(format!(
                            "video track {track_id} explicit configuration requests AV1 Dual-NV12 but the client did not declare AV1 4:2:0 decode capability"
                        ));
                    }
                }
            }
        }
        ChromaFormat::Yuv420 => match track.codec {
            VideoCodec::H264 => {
                let client_allows = client.supports_420.map_or(true, |caps| caps.h264);
                if !client_allows {
                    return Some(format!(
                        "video track {track_id} would stream H.264 4:2:0 but the client declared it cannot decode H.264 4:2:0"
                    ));
                }
            }
            VideoCodec::Hevc => {
                if !host_gpu.supports_hevc_420 {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests HEVC 4:2:0 but the host GPU does not support HEVC 4:2:0 encoding"
                    ));
                }
                let client_allows = match client.supports_420 {
                    Some(caps) => caps.hevc,
                    None => client.supports_hevc_444_hw,
                };
                if !client_allows {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests HEVC 4:2:0 but the client did not declare HEVC 4:2:0 decode capability"
                    ));
                }
            }
            VideoCodec::Av1 => {
                if !host_gpu.supports_av1_420 {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests AV1 4:2:0 but the host GPU does not support AV1 4:2:0 encoding"
                    ));
                }
                let client_allows = match client.supports_420 {
                    Some(caps) => caps.av1,
                    None => client.supports_av1_444_hw,
                };
                if !client_allows {
                    return Some(format!(
                        "video track {track_id} explicit configuration requests AV1 4:2:0 but the client did not declare AV1 4:2:0 decode capability"
                    ));
                }
            }
        },
        ChromaFormat::LosslessDirtyTile => {
            return Some(format!(
                "video track {track_id} explicit configuration requests LosslessDirtyTile chroma, which is not part of the negotiated capability intersection"
            ));
        }
    }
    None
}

/// Marks excluded mapping outputs as failed so a ghost never reaches the client as applied.
fn sanitize_display_mapping_report(
    report: &mut DisplayMappingReport,
    excluded_display_ids: &BTreeSet<u32>,
) {
    for entry in &mut report.entries {
        let excluded = entry.applied.as_ref().is_some_and(|display| {
            excluded_display_ids.contains(&display.display_id)
        });
        if excluded {
            entry.applied = None;
            entry.status = DisplayMappingStatus::Failed;
            entry.detail.push_str("; excluded removed host output");
        }
    }
}

/// Positive controller/OS evidence for IDD ownership transitions after one command.
///
/// `virtual_display.topology()` is the advertised, capture-validated view and is never enough
/// by itself to prove controller removal. An owned output is tombstoned only on positive
/// evidence:
/// 1. the command explicitly requested `RemoveMonitor` for it, the controller reports the
///    output absent and the controller released session ownership (a confirmed remove rather
///    than an unconfirmed `RemovalPending` transition);
/// 2. the command created it and it disappeared from the controller topology during
///    revalidation (reclaimed by `remove_unusable_created_display`);
/// 3. it was present in the controller topology before the command (or remained session-owned
///    while hidden from the advertised validated view) and is absent from both the controller
///    topology after the command and a complete (`complete == true`) OS snapshot.
///
/// Every other disappearance from the validated view (temporary capture binding failure,
/// incomplete OS snapshot, failed refresh) keeps ownership and only withholds the output from
/// advertising; it may be bound and advertised again later.
#[derive(Clone, Default)]
struct IddRemovalEvidence {
    /// Controller virtual IDs after the command and revalidation, snapshotted before the
    /// advertised validated view replaces controller state.
    controller_virtual_ids_after: BTreeSet<u32>,
    /// Session-owned controller IDs after the command and revalidation. Evidence 1 requires the
    /// controller to have released ownership (confirmed remove); an unconfirmed remove keeps the
    /// ID as `RemovalPending` and must not tombstone immediately.
    controller_owned_ids_after: BTreeSet<u32>,
    /// Display IDs present in a complete OS observation snapshot (`complete == true`);
    /// `None` when the snapshot was incomplete, failed or not taken.
    complete_observed_display_ids: Option<BTreeSet<u32>>,
}

/// One deferred order-sensitive control message paired with its observed peer source.
#[derive(Clone)]
struct DeferredControlMessage {
    message: ControlMessage,
    auth_peer_source: AuthPeerSource,
    /// Whether executing this message needs the capture guard (`VirtualDisplay` or
    /// `SeamlessCommand`). The drain only advances a capture-needing head while capture is free.
    needs_capture: bool,
}

/// Coalescing key for deferred idempotent control messages.
///
/// Messages sharing a key supersede each other before they can run, so the queue keeps only the
/// newest content and source at the position of the first queued occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeferredControlKey {
    VideoTrack(u16),
    AudioConfig,
    SwitchViewMode,
    ClientCodecCapabilities,
    ClientCodecCapabilitiesV2,
}

/// Applies session IDD ownership and ghost-tombstone transitions after one controller command.
///
/// A tombstone requires both session ownership and positive controller/OS removal evidence, so
/// a pre-existing IDD output or an OS-enumerated ghost can never be excluded merely because it
/// is missing from a mapping request or from the capture-filtered validated topology. A
/// controller-confirmed creation of an ID is legitimate reappearance: it records ownership and
/// clears any stale tombstone for that ID.
fn apply_idd_ownership_transitions(
    virtual_ids_before: &BTreeSet<u32>,
    evidence: &IddRemovalEvidence,
    controller_created_ids: &[u32],
    requested_removal: Option<u32>,
    owned_virtual_display_ids: &mut BTreeSet<u32>,
    excluded_display_ids: &mut BTreeSet<u32>,
) {
    for display_id in controller_created_ids {
        owned_virtual_display_ids.insert(*display_id);
        excluded_display_ids.remove(display_id);
    }
    // Evidence 2: a controller-confirmed create reclaimed by revalidation is absent from the
    // controller topology even though it was never present before the command.
    for display_id in controller_created_ids {
        if owned_virtual_display_ids.contains(display_id)
            && !evidence.controller_virtual_ids_after.contains(display_id)
        {
            excluded_display_ids.insert(*display_id);
        }
    }
    // Evidence 1: an explicit RemoveMonitor whose controller command succeeded, released
    // controller ownership and left the output absent from the controller topology. An
    // unconfirmed remove stays `RemovalPending` (still controller-owned) and must not tombstone.
    if let Some(display_id) = requested_removal.filter(|display_id| {
        owned_virtual_display_ids.contains(display_id)
            && !evidence.controller_virtual_ids_after.contains(display_id)
            && !evidence.controller_owned_ids_after.contains(display_id)
    }) {
        excluded_display_ids.insert(display_id);
    }
    // Evidence 3: present in the controller topology before the command (or still session-owned
    // while hidden from the advertised validated view), absent from the controller topology after
    // it, and confirmed absent by a complete OS observation snapshot.
    if let Some(complete_display_ids) = &evidence.complete_observed_display_ids {
        let candidates: BTreeSet<u32> = virtual_ids_before
            .union(&*owned_virtual_display_ids)
            .copied()
            .collect();
        for display_id in &candidates {
            if owned_virtual_display_ids.contains(display_id)
                && !evidence.controller_virtual_ids_after.contains(display_id)
                && !complete_display_ids.contains(display_id)
            {
                excluded_display_ids.insert(*display_id);
            }
        }
    }
}

/// Fields that identify one physical display hotplug state.
///
/// `is_virtual_idd` is not stored here because virtual IDD outputs are filtered out before
/// comparison: they are managed by explicit virtual-display commands, never by hotplug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PhysicalDisplayState {
    display_id: u32,
    width: u32,
    height: u32,
    refresh_hz: u16,
    dpi_scale_percent: u16,
    desktop_x: i32,
    desktop_y: i32,
    is_primary: bool,
}

/// Projects a topology to the physical display set and the fields that constitute hotplug.
///
/// Physical outputs are sorted by display ID so display order changes alone are not hotplug.
/// Virtual IDD outputs, privacy blanking and Seamless sandbox markers are excluded.
fn physical_display_states(topology: &DisplayTopology) -> Vec<PhysicalDisplayState> {
    let mut states: Vec<PhysicalDisplayState> = topology
        .displays
        .iter()
        .filter(|display| !display.is_virtual_idd)
        .map(|display| PhysicalDisplayState {
            display_id: display.display_id,
            width: display.width,
            height: display.height,
            refresh_hz: display.refresh_hz,
            dpi_scale_percent: display.dpi_scale_percent,
            desktop_x: display.desktop_x,
            desktop_y: display.desktop_y,
            is_primary: display.is_primary,
        })
        .collect();
    states.sort_by_key(|state| state.display_id);
    states
}

/// Returns true only when the physical display set, geometry, mode, DPI, position or primary
/// state changed between `previous` and `current`. A display that switches between physical
/// and virtual changes the physical set and therefore counts; virtual-only and privacy-only
/// differences do not.
fn physical_display_topology_changed(
    previous: &DisplayTopology,
    current: &DisplayTopology,
) -> bool {
    physical_display_states(previous) != physical_display_states(current)
}

/// Builds the next advertised topology by updating only physical outputs from `observed`.
///
/// Virtual IDD outputs are copied verbatim from `current` so a physical hotplug can neither
/// remove, rebuild nor rewrite them. OS enumeration cannot report privacy blanking or
/// Seamless sandbox markers, so both are carried over from `current`. Existing physical
/// displays keep their relative order; newly observed physical outputs are appended in
/// display-ID order.
fn merge_physical_topology(
    current: &DisplayTopology,
    observed: &DisplayTopology,
) -> DisplayTopology {
    let observed_physical: BTreeMap<u32, &DisplayDescriptor> = observed
        .displays
        .iter()
        .filter(|display| !display.is_virtual_idd)
        .map(|display| (display.display_id, display))
        .collect();
    let virtual_ids: std::collections::BTreeSet<u32> = current
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .map(|display| display.display_id)
        .collect();
    let mut seen_physical = std::collections::BTreeSet::new();
    let mut displays = Vec::with_capacity(current.displays.len().max(observed_physical.len()));
    for existing in &current.displays {
        if existing.is_virtual_idd {
            // Session-owned and pre-existing IDD outputs stay exactly as commands left them.
            displays.push(existing.clone());
            continue;
        }
        let Some(fresh) = observed_physical.get(&existing.display_id) else {
            continue;
        };
        let mut descriptor = (*fresh).clone();
        descriptor.is_seamless_sandbox = existing.is_seamless_sandbox;
        seen_physical.insert(existing.display_id);
        displays.push(descriptor);
    }
    for (&display_id, fresh) in &observed_physical {
        if seen_physical.contains(&display_id) || virtual_ids.contains(&display_id) {
            continue;
        }
        let mut descriptor = (*fresh).clone();
        descriptor.is_virtual_idd = false;
        descriptor.is_seamless_sandbox = false;
        displays.push(descriptor);
    }
    DisplayTopology {
        displays,
        privacy_blank_screen: current.privacy_blank_screen,
    }
}

/// Runs one physical-topology refresh on the blocking pool without holding the engine lock.
///
/// `in_flight` prevents timed-out blocking calls from stacking up on later ticks. A timeout
/// or join failure becomes a capture error so the engine treats it like any failed poll and
/// keeps the previous topology. The guard clears the flag only when the blocking closure
/// actually finishes, even if this future already timed out and returned.
async fn refresh_physical_topology_off_lock(
    capture: Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    in_flight: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<PhysicalTopologyObservation, CaptureError> {
    if in_flight.swap(true, Ordering::AcqRel) {
        return Err(CaptureError::Platform(
            "a previous physical display topology poll is still running".into(),
        ));
    }
    struct InFlightGuard(Arc<AtomicBool>);
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let guard = InFlightGuard(in_flight);
    let mut task = tokio::task::spawn_blocking(move || {
        let result = capture.lock().observe_physical_display_topology();
        drop(guard);
        result
    });
    match tokio::time::timeout(timeout, &mut task).await {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => Err(CaptureError::Platform(format!(
            "physical display topology poll task failed: {err}"
        ))),
        Err(_) => Err(CaptureError::Platform(format!(
            "physical display topology poll timed out after {} ms",
            timeout.as_millis()
        ))),
    }
}

/// Maximum deferred IDD controller commands kept in the single deferred queue while capture
/// enumeration is busy. Exceeding it fails closed.
const MAX_DEFERRED_IDD_COMMANDS: usize = 8;

/// Maximum deferred `Authenticate` commands kept behind earlier deferred control work.
const MAX_DEFERRED_AUTHENTICATE_COMMANDS: usize = 4;

/// Defensive total cap for the single deferred order-sensitive queue. A burst of non-coalescible
/// traffic that reaches it fails closed instead of growing without bound while capture is busy.
const MAX_DEFERRED_CONTROL_COMMANDS: usize = 1024;

/// Returns whether a control message must stay ordered behind deferred IDD commands.
///
/// These messages either mutate the controller/view state, publish that state back to the
/// client (Authenticate returns AuthResult.topology), commit audio scope changes (AudioConfig
/// follows a view switch's SystemGlobal scope), or renegotiate the track layout
/// (ConfigureVideoTrack and codec capability feedback). VideoFeedback variants that only
/// retransmit or repair the current stream (NACK variants, RequestKeyframe,
/// InvalidateReferenceFrame) deliberately stay immediate: deferring them behind IDD retries
/// would delay recovery and they are epoch/track scoped, so a stale target is harmless.
fn is_order_sensitive_control_message(message: &ControlMessage) -> bool {
    matches!(
        message,
        ControlMessage::Authenticate { .. }
            | ControlMessage::VirtualDisplay(_)
            | ControlMessage::SeamlessCommand(_)
            | ControlMessage::SwitchViewMode(_)
            | ControlMessage::AudioConfig { .. }
            | ControlMessage::ConfigureVideoTrack(_)
            | ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities { .. }
                    | VideoFeedback::ClientCodecCapabilitiesV2 { .. }
            )
    )
}

/// Returns whether an order-sensitive message is an IDD controller command that needs the
/// capture guard. Such entries count against MAX_DEFERRED_IDD_COMMANDS in the single queue.
fn is_idd_control_message(message: &ControlMessage) -> bool {
    matches!(
        message,
        ControlMessage::VirtualDisplay(_) | ControlMessage::SeamlessCommand(_)
    )
}

/// Returns the state-replacement key for coalescible deferred control messages.
///
/// Only messages whose newest instance fully supersedes earlier ones are coalesced: per-track
/// explicit configuration, audio configuration, view mode switches and codec capability
/// feedback. Controller commands, seamless commands and `Authenticate` are never coalesced.
fn deferred_control_coalesce_key(message: &ControlMessage) -> Option<DeferredControlKey> {
    match message {
        ControlMessage::ConfigureVideoTrack(config) => {
            Some(DeferredControlKey::VideoTrack(config.track_id))
        }
        ControlMessage::AudioConfig { .. } => Some(DeferredControlKey::AudioConfig),
        ControlMessage::SwitchViewMode(_) => Some(DeferredControlKey::SwitchViewMode),
        ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilities { .. }) => {
            Some(DeferredControlKey::ClientCodecCapabilities)
        }
        ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilitiesV2 { .. }) => {
            Some(DeferredControlKey::ClientCodecCapabilitiesV2)
        }
        _ => None,
    }
}

/// Virtual IDD outputs present in one controller topology snapshot.
fn idd_virtual_ids(topology: &DisplayTopology) -> BTreeSet<u32> {
    topology
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .map(|display| display.display_id)
        .collect()
}

/// Returns whether a virtual-display command can change IDD outputs and needs an OS refresh.
fn virtual_display_changes_idd_outputs(cmd: &VirtualDisplayCommand) -> bool {
    matches!(
        cmd,
        VirtualDisplayCommand::CreateMonitor { .. }
            | VirtualDisplayCommand::ResizeMonitor { .. }
            | VirtualDisplayCommand::RemoveMonitor { .. }
            | VirtualDisplayCommand::MatchClientDisplays { .. }
            | VirtualDisplayCommand::ReconcileClientDisplays { .. }
    )
}

/// Controller-side IDD identities captured immediately after one command.
#[derive(Clone, Default)]
struct IddControllerIds {
    controller_virtual_ids: BTreeSet<u32>,
    controller_created_ids: Vec<u32>,
    /// Session-owned controller IDs (including hidden and `RemovalPending` outputs).
    controller_owned_ids: BTreeSet<u32>,
}

impl IddControllerIds {
    /// Snapshots IDs currently present in the controller topology, plus IDs the controller
    /// produced during this command, and the controller's session-owned IDs. Only
    /// controller-confirmed creations establish ownership; OS re-enumeration ghosts never enter
    /// this set.
    fn snapshot(
        virtual_display: &VirtualDisplayController,
        virtual_ids_before: &BTreeSet<u32>,
        topology: &DisplayTopology,
        changes_idd_outputs: bool,
    ) -> Self {
        let controller_virtual_ids = idd_virtual_ids(topology);
        let controller_created_ids = if changes_idd_outputs {
            controller_virtual_ids
                .iter()
                .filter(|display_id| !virtual_ids_before.contains(display_id))
                .copied()
                .collect()
        } else {
            Vec::new()
        };
        let controller_owned_ids = virtual_display.session_owned_display_ids();
        Self {
            controller_virtual_ids,
            controller_created_ids,
            controller_owned_ids,
        }
    }
}

/// How an IDD-producing command completes after controller state has been captured.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IddCompletion {
    VirtualDisplay,
    SeamlessSandbox,
}

/// Controller and request context for one IDD-producing command.
#[derive(Clone)]
struct IddCommandContext {
    virtual_ids_before: BTreeSet<u32>,
    changes_idd_outputs: bool,
    requested_removal: Option<u32>,
    requested_resize: Option<u32>,
    reconcile_request: Option<(u64, Vec<prismadesk_proto::ClientMonitorSpec>)>,
    is_privacy_cmd: bool,
    completion: IddCompletion,
}

impl IddCommandContext {
    fn for_virtual_display(cmd: &VirtualDisplayCommand, virtual_ids_before: BTreeSet<u32>) -> Self {
        let reconcile_request = match cmd {
            VirtualDisplayCommand::ReconcileClientDisplays {
                request_id,
                displays,
                ..
            } => Some((*request_id, displays.clone())),
            _ => None,
        };
        let requested_removal = match cmd {
            VirtualDisplayCommand::RemoveMonitor { display_id } => Some(*display_id),
            _ => None,
        };
        let requested_resize = match cmd {
            VirtualDisplayCommand::ResizeMonitor { display_id, .. } => Some(*display_id),
            _ => None,
        };
        let is_privacy_cmd = matches!(
            cmd,
            VirtualDisplayCommand::SetPrivacyMode { .. }
                | VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { .. }
        );
        Self {
            changes_idd_outputs: virtual_display_changes_idd_outputs(cmd),
            virtual_ids_before,
            requested_removal,
            requested_resize,
            reconcile_request,
            is_privacy_cmd,
            completion: IddCompletion::VirtualDisplay,
        }
    }

    fn for_seamless_sandbox(virtual_ids_before: BTreeSet<u32>) -> Self {
        Self {
            virtual_ids_before,
            changes_idd_outputs: true,
            requested_removal: None,
            requested_resize: None,
            reconcile_request: None,
            is_privacy_cmd: false,
            completion: IddCompletion::SeamlessSandbox,
        }
    }
}

/// Result of applying one controller command without touching capture.
struct IddControllerUpdate {
    updated: DisplayTopology,
    controller: IddControllerIds,
}

/// Pending IDD-producing command whose OS refresh and capture validation run off-lock.
struct PendingIddCommand {
    context: IddCommandContext,
    controller: IddControllerIds,
    identities: Vec<IddOsIdentity>,
    provisional: DisplayTopology,
    prelude_actions: Vec<SessionOutboundAction>,
}

/// Outcome of applying one control message while holding a short engine lock.
enum ControlStep {
    Done(Vec<SessionOutboundAction>),
    PendingIdd(PendingIddCommand),
}

/// Successful synchronous OS refresh plus its controller removal evidence.
struct RefreshedIddTopology {
    updated: DisplayTopology,
    evidence: IddRemovalEvidence,
}

/// Why the synchronous IDD refresh/validation path could not commit a topology.
enum IddRefreshError {
    RefreshFailed {
        detail: String,
        evidence: IddRemovalEvidence,
    },
    ValidationFailed {
        error: crate::virtual_display::VirtualDisplayError,
        evidence: IddRemovalEvidence,
    },
}

/// Outcome of applying one IDD-touching virtual-display command synchronously.
struct IddPreparedUpdate {
    /// Final topology after optional OS re-enumeration and capture validation.
    updated: DisplayTopology,
    controller: IddControllerIds,
    evidence: IddRemovalEvidence,
}

/// Why an IDD command could not produce a committed topology.
enum IddPrepareError {
    /// Controller-level command failure before controller state changed.
    Virtual(crate::virtual_display::VirtualDisplayError),
    /// Real OS re-enumeration did not yield a stable topology.
    RefreshFailed {
        detail: String,
        controller: IddControllerIds,
        evidence: IddRemovalEvidence,
    },
    /// Capture target or mapping validation failed after controller state changed.
    ValidationFailed {
        error: crate::virtual_display::VirtualDisplayError,
        controller: IddControllerIds,
        evidence: IddRemovalEvidence,
    },
}

/// Applies one controller command and snapshots the controller IDs it produced.
fn apply_idd_controller_command(
    virtual_display: &mut VirtualDisplayController,
    cmd: VirtualDisplayCommand,
    context: &IddCommandContext,
) -> Result<IddControllerUpdate, crate::virtual_display::VirtualDisplayError> {
    let updated = virtual_display.apply_command(cmd)?;
    let controller = IddControllerIds::snapshot(
        virtual_display,
        &context.virtual_ids_before,
        &updated,
        context.changes_idd_outputs,
    );
    Ok(IddControllerUpdate {
        updated,
        controller,
    })
}

/// One refresh/revalidation pass plus the controller removal evidence captured before the
/// advertised validated view replaces controller state.
struct RefreshedIddUpdate {
    /// Advertised validated topology on success, or the validation error.
    result: Result<DisplayTopology, crate::virtual_display::VirtualDisplayError>,
    /// Positive controller/OS evidence for tombstone transitions.
    evidence: IddRemovalEvidence,
}

/// Copies the non-OS flags that enumeration cannot report from `provisional` into `actual`:
/// privacy blanking and which virtual outputs are Seamless sandbox displays.
fn carry_forward_non_os_display_flags(actual: &mut DisplayTopology, provisional: &DisplayTopology) {
    actual.privacy_blank_screen = provisional.privacy_blank_screen;
    for display in &mut actual.displays {
        if provisional.displays.iter().any(|previous| {
            previous.display_id == display.display_id && previous.is_seamless_sandbox
        }) {
            display.is_seamless_sandbox = true;
        }
    }
}

/// Returns whether two already-normalized snapshots describe the same public OS display
/// generation: identical `DisplayDescriptor` values (display IDs, names, adapter names, virtual
/// flags, geometry, mode and layout).
///
/// Only the public descriptor is compared; it carries no adapter LUID, monitor path, ContainerId
/// or OS target ID. Identity changes confined to those private fields are not detected here; the
/// capture backend's final binding verification detects them against the immutable batch identity
/// snapshot before the validated topology is committed.
fn same_display_generation(left: &DisplayTopology, right: &DisplayTopology) -> bool {
    if left.displays.len() != right.displays.len() {
        return false;
    }
    let mut left_displays: Vec<&DisplayDescriptor> = left.displays.iter().collect();
    let mut right_displays: Vec<&DisplayDescriptor> = right.displays.iter().collect();
    left_displays.sort_by_key(|display| display.display_id);
    right_displays.sort_by_key(|display| display.display_id);
    left_displays == right_displays
}

/// Final same-generation read-back and capture-binding verification barrier run after the batched
/// capture bindings and before any refreshed topology is committed.
///
/// Re-enumerates the OS once and rejects the commit when the snapshot no longer matches the
/// refreshed generation (or when a snapshot that claimed completeness read back incomplete).
/// The public descriptor comparison is an additional generation barrier: it carries no adapter
/// LUID, monitor path, ContainerId or target ID, so it cannot prove that private capture bindings
/// still exist. The authoritative guarantee that every successfully bound target is still bound
/// to the exact identity captured from the immutable batch snapshot comes from the capture
/// backend's one-shot [`FrameCaptureBackend::verify_desktop_display_bindings`] call below.
fn verify_refreshed_idd_capture_generation(
    capture: &mut dyn FrameCaptureBackend,
    provisional: &DisplayTopology,
    actual: &DisplayTopology,
    os_complete: bool,
    identities: &[IddOsIdentity],
    confirmed_binding: &BatchDisplayBinding,
) -> Result<(), crate::virtual_display::VirtualDisplayError> {
    let final_refresh = capture
        .refresh_display_topology_with_idd_identities_complete(identities)
        .map_err(|err| {
            crate::virtual_display::VirtualDisplayError::DriverIo(format!(
                "final IDD topology read-back failed before commit: {err}"
            ))
        })?;
    let mut final_topology = final_refresh.topology;
    carry_forward_non_os_display_flags(&mut final_topology, provisional);
    if !same_display_generation(actual, &final_topology) {
        return Err(crate::virtual_display::VirtualDisplayError::DriverIo(
            "OS display topology changed while validating the refreshed IDD generation".into(),
        ));
    }
    if os_complete && !final_refresh.complete {
        return Err(crate::virtual_display::VirtualDisplayError::DriverIo(
            "final IDD topology read-back was incomplete before commit".into(),
        ));
    }
    capture
        .verify_desktop_display_bindings(confirmed_binding)
        .map_err(|err| crate::virtual_display::VirtualDisplayError::DriverIo(err.to_string()))?;
    Ok(())
}

/// Carries forward non-OS flags and validates capture targets for one refreshed topology.
///
/// The controller topology is snapshotted after revalidation and before
/// `commit_display_topology_with_observed_and_completeness` replaces it with the advertised
/// validated view; that snapshot is controller removal evidence, while the capture-filtered
/// validated view is only used for advertising, tracks and reports. A validated view is committed
/// only after the same-generation read-back and binding confirmation succeed, and the committed
/// controller topology is returned so input mapping, tracks and broadcasts can never diverge
/// from it. The commit receives `os_complete`, so an incomplete OS snapshot never releases
/// `RemovalPending` ownership, driver identities or pending cleanup on unproven absence.
fn complete_refreshed_idd_update(
    virtual_display: &mut VirtualDisplayController,
    capture: &mut dyn FrameCaptureBackend,
    provisional: &DisplayTopology,
    mut actual: DisplayTopology,
    os_complete: bool,
    identities: &[IddOsIdentity],
) -> RefreshedIddUpdate {
    carry_forward_non_os_display_flags(&mut actual, provisional);
    let complete_observed_display_ids = os_complete.then(|| {
        actual
            .displays
            .iter()
            .map(|display| display.display_id)
            .collect::<BTreeSet<u32>>()
    });
    // Freeze the actual targets from the same assignment revalidation will use, bind them from
    // one immutable identity snapshot, then reuse the batch results while revalidating the report.
    let targets = virtual_display.pending_capture_validation_display_ids(&actual);
    let batch_binding = capture.bind_desktop_displays_batch(&targets);
    let mut capture_confirmed_ids = BTreeSet::new();
    let validation = virtual_display
        .try_revalidate_pending_display_mapping_with_capture(&actual, |display_id| {
            let result = batch_binding.result_for(display_id);
            if result.is_ok() {
                capture_confirmed_ids.insert(display_id);
            }
            result
        });
    // Snapshot the controller topology after revalidation (reclaimed created outputs are
    // already gone) and before the commit overwrites it with the advertised validated view.
    let controller_virtual_ids_after = idd_virtual_ids(virtual_display.topology());
    let controller_owned_ids_after = virtual_display.session_owned_display_ids();
    let mut evidence = IddRemovalEvidence {
        controller_virtual_ids_after,
        controller_owned_ids_after,
        complete_observed_display_ids,
    };
    let result = match validation {
        Ok(validated) => {
            let confirmed_binding = batch_binding.confirmed_subset(&capture_confirmed_ids);
            match verify_refreshed_idd_capture_generation(
                capture,
                provisional,
                &actual,
                os_complete,
                identities,
                &confirmed_binding,
            ) {
            Ok(()) => {
                virtual_display.commit_display_topology_with_observed_and_completeness(
                    &actual,
                    validated.clone(),
                    os_complete,
                );
                Ok(virtual_display.topology().clone())
            }
                Err(error) => {
                    // A stale generation or lost binding is not removal evidence.
                    evidence.complete_observed_display_ids = None;
                    Err(error)
                }
            }
        }
        Err(error) => Err(error),
    };
    RefreshedIddUpdate { result, evidence }
}

/// Synchronously refreshes the OS topology and validates capture targets, used by direct engine
/// API calls and tests. Production control traffic uses the asynchronous off-lock path instead.
fn refresh_provisional_idd_topology(
    virtual_display: &mut VirtualDisplayController,
    capture: &mut dyn FrameCaptureBackend,
    provisional: DisplayTopology,
    identities: &[IddOsIdentity],
) -> Result<RefreshedIddTopology, IddRefreshError> {
    let mut refreshed = None;
    let mut last_error = String::new();
    // IDD arrival and mode changes are asynchronous in the OS: retry briefly until the
    // topology stabilizes, within the same bounded retry budget as the asynchronous path.
    for attempt in 0..IDD_REFRESH_MAX_ATTEMPTS {
        match capture.refresh_display_topology_with_idd_identities_complete(identities) {
            Ok(refresh) => {
                let actual = refresh.topology;
                let outputs_present = virtual_display
                    .pending_display_mapping_outputs_present(&actual)
                    && virtual_display.idd_output_ids_match_actual(&actual);
                refreshed = Some((actual, refresh.complete));
                if outputs_present {
                    break;
                }
                // Keep the latest real snapshot and retry until every applied output appears, so
                // only missing screens degrade.
                last_error =
                    "one or more requested outputs have not appeared in the OS topology".to_string();
                if attempt + 1 < IDD_REFRESH_MAX_ATTEMPTS {
                    std::thread::sleep(IDD_REFRESH_RETRY_SLEEP);
                }
            }
            Err(err) => {
                // Only a snapshot from the final successful enumeration may be committed: a
                // later failure clears any earlier result so the command takes the refresh
                // failure path instead of committing a stale generation.
                refreshed = None;
                last_error = err.to_string();
                if attempt + 1 < IDD_REFRESH_MAX_ATTEMPTS {
                    std::thread::sleep(IDD_REFRESH_RETRY_SLEEP);
                }
            }
        }
    }
    let Some((actual, os_complete)) = refreshed else {
        let _ = virtual_display.take_display_mapping_report();
        // Any IDD command entering a failure finish first attempts one no-output
        // revalidation/reclaim, including reconciliation requests. Unreported created outputs
        // are reclaimed immediately; reconciliation-created outputs stay in the controller
        // topology, remain owned and are never tombstoned without positive removal evidence.
        let revalidation = virtual_display
            .try_revalidate_pending_display_mapping_with_capture(
                &DisplayTopology {
                    displays: Vec::new(),
                    privacy_blank_screen: false,
                },
                |_| Ok(()),
            );
        let evidence = IddRemovalEvidence {
            controller_virtual_ids_after: idd_virtual_ids(virtual_display.topology()),
            controller_owned_ids_after: virtual_display.session_owned_display_ids(),
            complete_observed_display_ids: None,
        };
        return match revalidation {
            Ok(_) => Err(IddRefreshError::RefreshFailed {
                detail: last_error,
                evidence,
            }),
            Err(error) => Err(IddRefreshError::ValidationFailed { error, evidence }),
        };
    };
    let refreshed = complete_refreshed_idd_update(
        virtual_display,
        capture,
        &provisional,
        actual,
        os_complete,
        identities,
    );
    match refreshed.result {
        Ok(updated) => Ok(RefreshedIddTopology {
            updated,
            evidence: refreshed.evidence,
        }),
        Err(error) => Err(IddRefreshError::ValidationFailed {
            error,
            evidence: refreshed.evidence,
        }),
    }
}

/// Applies one virtual-display command and, when a real capture guard is supplied, performs the
/// OS topology re-read and target reconfiguration through that same non-blocking guard.
///
/// Only the controller and capture backend are borrowed so the guard can be released before the
/// caller mutates engine tracks, privacy state or mapping ownership.
fn prepare_idd_update(
    virtual_display: &mut VirtualDisplayController,
    mut capture: Option<&mut dyn FrameCaptureBackend>,
    cmd: VirtualDisplayCommand,
    context: &IddCommandContext,
) -> Result<IddPreparedUpdate, IddPrepareError> {
    let update = apply_idd_controller_command(virtual_display, cmd, context)
        .map_err(IddPrepareError::Virtual)?;
    // A real capture backend must re-read the OS topology after IDD changes; the synthetic
    // backend has no OS outputs to refresh and keeps the descriptors from apply_command.
    if let Some(capture) = capture.as_deref_mut() {
        let identities = virtual_display.idd_os_identity_snapshot();
        let refreshed = match refresh_provisional_idd_topology(
            virtual_display,
            capture,
            update.updated,
            &identities,
        ) {
            Ok(refreshed) => refreshed,
            Err(IddRefreshError::RefreshFailed { detail, evidence }) => {
                return Err(IddPrepareError::RefreshFailed {
                    detail,
                    controller: update.controller,
                    evidence,
                });
            }
            Err(IddRefreshError::ValidationFailed { error, evidence }) => {
                return Err(IddPrepareError::ValidationFailed {
                    error,
                    controller: update.controller,
                    evidence,
                });
            }
        };
        Ok(IddPreparedUpdate {
            updated: refreshed.updated,
            controller: update.controller,
            evidence: refreshed.evidence,
        })
    } else {
        // Synthetic/no-capture path: controller topology from apply_command is the only
        // topology evidence; no OS observation was taken.
        let evidence = IddRemovalEvidence {
            controller_virtual_ids_after: update.controller.controller_virtual_ids.clone(),
            controller_owned_ids_after: update.controller.controller_owned_ids.clone(),
            complete_observed_display_ids: None,
        };
        Ok(IddPreparedUpdate {
            updated: update.updated,
            controller: update.controller,
            evidence,
        })
    }
}

/// Runs one asynchronous OS topology refresh with the controller identity hints on the blocking
/// pool, taking only the capture lock and never the engine lock.
async fn refresh_idd_topology_attempt_off_lock(
    capture_handle: &Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    identities: &[IddOsIdentity],
) -> Result<PhysicalTopologyRefresh, CaptureError> {
    let capture_handle = Arc::clone(capture_handle);
    let identities = identities.to_vec();
    match tokio::task::spawn_blocking(move || {
        let mut capture = capture_handle.try_lock().ok_or_else(|| {
            CaptureError::Platform("capture is busy during IDD topology refresh".into())
        })?;
        capture.refresh_display_topology_with_idd_identities_complete(&identities)
    })
    .await
    {
        Ok(result) => result,
        Err(err) => Err(CaptureError::Platform(format!(
            "IDD topology refresh task failed: {err}"
        ))),
    }
}

/// Completes a pending IDD command off-lock: retries OS refresh with asynchronous sleeps, then
/// briefly locks the engine (and non-blocking capture guard) to validate and commit state.
async fn finish_pending_idd_command_off_lock(
    engine: &Arc<Mutex<HostSessionEngine>>,
    capture_handle: &Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    pending: PendingIddCommand,
) -> Result<Vec<SessionOutboundAction>, HostError> {
    let PendingIddCommand {
        context,
        controller,
        identities,
        provisional,
        prelude_actions,
    } = pending;
    let mut prelude_actions = Some(prelude_actions);
    let mut refreshed: Option<(DisplayTopology, bool)> = None;
    let mut last_error = String::new();
    for attempt in 0..IDD_REFRESH_MAX_ATTEMPTS {
        // Bound one refresh attempt only. The command context and controller state stay owned by
        // this task, so a timeout is just one failed attempt and the existing retry/failure
        // path below still completes cleanup exactly once.
        let refresh_result = tokio::time::timeout(
            IDD_REFRESH_ATTEMPT_TIMEOUT,
            refresh_idd_topology_attempt_off_lock(capture_handle, &identities),
        )
        .await;
        match refresh_result {
            Ok(Ok(refresh)) => {
                let actual = refresh.topology;
                let os_complete = refresh.complete;
                let outputs_present = {
                    let guard = engine.lock();
                    guard
                        .virtual_display
                        .pending_display_mapping_outputs_present(&actual)
                        && guard.virtual_display.idd_output_ids_match_actual(&actual)
                };
                refreshed = Some((actual, os_complete));
                if outputs_present {
                    break;
                }
                last_error =
                    "one or more requested outputs have not appeared in the OS topology".to_string();
                if attempt + 1 < IDD_REFRESH_MAX_ATTEMPTS {
                    tokio::time::sleep(IDD_REFRESH_RETRY_SLEEP).await;
                }
            }
            Ok(Err(err)) => {
                // Only the snapshot from the final successful enumeration may be committed: a
                // later failure clears any earlier result so no stale snapshot is committed.
                refreshed = None;
                last_error = err.to_string();
                if attempt + 1 < IDD_REFRESH_MAX_ATTEMPTS {
                    tokio::time::sleep(IDD_REFRESH_RETRY_SLEEP).await;
                }
            }
            Err(_) => {
                refreshed = None;
                last_error = format!(
                    "IDD topology refresh attempt timed out after {} ms",
                    IDD_REFRESH_ATTEMPT_TIMEOUT.as_millis()
                );
                if attempt + 1 < IDD_REFRESH_MAX_ATTEMPTS {
                    tokio::time::sleep(IDD_REFRESH_RETRY_SLEEP).await;
                }
            }
        }
    }
    let Some((actual, os_complete)) = refreshed else {
        let finish = {
            let mut guard = engine.lock();
            // Capture is not held by this task when the refresh phase fails; still run one
            // empty-topology revalidation/reclaim for every command (including reconciliation)
            // so unreported created outputs are reclaimed while owned outputs stay tombstone-free.
            guard.finish_idd_failure_without_outputs(&context, &controller, last_error, true)
        };
        let mut actions = prelude_actions.take().unwrap_or_default();
        actions.append(&mut finish?);
        engine
            .lock()
            .sanitize_seamless_sandbox_launch_actions(&mut actions, false);
        return Ok(actions);
    };
    finish_pending_idd_refreshed_off_lock(
        engine,
        &context,
        &controller,
        &provisional,
        actual,
        os_complete,
        &identities,
        prelude_actions.take().unwrap_or_default(),
    )
    .await
}

/// Validates and commits one refreshed IDD topology off-lock, retrying briefly while capture is
/// busy. When capture stays busy for the whole validation budget, revalidation is skipped and no
/// removal evidence is fabricated: unverified outputs keep ownership in the controller topology
/// (the advertised track view is withheld and launch events drop the sandbox ID) and later track
/// failures are isolated by the media failure budget rather than permanently tombstoning an output.
async fn finish_pending_idd_refreshed_off_lock(
    engine: &Arc<Mutex<HostSessionEngine>>,
    context: &IddCommandContext,
    controller: &IddControllerIds,
    provisional: &DisplayTopology,
    actual: DisplayTopology,
    os_complete: bool,
    identities: &[IddOsIdentity],
    prelude_actions: Vec<SessionOutboundAction>,
) -> Result<Vec<SessionOutboundAction>, HostError> {
    let mut prelude_actions = Some(prelude_actions);
    for attempt in 0..IDD_VALIDATION_MAX_ATTEMPTS {
        let finish = {
            let mut guard = engine.lock();
            let completion = {
                let HostSessionEngine {
                    capture,
                    virtual_display,
                    ..
                } = &mut *guard;
                capture.try_lock().map(|mut capture_guard| {
                    complete_refreshed_idd_update(
                        virtual_display,
                        &mut **capture_guard,
                        provisional,
                        actual.clone(),
                        os_complete,
                        identities,
                    )
                })
            };
            match completion {
                Some(RefreshedIddUpdate {
                    result: Ok(validated),
                    evidence,
                }) => Some((
                    Ok(guard.finish_idd_success(context, controller, &evidence, validated)),
                    true,
                )),
                Some(RefreshedIddUpdate {
                    result: Err(error),
                    evidence,
                }) => Some((
                    guard.finish_idd_validation_failure(context, controller, &evidence, error),
                    false,
                )),
                None => None,
            }
        };
        if let Some((result, sandbox_creation_confirmed)) = finish {
            let mut actions = prelude_actions
                .take()
                .expect("prelude actions stay available until completion");
            let mut result = result?;
            engine.lock().sanitize_seamless_sandbox_launch_actions(
                &mut actions,
                sandbox_creation_confirmed,
            );
            actions.append(&mut result);
            return Ok(actions);
        }
        if attempt + 1 < IDD_VALIDATION_MAX_ATTEMPTS {
            tokio::time::sleep(IDD_VALIDATION_RETRY_SLEEP).await;
        }
    }
    let mut actions = prelude_actions.take().unwrap_or_default();
    let finish = {
        let mut guard = engine.lock();
        // Path A (validation busy): the capture guard stayed busy through the whole validation
        // budget. Treat capture uniformly as unavailable instead of sampling `try_lock` one
        // last time: the last sample would race with a capture user resuming at the budget edge
        // and decide between "keep the output and stay alive" and "reclaim it and close the
        // session". Skipping empty-topology revalidation also avoids fabricating removal
        // evidence from a busy camera, leaving unverified outputs owned in the controller
        // topology and withheld only from the advertised view. Path B (refresh failed or timed
        // out in `finish_pending_idd_command_off_lock`) keeps `capture_available = true`
        // because the capture guard is free there and one empty-topology revalidation must still
        // reclaim unreported created outputs.
        guard.finish_idd_failure_without_outputs(
            context,
            controller,
            "capture remained busy during IDD target validation".into(),
            false,
        )
    };
    actions.append(&mut finish?);
    engine
        .lock()
        .sanitize_seamless_sandbox_launch_actions(&mut actions, false);
    Ok(actions)
}

/// Submits audio effects from one control step and completes any pending off-lock IDD work.
async fn complete_control_step(
    engine: &Arc<Mutex<HostSessionEngine>>,
    capture_handle: &Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    lifecycle: &AudioLifecycle,
    step: Result<ControlStep, HostError>,
    transitions: Vec<PendingAudioTransition>,
    audio: Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
) -> Result<Vec<SessionOutboundAction>, HostError> {
    submit_pending_audio_transitions(lifecycle, transitions, &audio);
    let actions = match step? {
        ControlStep::Done(actions) => actions,
        ControlStep::PendingIdd(pending) => {
            finish_pending_idd_command_off_lock(engine, capture_handle, pending).await?
        }
    };
    submit_pending_audio_scope(engine, lifecycle);
    Ok(actions)
}

/// Drains the single deferred order-sensitive queue as far as capture allows without holding
/// the engine lock across OS refresh retries or validation.
///
/// Only the queue head is inspected: when the head needs capture and capture is busy, it stays
/// in place and the drain returns immediately so no later message can overtake it. Otherwise the
/// head is popped and executed, restoring the peer source observed when it arrived, and the
/// drain continues in global arrival order.
async fn retry_deferred_idd_command_off_lock(
    engine: &Arc<Mutex<HostSessionEngine>>,
    capture_handle: &Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    lifecycle: &AudioLifecycle,
) -> Result<Vec<SessionOutboundAction>, HostError> {
    let mut actions = Vec::new();
    loop {
        let (step, transitions, audio, requeued) = {
            let mut guard = engine.lock();
            let Some(front) = guard.deferred_control.front() else {
                break;
            };
            let needs_capture = front.needs_capture;
            if needs_capture && guard.capture.try_lock().is_none() {
                // Capture is still owned by an off-lock enumeration or refresh: keep the head
                // untouched and stop before any later entry.
                break;
            }
            let deferred = guard
                .deferred_control
                .pop_front()
                .expect("deferred control head exists");
            guard.set_auth_peer_source(deferred.auth_peer_source);
            let queued_after_pop = guard.deferred_control.len();
            let step = guard.apply_control_message_step(deferred.message, Instant::now());
            let transitions = guard.take_pending_audio_transitions();
            let audio = guard.audio_handle();
            let requeued = guard.deferred_control.len() > queued_after_pop;
            if requeued {
                // The handler raced with another capture user and deferred the same message to
                // the back; restore it to the front to preserve global arrival order.
                if let Some(requeued_message) = guard.deferred_control.pop_back() {
                    guard.deferred_control.push_front(requeued_message);
                }
            }
            (step, transitions, audio, requeued)
        };
        let mut step_actions =
            complete_control_step(engine, capture_handle, lifecycle, step, transitions, audio)
                .await?;
        actions.append(&mut step_actions);
        if requeued {
            return Ok(actions);
        }
        if actions
            .iter()
            .any(|action| matches!(action, SessionOutboundAction::CloseSession))
        {
            return Ok(actions);
        }
    }
    Ok(actions)
}

/// Handles one inbound control message on the production control path: retries the deferred FIFO
/// first, preserves arrival order for order-sensitive commands and runs IDD refresh off-lock.
async fn process_inbound_control_off_lock(
    engine: &Arc<Mutex<HostSessionEngine>>,
    capture_handle: &Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
    lifecycle: &AudioLifecycle,
    auth_peer: AuthPeerSource,
    msg: ControlMessage,
) -> Result<Vec<SessionOutboundAction>, HostError> {
    let mut actions =
        retry_deferred_idd_command_off_lock(engine, capture_handle, lifecycle).await?;
    if actions
        .iter()
        .any(|action| matches!(action, SessionOutboundAction::CloseSession))
    {
        return Ok(actions);
    }
    let is_auth = matches!(&msg, ControlMessage::Authenticate { .. });
    let (step, transitions, audio) = {
        let mut guard = engine.lock();
        if guard.has_deferred_control() && is_order_sensitive_control_message(&msg) {
            let mut defer_actions = guard.defer_order_sensitive_control(msg, auth_peer);
            actions.append(&mut defer_actions);
            return Ok(actions);
        }
        // Only an immediately executed Authenticate records the observed peer source. Ping,
        // NACK and other traffic must not overwrite the source captured by a deferred
        // Authenticate.
        if is_auth {
            guard.set_auth_peer_source(auth_peer);
        }
        let step = guard.apply_control_message_step(msg, Instant::now());
        let transitions = guard.take_pending_audio_transitions();
        let audio = guard.audio_handle();
        (step, transitions, audio)
    };
    let mut step_actions =
        complete_control_step(engine, capture_handle, lifecycle, step, transitions, audio).await?;
    actions.append(&mut step_actions);
    Ok(actions)
}

impl HostSessionEngine {
    /// Creates an engine from explicit capture, audio and GPU inputs.
    ///
    /// Aligns the audio PTS origin with the engine clock, initializes the initial display
    /// topology and input mapper, and creates the initial per-display video tracks. When
    /// `d3d11_device` is `None` (synthetic mode), input injection, virtual displays and clipboard
    /// access run in dry-run mode; power and seamless-window OS calls are not affected. The
    /// initial tracks are also used for the hardware encoder check, not permission to stream.
    ///
    /// # Errors
    ///
    /// Returns an error when the capture backend cannot enumerate displays or an initial track
    /// cannot create its required encoder during initialization.
    pub fn new(
        config: HostConfig,
        capture: Box<dyn FrameCaptureBackend>,
        mut audio: Box<dyn AudioCaptureBackend>,
        gpu_profile: GpuCapabilityProfile,
        d3d11_device: Option<*mut c_void>,
    ) -> Result<Self, HostError> {
        let session_origin = Instant::now();
        audio.set_pts_origin(session_origin);
        let audio_scope = audio.current_scope();

        let is_synthetic = d3d11_device.is_none();
        let initial_topology = capture.enumerate_displays()?;
        let mut input = Win32InputInjector::new();
        if is_synthetic {
            input = input.with_dry_run(true);
        }
        input.mapper_mut().update_from_topology(&initial_topology);

        let initial_display_ids = initial_topology
            .displays
            .first()
            .map(|d| vec![d.display_id])
            .unwrap_or_else(|| vec![0]);

        let mut virtual_display = VirtualDisplayController::new(initial_topology);
        if is_synthetic {
            virtual_display = virtual_display.with_dry_run(true);
        }
        let clipboard = WinClipboardManager::new().with_dry_run(is_synthetic);
        let retransmit_cache = Arc::new(Mutex::new(OutboundShardRetransmitCache::new(
            config.retransmit_cache_size,
        )));
        let power = PowerManager::new(config.dry_run_power);

        let password_verified = config.effective_access_password().is_none();
        let mut engine = Self {
            config,
            session_id: 0,
            password_verified,
            initial_mode_accepted: false,
            media: Arc::new(MediaGate::default()),
            allow_unsalted_auth: false,
            session_auth_failures: 0,
            auth_throttle: Arc::clone(&PROCESS_AUTH_THROTTLE),
            auth_peer_source: AuthPeerSource::SharedOrUnknown,
            session_origin,
            audio_enabled: true,
            pending_audio_transitions: Vec::new(),
            audio_lifecycle: None,
            last_audio_seq: 0,
            gpu_profile,
            client_caps: ClientCodecCaps::default(),
            codec_negotiation: ClientCodecNegotiationState::Inactive,
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: initial_display_ids,
            },
            application_capture_rejected: false,
            mapped_display_ids: None,
            tracks: BTreeMap::new(),
            next_track_id: 1,
            d3d11_device,
            capture: Arc::new(Mutex::new(capture)),
            pending_physical_topology: None,
            suspended_physical_displays: BTreeSet::new(),
            excluded_display_ids: BTreeSet::new(),
            owned_virtual_display_ids: BTreeSet::new(),
            deferred_control: VecDeque::new(),
            last_physical_degradation_warning: None,
            retransmit_cache,
            virtual_display,
            seamless: SeamlessAppController::new(),
            audio: Arc::new(Mutex::new(audio)),
            audio_scope,
            pending_audio_scope: None,
            input,
            power,
            clipboard,
            last_clipboard: None,
            pending_track_configs: Vec::new(),
        };
        let initial_actions = engine.ensure_tracks();
        if let Some(reason) = initial_actions.into_iter().find_map(|action| match action {
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) => Some(reason),
            _ => None,
        }) {
            // The wire rejection already carries the host-failure prefix; keep the stored
            // encoder detail free of a duplicate prefix when initialization failure is delivered.
            let reason = reason
                .strip_prefix("host capture/encode failed: ")
                .unwrap_or(&reason)
                .to_owned();
            return Err(HostError::Encoder(EncoderError::InvalidConfig(reason)));
        }
        Ok(engine)
    }

    /// Creates a default synthetic RTX 5070 Ti session engine for cross-platform simulation & testing.
    ///
    /// Uses [`SyntheticTestCaptureBackend`], the silent virtual audio capturer and the RTX 5070 Ti
    /// capability profile with no D3D11 device, so capture and audio are synthetic and input
    /// injection, virtual displays and clipboard access run in dry-run mode. Power commands still
    /// follow `config.dry_run_power` and seamless-window OS calls are dry-run only off Windows.
    pub fn new_synthetic_rtx5070ti(
        config: HostConfig,
        width: u32,
        height: u32,
    ) -> Result<Self, HostError> {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let capture = Box::new(SyntheticTestCaptureBackend::new(
            width,
            height,
            gpu.adapter_name.clone(),
        ));
        // Deterministic silent audio keeps the synthetic engine reproducible on every OS;
        // the real WASAPI loopback capturer is wired in `new_platform_best`.
        let audio = Box::new(VirtualSilentAudioCapturer::new(
            AudioCaptureConfig::default(),
        ));
        let mut engine = Self::new(config, capture, audio, gpu, None)?;
        // A standalone synthetic preview has no peer and selects the default desktop locally.
        // Binding any session ID (including zero) always requires an explicit Authenticate.
        engine.initial_mode_accepted = engine.password_verified;
        Ok(engine)
    }

    /// Returns a shared handle to the capture backend so the session control loop can read the
    /// OS display topology outside the engine lock.
    fn capture_handle(&self) -> Arc<Mutex<Box<dyn FrameCaptureBackend>>> {
        Arc::clone(&self.capture)
    }

    fn audio_handle(&self) -> Arc<Mutex<Box<dyn AudioCaptureBackend>>> {
        Arc::clone(&self.audio)
    }

    fn set_audio_lifecycle(&mut self, lifecycle: AudioLifecycle) {
        self.audio_lifecycle = Some(lifecycle);
    }

    fn take_pending_audio_transitions(&mut self) -> Vec<PendingAudioTransition> {
        std::mem::take(&mut self.pending_audio_transitions)
    }

    fn take_pending_audio_scope(&mut self) -> Option<(u64, AudioCaptureScope)> {
        self.pending_audio_scope.take()
    }

    fn request_audio_scope(&mut self, scope: AudioCaptureScope) {
        if self.audio_scope == scope {
            return;
        }
        self.audio_scope = scope;
        let epoch = self.media.advance_audio_epoch();
        self.pending_audio_scope = Some((epoch, scope));
    }

    fn record_drained_audio_packets(&mut self, packets: &[AudioPacket]) {
        if let Some(last) = packets.last() {
            self.last_audio_seq = last.sequence;
        }
    }

    /// Returns whether any order-sensitive control message is waiting in the single deferred
    /// queue.
    fn has_deferred_control(&self) -> bool {
        !self.deferred_control.is_empty()
    }

    /// Queues an order-sensitive control message behind earlier deferred commands in the single
    /// ordered FIFO. Coalescible idempotent messages replace an existing entry in place; bounded
    /// capture-needing, `Authenticate` and total limits fail closed on overflow.
    fn defer_order_sensitive_control(
        &mut self,
        message: ControlMessage,
        auth_peer_source: AuthPeerSource,
    ) -> Vec<SessionOutboundAction> {
        self.defer_control_message(message, auth_peer_source)
    }

    /// Single enqueue path for deferred order-sensitive control messages.
    ///
    /// The queue preserves global arrival order. A coalescible message replaces the newest
    /// earlier entry with the same key at its original position, keeping the latest content and
    /// observed peer source. New entries are checked against the capture-needing,
    /// `Authenticate` and total caps and fail closed when any cap is reached.
    fn defer_control_message(
        &mut self,
        message: ControlMessage,
        auth_peer_source: AuthPeerSource,
    ) -> Vec<SessionOutboundAction> {
        let needs_capture = is_idd_control_message(&message);
        if let Some(key) = deferred_control_coalesce_key(&message) {
            if let Some(existing) = self.deferred_control.iter_mut().find(|deferred| {
                deferred_control_coalesce_key(&deferred.message) == Some(key.clone())
            }) {
                existing.message = message;
                existing.auth_peer_source = auth_peer_source;
                existing.needs_capture = needs_capture;
                debug!(?key, "coalescing deferred order-sensitive control message in place");
                return Vec::new();
            }
        }
        if matches!(message, ControlMessage::Authenticate { .. }) {
            let deferred_authenticate = self
                .deferred_control
                .iter()
                .filter(|deferred| matches!(deferred.message, ControlMessage::Authenticate { .. }))
                .count();
            if deferred_authenticate >= MAX_DEFERRED_AUTHENTICATE_COMMANDS {
                return Self::track_backend_failure(format!(
                    "host capture/encode failed: too many Authenticate commands deferred behind pending control work (limit {MAX_DEFERRED_AUTHENTICATE_COMMANDS})"
                ));
            }
        }
        if needs_capture {
            let deferred_idd = self
                .deferred_control
                .iter()
                .filter(|deferred| deferred.needs_capture)
                .count();
            if deferred_idd >= MAX_DEFERRED_IDD_COMMANDS {
                return Self::track_backend_failure(
                    "host capture/encode failed: too many IDD commands deferred behind topology enumeration"
                        .into(),
                );
            }
        }
        if self.deferred_control.len() >= MAX_DEFERRED_CONTROL_COMMANDS {
            return Self::track_backend_failure(format!(
                "host capture/encode failed: too many control messages deferred behind pending control work (limit {MAX_DEFERRED_CONTROL_COMMANDS})"
            ));
        }
        self.deferred_control.push_back(DeferredControlMessage {
            message,
            auth_peer_source,
            needs_capture,
        });
        debug!("deferring order-sensitive control message behind pending deferred control");
        Vec::new()
    }

    /// Retries deferred order-sensitive commands FIFO without ever waiting for capture under the
    /// engine lock. Only the queue head is inspected: a capture-needing head stays in place while
    /// capture is busy so no later entry can overtake it; otherwise the head runs with the peer
    /// source captured when it arrived.
    fn retry_deferred_idd_command(&mut self) -> Result<Vec<SessionOutboundAction>, HostError> {
        let mut actions = Vec::new();
        loop {
            let Some(front) = self.deferred_control.front() else {
                break;
            };
            let needs_capture = front.needs_capture;
            if needs_capture && self.capture.try_lock().is_none() {
                // Capture is still busy: leave the head in place and stop the drain.
                break;
            }
            let deferred = self
                .deferred_control
                .pop_front()
                .expect("deferred control head exists");
            self.set_auth_peer_source(deferred.auth_peer_source);
            let queued_after_pop = self.deferred_control.len();
            let mut command_actions =
                self.handle_control_message_inner(deferred.message, Instant::now())?;
            actions.append(&mut command_actions);
            if self.deferred_control.len() > queued_after_pop {
                // Capture was still busy when the handler ran and it appended the same message
                // at the back; restore it to the front to preserve arrival order.
                if let Some(requeued) = self.deferred_control.pop_back() {
                    self.deferred_control.push_front(requeued);
                }
                return Ok(actions);
            }
            if actions
                .iter()
                .any(|action| matches!(action, SessionOutboundAction::CloseSession))
            {
                return Ok(actions);
            }
        }
        Ok(actions)
    }

    /// Queues an IDD command behind capture enumeration or fails closed when the capture-needing
    /// budget is full. Shares the single ordered FIFO with ordinary order-sensitive messages.
    fn defer_idd_command(&mut self, message: ControlMessage) -> Vec<SessionOutboundAction> {
        let auth_peer_source = self.auth_peer_source;
        self.defer_control_message(message, auth_peer_source)
    }

    /// Applies session ownership/tombstone transitions and removes excluded outputs from one
    /// topology snapshot.
    fn apply_idd_ownership_and_filter(
        &mut self,
        context: &IddCommandContext,
        controller: &IddControllerIds,
        evidence: &IddRemovalEvidence,
        updated: &mut DisplayTopology,
    ) {
        if context.changes_idd_outputs {
            apply_idd_ownership_transitions(
                &context.virtual_ids_before,
                evidence,
                &controller.controller_created_ids,
                context.requested_removal,
                &mut self.owned_virtual_display_ids,
                &mut self.excluded_display_ids,
            );
        }
        updated
            .displays
            .retain(|display| !self.excluded_display_ids.contains(&display.display_id));
    }

    /// Handles a controller-level command failure as a command-level failure or mapping report.
    ///
    /// Failures are not guaranteed to leave controller state untouched: some errors are raised
    /// after controller bookkeeping changed. `RemoveMonitor` is idempotent: a target that is
    /// already absent, is not a virtual display or is not owned by this session is ignored
    /// without side effects. `ResizeMonitor` treats the same command-level failures
    /// (`DisplayNotFound`, `NotVirtualDisplay`, `NotOwnedVirtualDisplay`) as harmless no-ops with
    /// a log. It also treats `PhysicalIdentityUnverified` and `UnconfirmedResize` as harmless
    /// command-level failures: the identity check refuses the mode change before any mode is
    /// applied, and an unconfirmed IDD resize leaves the controller topology, ownership and last
    /// confirmed output mode untouched so the session and its broadcast topology stay live.
    /// Other resize errors (invalid geometry, driver I/O on a visible target) keep their existing
    /// behavior. Other controller errors (including invalid `ReconcileClientDisplays` geometry)
    /// still fail as before; a failed `ReconcileClientDisplays` maps to a failed mapping report
    /// instead of ending the session.
    fn finish_idd_controller_failure(
        &mut self,
        context: &IddCommandContext,
        error: crate::virtual_display::VirtualDisplayError,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        let benign_id_lookup_failure = matches!(
            &error,
            crate::virtual_display::VirtualDisplayError::DisplayNotFound(_)
                | crate::virtual_display::VirtualDisplayError::NotVirtualDisplay(_)
                | crate::virtual_display::VirtualDisplayError::NotOwnedVirtualDisplay(_)
        );
        let physical_identity_unverified = matches!(
            &error,
            crate::virtual_display::VirtualDisplayError::PhysicalIdentityUnverified(_)
        );
        let unconfirmed_resize = matches!(
            &error,
            crate::virtual_display::VirtualDisplayError::UnconfirmedResize { .. }
        );
        if let Some(display_id) = context.requested_removal
            && benign_id_lookup_failure
        {
            warn!(
                ?error,
                display_id,
                "ignoring RemoveMonitor for unknown, non-virtual or unowned display"
            );
            return Ok(Vec::new());
        }
        if let Some(display_id) = context.requested_resize
            && (benign_id_lookup_failure || physical_identity_unverified || unconfirmed_resize)
        {
            if unconfirmed_resize {
                warn!(
                    ?error,
                    display_id,
                    "ignoring unconfirmed ResizeMonitor; keeping the last confirmed output state and session alive"
                );
            } else if physical_identity_unverified {
                warn!(
                    ?error,
                    display_id,
                    "ignoring ResizeMonitor refused before any physical mode change because physical display identity was not verified"
                );
            } else {
                warn!(
                    ?error,
                    display_id,
                    "ignoring ResizeMonitor target that is unknown, non-virtual or unowned"
                );
            }
            return Ok(Vec::new());
        }
        if let Some((request_id, displays)) = &context.reconcile_request {
            let detail = error.to_string();
            self.mapped_display_ids = Some(Vec::new());
            let mut actions = self.ensure_tracks();
            actions.push(SessionOutboundAction::Control(
                ControlMessage::DisplayMappingReport(DisplayMappingReport::failed(
                    *request_id, displays, detail,
                )),
            ));
            Ok(actions)
        } else {
            Err(error.into())
        }
    }

    /// Keeps seamless input coordinate mapping aligned when a sandbox display exists.
    fn update_seamless_input_mapper(&mut self, updated: &DisplayTopology) {
        if self.seamless.sandbox_display_id().is_some() {
            self.input.mapper_mut().update_from_topology(updated);
        }
    }

    /// Clears sandbox display IDs from seamless launch events when the sandbox creation did not
    /// survive refresh/validation or the ID is no longer a live controller sandbox output. The
    /// launch still succeeds without a sandbox (matching allocation failure), and the client
    /// never receives an ID that a later RemoveMonitor would resolve as DisplayNotFound.
    fn sanitize_seamless_sandbox_launch_actions(
        &self,
        actions: &mut [SessionOutboundAction],
        sandbox_creation_confirmed: bool,
    ) {
        for action in actions {
            let SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                SeamlessWindowEvent::AppLaunchSucceeded {
                    sandbox_display_id,
                    ..
                },
            )) = action
            else {
                continue;
            };
            let Some(display_id) = *sandbox_display_id else {
                continue;
            };
            let display_valid = sandbox_creation_confirmed
                && !self.excluded_display_ids.contains(&display_id)
                && self.virtual_display.find_display(display_id).is_some_and(
                    |display| display.is_virtual_idd && display.is_seamless_sandbox,
                );
            if !display_valid {
                *sandbox_display_id = None;
            }
        }
    }

    /// Commits one successfully validated IDD-producing command.
    fn finish_idd_success(
        &mut self,
        context: &IddCommandContext,
        controller: &IddControllerIds,
        evidence: &IddRemovalEvidence,
        mut updated: DisplayTopology,
    ) -> Vec<SessionOutboundAction> {
        self.apply_idd_ownership_and_filter(context, controller, evidence, &mut updated);
        let mut actions = Vec::new();
        match context.completion {
            IddCompletion::VirtualDisplay => {
                let mut mapping_report = self.virtual_display.take_display_mapping_report();
                if let Some(report) = &mut mapping_report {
                    sanitize_display_mapping_report(report, &self.excluded_display_ids);
                    let mut seen = BTreeSet::new();
                    self.mapped_display_ids = Some(
                        report
                            .entries
                            .iter()
                            .filter(|entry| entry.status != DisplayMappingStatus::Failed)
                            .filter_map(|entry| entry.applied.as_ref())
                            .filter(|display| !display.is_seamless_sandbox)
                            .map(|display| display.display_id)
                            .filter(|display_id| seen.insert(*display_id))
                            .collect(),
                    );
                }
                if let Some(mapped) = &mut self.mapped_display_ids {
                    mapped.retain(|display_id| !self.excluded_display_ids.contains(display_id));
                }
                self.input.mapper_mut().update_from_topology(&updated);
                actions.push(SessionOutboundAction::Control(
                    ControlMessage::DisplayTopologyChanged(updated),
                ));
                if let Some(report) = mapping_report {
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::DisplayMappingReport(report),
                    ));
                }
                if context.is_privacy_cmd {
                    actions.extend(
                        self.poll_privacy_updates(Instant::now())
                            .into_iter()
                            .map(SessionOutboundAction::Control),
                    );
                }
                actions.extend(self.ensure_tracks());
            }
            IddCompletion::SeamlessSandbox => {
                // Seamless sandbox allocations keep their existing wire behavior (no desktop
                // topology broadcast); only input mapping follows the filtered topology.
                self.update_seamless_input_mapper(&updated);
            }
        }
        actions
    }

    /// Finalizes an IDD-producing command whose OS refresh failed. Ownership transitions run even
    /// without a refreshed topology so a controller-confirmed removal still tombstones the ghost.
    fn finish_idd_refresh_failure(
        &mut self,
        context: &IddCommandContext,
        controller: &IddControllerIds,
        evidence: &IddRemovalEvidence,
        detail: String,
    ) -> Vec<SessionOutboundAction> {
        if context.changes_idd_outputs {
            apply_idd_ownership_transitions(
                &context.virtual_ids_before,
                evidence,
                &controller.controller_created_ids,
                context.requested_removal,
                &mut self.owned_virtual_display_ids,
                &mut self.excluded_display_ids,
            );
        }
        let mut actions = Vec::new();
        match context.completion {
            IddCompletion::VirtualDisplay => {
                self.mapped_display_ids = Some(Vec::new());
                actions.extend(self.ensure_tracks());
                if let Some((request_id, displays)) = &context.reconcile_request {
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::DisplayMappingReport(DisplayMappingReport::failed(
                            *request_id,
                            displays,
                            format!(
                                "OS display topology did not stabilize after IDD changes: {detail}"
                            ),
                        )),
                    ));
                }
            }
            IddCompletion::SeamlessSandbox => {
                let mut topology = self.virtual_display.topology().clone();
                topology
                    .displays
                    .retain(|display| !self.excluded_display_ids.contains(&display.display_id));
                self.update_seamless_input_mapper(&topology);
            }
        }
        actions
    }

    /// Finalizes an IDD-producing command whose capture validation failed.
    fn finish_idd_validation_failure(
        &mut self,
        context: &IddCommandContext,
        controller: &IddControllerIds,
        evidence: &IddRemovalEvidence,
        error: crate::virtual_display::VirtualDisplayError,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        // Validation failed before the refreshed generation could be committed. Drop any pending
        // reconciliation report so a later standalone command cannot bind, or re-emit, targets
        // from the stale request; both the failed-report branch and the error return need this.
        let _ = self.virtual_display.take_display_mapping_report();
        if context.changes_idd_outputs {
            apply_idd_ownership_transitions(
                &context.virtual_ids_before,
                evidence,
                &controller.controller_created_ids,
                context.requested_removal,
                &mut self.owned_virtual_display_ids,
                &mut self.excluded_display_ids,
            );
        }
        match context.completion {
            IddCompletion::VirtualDisplay => {
                if let Some((request_id, displays)) = &context.reconcile_request {
                    let detail = error.to_string();
                    self.mapped_display_ids = Some(Vec::new());
                    let mut actions = self.ensure_tracks();
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::DisplayMappingReport(DisplayMappingReport::failed(
                            *request_id, displays, detail,
                        )),
                    ));
                    Ok(actions)
                } else {
                    Err(error.into())
                }
            }
            IddCompletion::SeamlessSandbox => {
                warn!(?error, "seamless sandbox display validation failed");
                let mut topology = self.virtual_display.topology().clone();
                topology
                    .displays
                    .retain(|display| !self.excluded_display_ids.contains(&display.display_id));
                self.update_seamless_input_mapper(&topology);
                Ok(Vec::new())
            }
        }
    }

    /// Maps one synchronous IDD preparation result into engine actions.
    fn finish_idd_prepared(
        &mut self,
        context: &IddCommandContext,
        prepared: Result<IddPreparedUpdate, IddPrepareError>,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        match prepared {
            Ok(prepared) => Ok(self.finish_idd_success(
                context,
                &prepared.controller,
                &prepared.evidence,
                prepared.updated,
            )),
            Err(IddPrepareError::Virtual(error)) => {
                self.finish_idd_controller_failure(context, error)
            }
            Err(IddPrepareError::RefreshFailed {
                detail,
                controller,
                evidence,
            }) => Ok(self.finish_idd_refresh_failure(
                context,
                &controller,
                &evidence,
                detail,
            )),
            Err(IddPrepareError::ValidationFailed {
                error,
                controller,
                evidence,
            }) => self.finish_idd_validation_failure(context, &controller, &evidence, error),
        }
    }

    /// Finalizes an IDD command that has no committed validated topology.
    ///
    /// When `capture_available` is true (refresh failed or timed out with the capture guard
    /// free), one empty-topology revalidation runs so unreported created outputs are reclaimed;
    /// a reconciliation-created output stays in the controller topology and no tombstone is
    /// fabricated without positive removal evidence. When `capture_available` is false (capture
    /// stayed busy through validation), revalidation is skipped and unverified outputs keep
    /// ownership in the controller topology; only the advertised/sandbox view is withheld, and
    /// later capture failures are isolated by the media failure budget instead of permanently
    /// hiding the output.
    fn finish_idd_failure_without_outputs(
        &mut self,
        context: &IddCommandContext,
        controller: &IddControllerIds,
        detail: String,
        capture_available: bool,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        let _ = self.virtual_display.take_display_mapping_report();
        let revalidation = capture_available.then(|| {
            self.virtual_display
                .try_revalidate_pending_display_mapping_with_capture(
                    &DisplayTopology {
                        displays: Vec::new(),
                        privacy_blank_screen: false,
                    },
                    |_| Ok(()),
                )
        });
        let evidence = IddRemovalEvidence {
            controller_virtual_ids_after: idd_virtual_ids(self.virtual_display.topology()),
            controller_owned_ids_after: self.virtual_display.session_owned_display_ids(),
            complete_observed_display_ids: None,
        };
        match revalidation {
            Some(Err(error)) => {
                self.finish_idd_validation_failure(context, controller, &evidence, error)
            }
            Some(Ok(_)) | None => {
                Ok(self.finish_idd_refresh_failure(context, controller, &evidence, detail))
            }
        }
    }

    /// Applies one virtual-display command. In off-lock control mode a real-capture IDD-changing
    /// command stops after the controller call so OS refresh and validation run asynchronously.
    fn handle_virtual_display_command(
        &mut self,
        cmd: VirtualDisplayCommand,
        defer_off_lock: bool,
    ) -> Result<ControlStep, HostError> {
        let virtual_ids_before = idd_virtual_ids(self.virtual_display.topology());
        let context = IddCommandContext::for_virtual_display(&cmd, virtual_ids_before);
        let real_capture_required = context.changes_idd_outputs && self.d3d11_device.is_some();
        if defer_off_lock && real_capture_required {
            let Some(capture_guard) = self.capture.try_lock() else {
                let actions = self.defer_idd_command(ControlMessage::VirtualDisplay(cmd));
                return Ok(ControlStep::Done(actions));
            };
            let applied = self.virtual_display.apply_command(cmd);
            drop(capture_guard);
            return match applied {
                Ok(topology) => {
                    let controller = IddControllerIds::snapshot(
                        &self.virtual_display,
                        &context.virtual_ids_before,
                        &topology,
                        context.changes_idd_outputs,
                    );
                    let identities = self.virtual_display.idd_os_identity_snapshot();
                    Ok(ControlStep::PendingIdd(PendingIddCommand {
                        context,
                        controller,
                        identities,
                        provisional: topology,
                        prelude_actions: Vec::new(),
                    }))
                }
                Err(error) => self
                    .finish_idd_controller_failure(&context, error)
                    .map(ControlStep::Done),
            };
        }
        let prepared = if real_capture_required {
            let Some(mut capture) = self.capture.try_lock() else {
                let actions = self.defer_idd_command(ControlMessage::VirtualDisplay(cmd));
                return Ok(ControlStep::Done(actions));
            };
            let prepared = prepare_idd_update(
                &mut self.virtual_display,
                Some(&mut **capture),
                cmd,
                &context,
            );
            drop(capture);
            prepared
        } else {
            prepare_idd_update(&mut self.virtual_display, None, cmd, &context)
        };
        self.finish_idd_prepared(&context, prepared)
            .map(ControlStep::Done)
    }

    /// Processes Seamless window events into input mapping, audio scope and outbound actions.
    fn process_seamless_events(
        &mut self,
        events: Vec<SeamlessWindowEvent>,
        isolate_audio_requested: bool,
    ) -> Vec<SessionOutboundAction> {
        let mut actions = Vec::new();
        for ev in events {
            if let SeamlessWindowEvent::AppLaunchSucceeded {
                root_process_id, ..
            } = &ev
            {
                if isolate_audio_requested {
                    self.request_audio_scope(AudioCaptureScope::ProcessIsolated {
                        root_pid: *root_process_id,
                    });
                }
            }
            if let SeamlessWindowEvent::WindowCreated { meta } = &ev {
                self.input.mapper_mut().register_seamless_window(meta);
            }
            if let SeamlessWindowEvent::WindowClosed { window_id } = &ev {
                self.input.mapper_mut().remove_surface(*window_id);
            }
            actions.push(SessionOutboundAction::Control(
                ControlMessage::SeamlessEvent(ev),
            ));
        }
        actions
    }

    /// Applies one Seamless command. Sandbox-creating launches enter the same IDD ownership,
    /// filtering and (for real capture) OS refresh/validation pipeline as virtual-display commands.
    fn handle_seamless_command(
        &mut self,
        cmd: SeamlessClientCommand,
        defer_off_lock: bool,
    ) -> Result<ControlStep, HostError> {
        let isolate_audio_requested = matches!(
            &cmd,
            SeamlessClientCommand::LaunchApp {
                isolate_process_audio: true,
                ..
            }
        );
        let sandbox_launch = matches!(
            &cmd,
            SeamlessClientCommand::LaunchApp {
                use_virtual_display_sandbox: true,
                ..
            }
        );
        if !sandbox_launch {
            let events = self.seamless.handle_command(cmd, &mut self.virtual_display);
            let actions = self.process_seamless_events(events, isolate_audio_requested);
            let topology = self.virtual_display.topology().clone();
            self.update_seamless_input_mapper(&topology);
            return Ok(ControlStep::Done(actions));
        }
        let virtual_ids_before = idd_virtual_ids(self.virtual_display.topology());
        let existing_sandbox = self
            .virtual_display
            .topology()
            .displays
            .iter()
            .any(|display| display.is_virtual_idd && display.is_seamless_sandbox);
        let real_capture_required = !existing_sandbox && self.d3d11_device.is_some();
        if defer_off_lock && real_capture_required {
            let Some(capture_guard) = self.capture.try_lock() else {
                let actions = self.defer_idd_command(ControlMessage::SeamlessCommand(cmd));
                return Ok(ControlStep::Done(actions));
            };
            let events = self.seamless.handle_command(cmd, &mut self.virtual_display);
            drop(capture_guard);
            let prelude_actions = self.process_seamless_events(events, isolate_audio_requested);
            let topology = self.virtual_display.topology().clone();
            let context = IddCommandContext::for_seamless_sandbox(virtual_ids_before);
            let controller = IddControllerIds::snapshot(
                &self.virtual_display,
                &context.virtual_ids_before,
                &topology,
                context.changes_idd_outputs,
            );
            if controller.controller_created_ids.is_empty() {
                let evidence = IddRemovalEvidence {
                    controller_virtual_ids_after: controller.controller_virtual_ids.clone(),
                    controller_owned_ids_after: controller.controller_owned_ids.clone(),
                    complete_observed_display_ids: None,
                };
                let mut actions = prelude_actions;
                actions.extend(self.finish_idd_success(&context, &controller, &evidence, topology));
                self.sanitize_seamless_sandbox_launch_actions(&mut actions, true);
                return Ok(ControlStep::Done(actions));
            }
            let identities = self.virtual_display.idd_os_identity_snapshot();
            return Ok(ControlStep::PendingIdd(PendingIddCommand {
                context,
                controller,
                identities,
                provisional: topology,
                prelude_actions,
            }));
        }
        if real_capture_required {
            let Some(mut capture_guard) = self.capture.try_lock() else {
                let actions = self.defer_idd_command(ControlMessage::SeamlessCommand(cmd));
                return Ok(ControlStep::Done(actions));
            };
            let events = self.seamless.handle_command(cmd, &mut self.virtual_display);
            let topology = self.virtual_display.topology().clone();
            let context = IddCommandContext::for_seamless_sandbox(virtual_ids_before);
            let controller = IddControllerIds::snapshot(
                &self.virtual_display,
                &context.virtual_ids_before,
                &topology,
                context.changes_idd_outputs,
            );
            let refresh_result = if !controller.controller_created_ids.is_empty() {
                let identities = self.virtual_display.idd_os_identity_snapshot();
                Some(refresh_provisional_idd_topology(
                    &mut self.virtual_display,
                    &mut **capture_guard,
                    topology.clone(),
                    &identities,
                ))
            } else {
                None
            };
            drop(capture_guard);
            let mut actions = self.process_seamless_events(events, isolate_audio_requested);
            let sandbox_creation_confirmed = match refresh_result {
                Some(Ok(refreshed)) => {
                    actions.extend(self.finish_idd_success(
                        &context,
                        &controller,
                        &refreshed.evidence,
                        refreshed.updated,
                    ));
                    true
                }
                Some(Err(IddRefreshError::RefreshFailed { detail, evidence })) => {
                    actions.extend(self.finish_idd_refresh_failure(
                        &context,
                        &controller,
                        &evidence,
                        detail,
                    ));
                    false
                }
                Some(Err(IddRefreshError::ValidationFailed { error, evidence })) => {
                    actions.extend(self.finish_idd_validation_failure(
                        &context,
                        &controller,
                        &evidence,
                        error,
                    )?);
                    false
                }
                None => {
                    let evidence = IddRemovalEvidence {
                        controller_virtual_ids_after: controller.controller_virtual_ids.clone(),
                        controller_owned_ids_after: controller.controller_owned_ids.clone(),
                        complete_observed_display_ids: None,
                    };
                    actions.extend(self.finish_idd_success(
                        &context,
                        &controller,
                        &evidence,
                        topology,
                    ));
                    true
                }
            };
            self.sanitize_seamless_sandbox_launch_actions(
                &mut actions,
                sandbox_creation_confirmed,
            );
            return Ok(ControlStep::Done(actions));
        }
        let events = self.seamless.handle_command(cmd, &mut self.virtual_display);
        let topology = self.virtual_display.topology().clone();
        let context = IddCommandContext::for_seamless_sandbox(virtual_ids_before);
        let controller = IddControllerIds::snapshot(
            &self.virtual_display,
            &context.virtual_ids_before,
            &topology,
            context.changes_idd_outputs,
        );
        let mut actions = self.process_seamless_events(events, isolate_audio_requested);
        let evidence = IddRemovalEvidence {
            controller_virtual_ids_after: controller.controller_virtual_ids.clone(),
            controller_owned_ids_after: controller.controller_owned_ids.clone(),
            complete_observed_display_ids: None,
        };
        actions.extend(self.finish_idd_success(&context, &controller, &evidence, topology));
        self.sanitize_seamless_sandbox_launch_actions(&mut actions, true);
        Ok(ControlStep::Done(actions))
    }

    /// Applies one control message for the asynchronous control loop under a short engine lock.
    fn apply_control_message_step(
        &mut self,
        msg: ControlMessage,
        now: Instant,
    ) -> Result<ControlStep, HostError> {
        if msg.requires_authenticated_session() && !self.is_authenticated() {
            warn!(?msg, "rejecting unauthenticated control command");
            return Ok(ControlStep::Done(Vec::new()));
        }
        match msg {
            ControlMessage::VirtualDisplay(cmd) => self.handle_virtual_display_command(cmd, true),
            ControlMessage::SeamlessCommand(cmd) => self.handle_seamless_command(cmd, true),
            other => self
                .handle_control_message_inner(other, now)
                .map(ControlStep::Done),
        }
    }

    /// Brings the track set in line with the view mode and topology: one track, with its own
    /// encoder, per active display. Returns `RemoveVideoTrack` for closed tracks plus
    /// `ConfigureVideoTrack` per active track so the client learns the track layout, codec and geometry.
    ///
    /// A reconciled `mapped_display_ids` selection intersects the requested active displays and
    /// may be empty; otherwise an empty `active_display_ids` falls back to every display in the
    /// current topology. Existing tracks are reused and reconfigured when their display size
    /// changed, new tracks get the next session-unique ID (removed IDs are never reused), and
    /// only displays present in the virtual-display controller topology become tracks.
    fn ensure_tracks(&mut self) -> Vec<SessionOutboundAction> {
        self.ensure_tracks_with_invalidation(true)
    }

    /// Shared track reconciliation implementation. The caller may already have advanced the media
    /// epoch before calling (for example an unconditional view switch or capability renegotiation),
    /// in which case `invalidate_track_changes` is false so one control event only fences once.
    fn ensure_tracks_with_invalidation(
        &mut self,
        invalidate_track_changes: bool,
    ) -> Vec<SessionOutboundAction> {
        // Never defer teardown when application capture has been rejected: existing tracks must
        // be removed immediately even before legacy codec capability negotiation settles.
        if self.waiting_for_client_codec_caps() && !self.application_capture_rejected {
            debug!("deferring track reconciliation until client codec capabilities settle");
            return Vec::new();
        }
        let mut actions = Vec::new();
        let had_tracks = !self.tracks.is_empty();
        let mut media_state_changed = false;
        let desired: Vec<(u32, CaptureTarget)> = if self.application_capture_rejected {
            Vec::new()
        } else {
            match &self.view_mode {
                SessionViewMode::FullDesktop { active_display_ids } => {
                    let ids: Vec<u32> = if let Some(allowed) = &self.mapped_display_ids {
                        if active_display_ids.is_empty() {
                            allowed.clone()
                        } else {
                            active_display_ids
                                .iter()
                                .copied()
                                .filter(|id| allowed.contains(id))
                                .collect()
                        }
                    } else if active_display_ids.is_empty() {
                        self.virtual_display
                            .topology()
                            .displays
                            .iter()
                            .map(|d| d.display_id)
                            .collect()
                    } else {
                        active_display_ids.clone()
                    };
                    ids.into_iter()
                        .filter(|id| !self.excluded_display_ids.contains(id))
                        .filter(|id| self.virtual_display.find_display(*id).is_some())
                        .map(|id| (id, CaptureTarget::DesktopDisplay { display_id: id }))
                        .collect()
                }
                SessionViewMode::SeamlessApp { .. } => self
                    .current_capture_target()
                    .map(|target| {
                        let display_id = match target {
                            CaptureTarget::DesktopDisplay { display_id } => display_id,
                            CaptureTarget::SeamlessWindow { .. } => 0,
                        };
                        (display_id, target)
                    })
                    .into_iter()
                    .collect(),
            }
        };

        // Drop tracks whose display is no longer wanted (dropping the encoder closes its
        // session). Terminal and quarantined tracks were already isolated and removed at the
        // client when they became isolated: drop them too so their encoder is released and a
        // re-enabled display gets a fresh track and budget, but never repeat `RemoveVideoTrack`.
        let wanted: Vec<u32> = desired.iter().map(|(id, _)| *id).collect();
        let stale: Vec<(u16, bool)> = self
            .tracks
            .iter()
            .filter(|(_, track)| !wanted.contains(&track.display_id))
            .map(|(id, track)| (*id, track.health.terminal || track.health.quarantined))
            .collect();
        for (track_id, isolated) in stale {
            self.tracks.remove(&track_id);
            media_state_changed = true;
            if isolated {
                info!(
                    track_id,
                    "dropped isolated video track after its display left the view"
                );
            } else {
                info!(track_id, "removed video track");
                actions.push(SessionOutboundAction::Control(
                    ControlMessage::RemoveVideoTrack { track_id },
                ));
            }
        }

        for (display_id, target) in desired {
            let Some(disp) = self.virtual_display.find_display(display_id).cloned() else {
                continue;
            };
            if let Some((track_id, track)) = self
                .tracks
                .iter_mut()
                .find(|(_, track)| track.display_id == display_id)
            {
                let track_id = *track_id;
                if track.target != target {
                    track.target = target;
                    media_state_changed = true;
                }
                // Terminal encoder failures are permanent: never retry or rebuild the track.
                if track.health.terminal {
                    continue;
                }
                let curr_cfg = track.encoder.config();
                if curr_cfg.width != disp.width || curr_cfg.height != disp.height {
                    // A new track configuration is an explicit opportunity to retry a quarantined backend.
                    media_state_changed = true;
                    let was_quarantined = track.health.quarantined;
                    let resized_cfg = NvencSessionConfig::negotiate(
                        &self.gpu_profile,
                        &self.client_caps,
                        self.config.default_quality,
                        disp.width,
                        disp.height,
                        self.config.target_fps,
                        self.config.max_bitrate_kbps,
                    );
                    if let Err(err) = track.encoder.reconfigure(resized_cfg) {
                        if err.is_terminal() {
                            let detail = err.to_string();
                            track
                                .health
                                .record_terminal_failure(Duration::ZERO, &detail);
                            warn!(
                                track_id,
                                display_id,
                                "video track quarantined after terminal encoder reconfigure failure: {detail}"
                            );
                            if !was_quarantined {
                                actions.push(SessionOutboundAction::Control(
                                    ControlMessage::RemoveVideoTrack { track_id },
                                ));
                            }
                            continue;
                        }
                        if was_quarantined {
                            // Retrying an isolated track must not take down healthy tracks or the session.
                            warn!(
                                track_id,
                                display_id,
                                "video track reconfigure failed while quarantined; keeping track isolated: {err}"
                            );
                            continue;
                        }
                        tracing::error!(
                            track_id,
                            display_id,
                            "video track reconfigure failed: {err}"
                        );
                        return Self::track_backend_failure(format!(
                            "host capture/encode failed: video track {track_id} reconfigure failed: {err}"
                        ));
                    }
                    if self.d3d11_device.is_some() && !track.encoder.is_hardware() {
                        tracing::error!(
                            track_id,
                            display_id,
                            "reconfigured video track is not backed by the hardware NVENC encoder"
                        );
                        if was_quarantined {
                            warn!(
                                track_id,
                                display_id,
                                "isolated video track is not hardware-encoded after reconfigure; keeping it isolated"
                            );
                            continue;
                        }
                        return Self::track_backend_failure(format!(
                            "host capture/encode failed: video track {track_id} is not hardware-encoded after reconfigure"
                        ));
                    }
                    if let Some(reason) =
                        undecodable_h264_420_reason(track_id, track.encoder.config())
                    {
                        track
                            .health
                            .record_terminal_failure(Duration::ZERO, &reason);
                        warn!(track_id, display_id, "{reason}");
                        if !was_quarantined {
                            actions.push(SessionOutboundAction::Control(
                                ControlMessage::RemoveVideoTrack { track_id },
                            ));
                        }
                        continue;
                    }
                    track.health = TrackHealth::default();
                    track.incomplete_recovery_attempts = 0;
                }
                // Quarantined tracks that were not reconfigured stay isolated and are skipped by
                // the announcement loop below; the client already received RemoveVideoTrack.
                continue;
            }
            let Some(track_id) = self.allocate_track_id() else {
                return Self::track_backend_failure(
                    "host capture/encode failed: video track ID space exhausted".into(),
                );
            };
            let cfg = NvencSessionConfig::negotiate(
                &self.gpu_profile,
                &self.client_caps,
                self.config.default_quality,
                disp.width,
                disp.height,
                self.config.target_fps,
                self.config.max_bitrate_kbps,
            );
            let allow_synthetic_test = self.d3d11_device.is_none();
            let encoder = match create_best_encoder_checked(
                cfg.clone(),
                self.d3d11_device.unwrap_or(std::ptr::null_mut()),
                allow_synthetic_test,
            ) {
                Ok(encoder) if allow_synthetic_test || encoder.is_hardware() => encoder,
                Ok(encoder) => {
                    let reason = format!(
                        "host capture/encode failed: video track {display_id} encoder {} is not hardware-encoded",
                        encoder.backend_name()
                    );
                    tracing::error!(track_id, display_id, "{reason}");
                    return Self::track_backend_failure(reason);
                }
                Err(err) => {
                    let reason = format!(
                        "host capture/encode failed: video track {display_id} hardware encoder unavailable: {err}"
                    );
                    tracing::error!(track_id, display_id, "{reason}");
                    return Self::track_backend_failure(reason);
                }
            };
            let actual_cfg = encoder.config().clone();
            info!(
                track_id,
                display_id,
                backend = encoder.backend_name(),
                codec = ?cfg.codec,
                actual_codec = ?actual_cfg.codec,
                chroma = ?cfg.chroma,
                actual_chroma = ?actual_cfg.chroma,
                requested_quality_mode = ?cfg.requested_quality_mode,
                actual_quality_mode = ?actual_cfg.quality_mode,
                degradation_reason = actual_cfg.degradation_reason,
                width = disp.width,
                height = disp.height,
                "created video track"
            );
            if actual_cfg.codec != cfg.codec
                || actual_cfg.chroma != cfg.chroma
                || actual_cfg.quality_mode != cfg.quality_mode
            {
                warn!(
                    track_id,
                    display_id,
                    requested_codec = ?cfg.codec,
                    actual_codec = ?actual_cfg.codec,
                    requested_chroma = ?cfg.chroma,
                    actual_chroma = ?actual_cfg.chroma,
                    requested_quality_mode = ?cfg.requested_quality_mode,
                    actual_quality_mode = ?actual_cfg.quality_mode,
                    degradation_reason = actual_cfg.degradation_reason,
                    "video track encoder created with a degraded configuration; announcing actual configuration"
                );
            }
            let mut health = TrackHealth::default();
            if let Some(reason) = undecodable_h264_420_reason(track_id, &actual_cfg) {
                health.record_terminal_failure(Duration::ZERO, &reason);
                warn!(track_id, display_id, "{reason}");
                actions.push(SessionOutboundAction::Control(
                    ControlMessage::RemoveVideoTrack { track_id },
                ));
            }
            media_state_changed = true;
            self.tracks.insert(
                track_id,
                TrackState {
                    display_id,
                    target,
                    encoder,
                    health,
                    recovery_pending: false,
                    keyframe_requested: false,
                    incomplete_recovery_attempts: 0,
                },
            );
        }

        // Terminal and quarantined tracks were removed at the client; never re-announce them.
        actions.extend(
            self.tracks
                .iter()
                .filter(|(_, track)| !track.health.terminal && !track.health.quarantined)
                .map(|(track_id, track)| {
                    SessionOutboundAction::Control(Self::video_track_config_message(
                        *track_id,
                        track.display_id,
                        track.encoder.config(),
                    ))
                }),
        );
        // A topology or view-driven track change makes queued frames and cached shards
        // from the previous layout stale even when the caller did not explicitly switch.
        if invalidate_track_changes && media_state_changed && had_tracks {
            self.invalidate_media_state();
        }
        actions
    }

    /// Builds the `ConfigureVideoTrack` announcement for one track from the actual encoder
    /// configuration so re-announcements carry the same field semantics as track creation.
    fn video_track_config_message(
        track_id: u16,
        display_id: u32,
        cfg: &NvencSessionConfig,
    ) -> ControlMessage {
        ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
            track_id,
            target_id: display_id as u64,
            codec: cfg.codec,
            chroma: cfg.chroma,
            bit_depth: cfg.bit_depth,
            quality_mode: cfg.quality_mode,
            width: cfg.width,
            height: cfg.height,
            target_fps: cfg.target_fps,
            max_bitrate_kbps: cfg.max_bitrate_kbps,
            intra_refresh: cfg.intra_refresh,
        })
    }

    /// Builds the outbound actions that fail a session with a concrete encoder error instead of
    /// streaming a non-decodable synthetic test bitstream. Every host-failure termination reason
    /// carries the `host capture/encode failed: ` prefix clients use to distinguish host faults
    /// from authentication rejections.
    fn track_backend_failure(reason: String) -> Vec<SessionOutboundAction> {
        let reason = if reason.starts_with("host capture/encode failed: ") {
            reason
        } else {
            format!("host capture/encode failed: {reason}")
        };
        vec![
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                host_gpu_name: String::new(),
                topology: None,
            }),
            SessionOutboundAction::CloseSession,
        ]
    }

    /// Creates the production platform-native session engine (DXGI/WGC + NVENC + WASAPI on
    /// Windows).
    ///
    /// On Windows it opens the primary DXGI/WGC capture backend, derives the GPU capability
    /// profile from the first adapter name, applies probed NVENC driver caps and attaches WASAPI
    /// capture. The initial tracks must be backed by the hardware NVENC encoder: when DXGI capture
    /// or the hardware encoder is unavailable this returns a concrete error instead of falling
    /// back to synthetic capture or synthetic test bitstreams. Explicit test mode goes through
    /// [`Self::new_synthetic_rtx5070ti`] or [`Self::new`] with no D3D11 device.
    pub fn new_platform_best(config: HostConfig) -> Result<Self, HostError> {
        #[cfg(windows)]
        {
            use crate::capture_dxgi_wgc::windows_dxgi::DxgiWgcCaptureBackend;
            use windows::core::Interface;

            if let Some(guidance) =
                rdp_platform_best_rejection(crate::capture_dxgi_wgc::is_remote_desktop_session())
            {
                return Err(HostError::Capture(CaptureError::InitFailed(
                    guidance.to_string(),
                )));
            }

            let dxgi = DxgiWgcCaptureBackend::new(0)?;
            let topo = dxgi.enumerate_displays()?;
            if topo.displays.is_empty() {
                return Err(HostError::Encoder(EncoderError::InvalidConfig(
                    "hardware NVENC encoder unavailable: DXGI reported no displays".into(),
                )));
            }
            let gpu_name = topo
                .displays
                .first()
                .map(|d| d.gpu_adapter_name.clone())
                .unwrap_or_else(|| "NVIDIA GeForce RTX 5070 Ti".into());
            let mut gpu = GpuCapabilityProfile::detect_from_adapter_name(&gpu_name);
            let raw_dev = dxgi.d3d11_device().as_raw();
            if let Some(caps) = probe_nvenc_driver_caps(raw_dev) {
                info!(?caps, "probed NVENC driver capabilities");
                gpu.apply_driver_caps(&caps);
            }
            let audio = create_best_audio_capturer(AudioCaptureConfig::default());
            // One track, with its own encoder, is created per active display in `new`.
            let engine = Self::new(config, Box::new(dxgi), audio, gpu, Some(raw_dev))?;
            if !engine.all_tracks_hardware() {
                return Err(HostError::Encoder(EncoderError::InvalidConfig(
                    "hardware NVENC encoder unavailable: no hardware-encoded track was created"
                        .into(),
                )));
            }
            return Ok(engine);
        }
        #[cfg(not(windows))]
        {
            let _ = config;
            Err(HostError::Encoder(EncoderError::InvalidConfig(
                "hardware NVENC encoder unavailable on this platform".into(),
            )))
        }
    }

    /// Returns whether both the password check and the initial view selection succeeded.
    pub fn is_authenticated(&self) -> bool {
        self.password_verified && self.initial_mode_accepted
    }

    /// Whether the session may run periodic media ticks, including capability-wait timeout ticks.
    fn media_session_active(&self) -> bool {
        self.is_authenticated() && !self.application_capture_rejected
    }

    fn waiting_for_client_codec_caps(&self) -> bool {
        matches!(
            self.codec_negotiation,
            ClientCodecNegotiationState::WaitingForCapabilities { .. }
                | ClientCodecNegotiationState::WaitingForV2 { .. }
        )
    }

    fn can_stream(&self) -> bool {
        self.media_session_active() && !self.waiting_for_client_codec_caps()
    }

    /// Periodic media-tick entry with an explicit clock for deterministic capability-wait tests.
    /// No capabilities selects defaults at CAPS_WAIT; applied legacy caps start at CAPS_V2_GRACE.
    fn poll_client_codec_caps_wait_at(&mut self, now: Instant) -> Vec<SessionOutboundAction> {
        let deadline = match self.codec_negotiation {
            ClientCodecNegotiationState::WaitingForCapabilities { deadline }
            | ClientCodecNegotiationState::WaitingForV2 { deadline } => deadline,
            ClientCodecNegotiationState::Inactive | ClientCodecNegotiationState::Ready => {
                return Vec::new();
            }
        };
        if now < deadline {
            return Vec::new();
        }
        let waited_for_v2 = matches!(
            self.codec_negotiation,
            ClientCodecNegotiationState::WaitingForV2 { .. }
        );
        self.codec_negotiation = ClientCodecNegotiationState::Ready;
        info!(
            waited_for_v2,
            "client codec negotiation wait expired; announcing the currently negotiated tracks"
        );
        if waited_for_v2 {
            // Legacy capabilities were only candidates during the V2 grace. Apply them now that
            // negotiation has settled, before any track can produce media.
            match self.apply_client_codec_caps(self.client_caps.clone()) {
                Ok(actions) => actions,
                Err(err) => {
                    warn!("failed to apply codec capabilities after the V2 grace: {err}");
                    Self::track_backend_failure(format!(
                        "host capture/encode failed while applying settled codec capabilities: {err}"
                    ))
                }
            }
        } else {
            self.ensure_tracks()
        }
    }

    /// Advances the media epoch, swaps in an empty retransmit cache and resets reference chains.
    ///
    /// Queued frames, direct cursor/audio sends and cached shards from the previous view,
    /// track layout or codec are fenced off. A blocking FEC job only keeps the old cache handle,
    /// so even reused track/frame IDs cannot expose its shards through a later NACK. Every healthy
    /// surviving track emits an independent keyframe before it can resume a predicted-frame chain.
    fn invalidate_media_state(&mut self) {
        self.media.epoch.fetch_add(1, Ordering::AcqRel);
        self.retransmit_cache = Arc::new(Mutex::new(OutboundShardRetransmitCache::new(
            self.config.retransmit_cache_size,
        )));
        for track in self.tracks.values_mut() {
            // A new generation or encoder configuration supersedes any older explicit request
            // and resets the incomplete-recovery budget for every track, including isolated and
            // terminal ones, so a later reconfigure starts a full new attempt budget.
            track.keyframe_requested = false;
            track.incomplete_recovery_attempts = 0;
            if !track.health.quarantined {
                track.recovery_pending = true;
                track.encoder.force_keyframe();
            }
        }
    }

    /// Returns true only for a non-empty batch whose relevant substreams are all keyframes.
    ///
    /// Dual-NV12 needs both substream 0 and 1 present and keyed before recovery may complete; a
    /// partial or predicted batch can never be the first decodable frame of the new epoch.
    fn is_complete_keyframe_recovery_batch(frames: &[EncodedFrameOutput], dual_nv12: bool) -> bool {
        if frames.is_empty() || !frames.iter().all(|frame| frame.is_keyframe) {
            return false;
        }
        if dual_nv12 {
            [0u8, 1u8].into_iter().all(|substream_id| {
                frames
                    .iter()
                    .any(|frame| frame.substream_id == substream_id)
            })
        } else {
            true
        }
    }

    fn reject_application_capture(&mut self) -> Vec<SessionOutboundAction> {
        self.invalidate_media_state();
        self.application_capture_rejected = true;
        self.mapped_display_ids = None;
        self.ensure_tracks_with_invalidation(false)
    }

    /// Binds the signaling session ID used in salted password proofs.
    ///
    /// Called by the peer-session runner before any client control message is processed. While
    /// the ID is `0`, salted and unsalted proofs are both accepted.
    pub fn set_session_id(&mut self, session_id: u64) {
        self.session_id = session_id;
        self.initial_mode_accepted = false;
        self.codec_negotiation = ClientCodecNegotiationState::Inactive;
    }

    /// Returns the bound signaling session ID (`0` when unbound).
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Updates the observed peer source used for authentication rate limiting.
    fn set_auth_peer_source(&mut self, source: AuthPeerSource) {
        self.auth_peer_source = source;
    }

    /// Explicitly opts into accepting legacy unsalted `SHA256(password)` proofs even when a non-zero
    /// `session_id` is bound (disabled by default to defeat cross-session proof replay).
    pub fn set_allow_unsalted_auth(&mut self, allow: bool) {
        self.allow_unsalted_auth = allow;
    }

    /// Session-relative monotonic presentation clock in microseconds (shared across all video tracks & WASAPI audio).
    ///
    /// Starts near `1` at `session_origin` elapsed time and never returns `0`.
    pub fn monotonic_pts_us(&self) -> u64 {
        self.session_origin.elapsed().as_micros().max(1) as u64
    }

    /// Returns the detected or synthetic GPU capability profile.
    pub fn gpu_profile(&self) -> &GpuCapabilityProfile {
        &self.gpu_profile
    }

    /// Returns the encoder of one video track, or `None` for an unknown track ID.
    pub fn track_encoder(&self, track_id: u16) -> Option<&dyn VideoEncoderBackend> {
        self.tracks.get(&track_id).map(|t| t.encoder.as_ref())
    }

    /// Drains per-track control messages produced by encoder fallback and failure paths.
    ///
    /// Production sessions enqueue these under the engine lock via
    /// [`Self::enqueue_pending_track_configs`]; this accessor remains for direct engine tests.
    pub fn take_pending_track_configs(&mut self) -> Vec<ControlMessage> {
        std::mem::take(&mut self.pending_track_configs)
    }

    /// Drains pending per-track notifications directly into the reliable control FIFO.
    ///
    /// The caller must hold the engine lock so track state changes and their control
    /// notifications enter the FIFO in one critical section.
    fn enqueue_pending_track_configs(
        &mut self,
        control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
    ) {
        for config in std::mem::take(&mut self.pending_track_configs) {
            let _ = control_tx.send(EgressItem::Control(config));
        }
    }

    /// Captures one video-only tick and enqueues its track notifications before returning.
    ///
    /// The caller holds the engine lock, so notifications produced by this capture enter the
    /// reliable control FIFO in the same critical section as the underlying track state change.
    fn capture_and_enqueue_video_only(
        &mut self,
        media: &MediaGate,
        control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
    ) -> Result<
        (
            u64,
            Arc<Mutex<OutboundShardRetransmitCache>>,
            RawMediaTick,
            bool,
        ),
        HostError,
    > {
        let negotiation_epoch = media.current();
        let negotiation_actions = self.poll_client_codec_caps_wait_at(Instant::now());
        if negotiation_epoch != media.current() {
            let _ = control_tx.send(EgressItem::MediaBarrier);
        }
        let (_, close_session) = enqueue_control_actions(negotiation_actions, control_tx);
        if close_session {
            return Ok((
                media.current(),
                self.retransmit_cache(),
                RawMediaTick::default(),
                true,
            ));
        }

        let before_epoch = media.current();
        let result = self.capture_and_encode_video_only();
        if before_epoch != media.current() {
            // Drain any direct send that started under the revoked epoch before delivering Remove.
            let _ = control_tx.send(EgressItem::MediaBarrier);
        }
        // Also flush notifications on the terminal error path so removal notifications precede
        // any terminal rejection queued after the lock is released.
        self.enqueue_pending_track_configs(control_tx);
        let raw = result?;
        Ok((media.current(), self.retransmit_cache(), raw, false))
    }

    /// Allocates the next session-unique track ID without reusing previously removed IDs.
    fn allocate_track_id(&mut self) -> Option<u16> {
        let track_id = u16::try_from(self.next_track_id).ok()?;
        self.next_track_id = self.next_track_id.saturating_add(1);
        Some(track_id)
    }

    /// Returns all active video track IDs in ascending order.
    pub fn track_ids(&self) -> Vec<u16> {
        self.tracks.keys().copied().collect()
    }

    /// True when every active track is encoded by the GPU hardware encoder.
    ///
    /// Returns `false` when there are no active tracks.
    pub fn all_tracks_hardware(&self) -> bool {
        !self.tracks.is_empty() && self.tracks.values().all(|t| t.encoder.is_hardware())
    }

    /// Runs on the control loop, independent of streaming. Do not reconfigure tracks when
    /// only the privacy flag changes. A command already queued its topology before this call.
    fn poll_privacy_updates(&mut self, now: Instant) -> Vec<ControlMessage> {
        if !self.is_authenticated() {
            return Vec::new();
        }
        let blank = self.virtual_display.topology().privacy_blank_screen;
        let Some((active, curtain_monitors, physical_input_blocked, local_speakers_muted)) =
            self.virtual_display.poll_privacy_report(now)
        else {
            return Vec::new();
        };
        let mut filtered = self.virtual_display.topology().clone();
        filtered
            .displays
            .retain(|display| !self.excluded_display_ids.contains(&display.display_id));
        let mut updates = Vec::new();
        if blank != filtered.privacy_blank_screen {
            updates.push(ControlMessage::DisplayTopologyChanged(filtered));
        }
        updates.push(ControlMessage::PrivacyModeStatus {
            active,
            curtain_monitors,
            physical_input_blocked,
            local_speakers_muted,
        });
        updates
    }

    /// Reconciles one off-lock physical display-topology observation for an authenticated session.
    ///
    /// The caller refreshes the OS topology outside the engine lock. An unauthenticated
    /// session, a failed read, or an incomplete snapshot keeps the previous topology and clears
    /// any pending confirmation. A complete observation whose physical projection changed is
    /// held as pending until a second consecutive complete observation agrees; only then is the
    /// controller's physical-only commit applied, preserving privacy blanking, Seamless sandbox
    /// markers and every IDD lifecycle state. The confirmed change queues
    /// `DisplayTopologyChanged` and reconciles tracks through `ensure_tracks` (including its
    /// codec-capability barrier).
    #[cfg(test)]
    fn poll_physical_topology_updates(
        &mut self,
        observation: Result<PhysicalTopologyRefresh, CaptureError>,
    ) -> Vec<SessionOutboundAction> {
        self.poll_physical_topology_observation(observation.map(Into::into))
    }

    fn note_physical_topology_degradation(&mut self, detail: &str) {
        let now = Instant::now();
        if self
            .last_physical_degradation_warning
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(5))
        {
            self.last_physical_degradation_warning = Some(now);
            warn!("{detail}");
        } else {
            debug!("{detail}");
        }
    }

    /// Reconciles one read-only observation and commits capture bindings only after confirmation.
    fn poll_physical_topology_observation(
        &mut self,
        observation: Result<PhysicalTopologyObservation, CaptureError>,
    ) -> Vec<SessionOutboundAction> {
        if !self.is_authenticated() {
            return Vec::new();
        }
        let observation = match observation {
            Ok(observation) => observation,
            Err(err) => {
                self.pending_physical_topology = None;
                self.note_physical_topology_degradation(&format!(
                    "physical display topology poll failed; keeping previous topology: {err}"
                ));
                return Vec::new();
            }
        };
        if !observation.complete {
            // A partial snapshot may omit an output whose identity failed to resolve. Never treat
            // that omission as a removal, and never resume a binding quarantined by an earlier poll.
            self.pending_physical_topology = None;
            self.note_physical_topology_degradation(
                "physical display topology poll returned a partial snapshot; keeping previous topology",
            );
            return Vec::new();
        }
        let observed = observation.topology.clone();
        let previous = self.virtual_display.topology().clone();
        let mut merged = merge_physical_topology(&previous, &observed);
        merged
            .displays
            .retain(|display| !self.excluded_display_ids.contains(&display.display_id));
        if !physical_display_topology_changed(&previous, &merged)
            && observation.changed_display_ids.is_empty()
        {
            self.pending_physical_topology = None;
            if !self.suspended_physical_displays.is_empty() {
                self.suspended_physical_displays.clear();
                self.input.mapper_mut().update_from_topology(&previous);
            }
            return Vec::new();
        }
        let observed_states = physical_display_states(&observed);
        let confirmed = self
            .pending_physical_topology
            .as_ref()
            .is_some_and(|pending| {
                physical_display_states(&pending.topology) == observed_states
                    && pending.identities == observation.identities
            });
        let observed_physical_ids: BTreeSet<u32> = observed
            .displays
            .iter()
            .filter(|display| !display.is_virtual_idd)
            .map(|display| display.display_id)
            .collect();
        let mut affected = observation.changed_display_ids.clone();
        for display in previous
            .displays
            .iter()
            .filter(|display| !display.is_virtual_idd)
        {
            if !observed_physical_ids.contains(&display.display_id) {
                affected.insert(display.display_id);
            }
        }
        if !confirmed {
            let new_suspension = affected
                .iter()
                .any(|display_id| !self.suspended_physical_displays.contains(display_id));
            self.suspended_physical_displays.extend(affected);
            if new_suspension {
                // Revoke already queued shards and reference chains as well as stopping new capture.
                self.invalidate_media_state();
            }
            if !self.suspended_physical_displays.is_empty() {
                // Revoke input immediately, but do not expose the candidate topology or new output
                // identities until the second consistent observation arrives.
                let mut paused = previous.clone();
                paused.displays.retain(|display| {
                    !self
                        .suspended_physical_displays
                        .contains(&display.display_id)
                });
                self.input.mapper_mut().update_from_topology(&paused);
            }
            self.pending_physical_topology = Some(observation);
            debug!(
                previous_displays = previous.displays.len(),
                pending_displays = observed_states.len(),
                suspended_displays = self.suspended_physical_displays.len(),
                "physical display topology changed; waiting for a second consistent poll"
            );
            return Vec::new();
        }

        // Never wait for a stalled enumeration while holding the engine lock. Keeping the candidate
        // and suspension in place makes a busy or stale commit retryable on the next poll.
        let commit_result = {
            let Some(mut capture) = self.capture.try_lock() else {
                warn!("physical observation commit deferred because capture is busy");
                return Vec::new();
            };
            capture.commit_physical_display_observation(observation.observation_id)
        };
        if let Err(err) = commit_result {
            warn!("failed to commit confirmed physical observation: {err}");
            return Vec::new();
        }
        self.pending_physical_topology = None;

        // A display ID can be reused by a different physical output. Remove every affected old
        // track so confirmation creates fresh track IDs instead of silently rebinding a decoder.
        let stale: Vec<(u16, bool)> = self
            .tracks
            .iter()
            .filter(|(_, track)| affected.contains(&track.display_id))
            .map(|(track_id, track)| (*track_id, track.health.terminal || track.health.quarantined))
            .collect();
        let mut actions = Vec::new();
        for (track_id, isolated) in stale {
            self.tracks.remove(&track_id);
            if !isolated {
                actions.push(SessionOutboundAction::Control(
                    ControlMessage::RemoveVideoTrack { track_id },
                ));
            }
        }
        self.invalidate_media_state();
        self.suspended_physical_displays.clear();
        info!(
            previous_displays = previous.displays.len(),
            next_displays = merged.displays.len(),
            "physical display topology changed; committing capture identities and new track generations"
        );
        self.virtual_display
            .commit_physical_display_topology(merged.clone());
        self.input.mapper_mut().update_from_topology(&merged);
        actions.push(SessionOutboundAction::Control(
            ControlMessage::DisplayTopologyChanged(merged),
        ));
        actions.extend(self.ensure_tracks_with_invalidation(false));
        actions
    }

    /// Returns the virtual-display controller that owns topology and IDD state.
    pub fn virtual_display(&self) -> &VirtualDisplayController {
        &self.virtual_display
    }

    /// Returns the Seamless RemoteApp controller.
    pub fn seamless(&self) -> &SeamlessAppController {
        &self.seamless
    }

    /// Returns the input injector for inspection or tests.
    pub fn input_injector(&self) -> &Win32InputInjector {
        &self.input
    }

    /// Returns the power manager.
    pub fn power_manager(&self) -> &PowerManager {
        &self.power
    }

    /// Returns the clipboard manager.
    pub fn clipboard_manager(&self) -> &WinClipboardManager {
        &self.clipboard
    }

    /// Returns the clipboard manager for direct configuration or inspection.
    pub fn clipboard_manager_mut(&mut self) -> &mut WinClipboardManager {
        &mut self.clipboard
    }

    /// Switches between isolated dry-run clipboard memory and real Win32 OS clipboard access.
    pub fn set_real_os_clipboard(&mut self, enabled: bool) {
        self.clipboard.set_dry_run(!enabled);
    }

    /// Returns the most recent clipboard payload written from the remote or polled locally.
    pub fn last_clipboard(&self) -> Option<&ClipboardPayload> {
        self.last_clipboard.as_ref()
    }

    /// Returns whether audio packet draining is currently enabled.
    pub fn is_audio_enabled(&self) -> bool {
        self.audio_enabled
    }

    /// Returns the capture target matching the current view mode, or `None` when the mode
    /// cannot be captured.
    ///
    /// Full-desktop mode targets the first active display (or display `0`). Seamless application
    /// capture is not implemented yet, so it never falls back to the seamless sandbox display or
    /// display `0`: doing so would stream the rest of the desktop under an application track.
    fn current_capture_target(&self) -> Option<CaptureTarget> {
        match &self.view_mode {
            SessionViewMode::FullDesktop { active_display_ids } => {
                Some(CaptureTarget::DesktopDisplay {
                    display_id: active_display_ids.first().copied().unwrap_or(0),
                })
            }
            SessionViewMode::SeamlessApp { .. } => None,
        }
    }

    /// Stores the newest client decoder capabilities and renegotiates every live track.
    ///
    /// Terminal and quarantined tracks are skipped; other tracks are reconfigured and their
    /// profiles are re-announced through `ensure_tracks`.
    fn apply_client_codec_caps(
        &mut self,
        caps: ClientCodecCaps,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        self.client_caps = caps;
        // Fence old media before the first encoder can change so every exit path, including a
        // partial multi-track reconfigure failure, advances the epoch and replaces the cache once.
        self.invalidate_media_state();
        let mut actions = Vec::new();
        // Apply the new capabilities to every existing track and re-announce the resulting
        // configuration so the client learns the new codec and chroma.
        let track_ids: Vec<u16> = self.tracks.keys().copied().collect();
        // Terminal and quarantined tracks stay isolated: a capability update must not
        // reconfigure an already-isolated track or turn a reconfigure failure into a
        // session-wide rejection that would also stop healthy tracks.
        for track_id in track_ids {
            if self.tracks[&track_id].health.terminal || self.tracks[&track_id].health.quarantined {
                debug!(
                    track_id,
                    "skipping codec renegotiation for a terminal or quarantined video track"
                );
                continue;
            }
            let curr = self.tracks[&track_id].encoder.config().clone();
            let negotiated = NvencSessionConfig::negotiate(
                &self.gpu_profile,
                &self.client_caps,
                self.config.default_quality,
                curr.width,
                curr.height,
                self.config.target_fps,
                self.config.max_bitrate_kbps,
            );
            info!(
                track_id,
                codec = ?negotiated.codec,
                chroma = ?negotiated.chroma,
                dual_nv12 = negotiated.dual_nv12_mode,
                requested_quality_mode = ?negotiated.requested_quality_mode,
                actual_quality_mode = ?negotiated.quality_mode,
                degradation_reason = negotiated.degradation_reason,
                "renegotiated NVENC profile from client codec capabilities"
            );
            if let Some(track) = self.tracks.get_mut(&track_id) {
                match track.encoder.reconfigure(negotiated) {
                    Ok(()) => {
                        if let Some(reason) =
                            undecodable_h264_420_reason(track_id, track.encoder.config())
                        {
                            track
                                .health
                                .record_terminal_failure(Duration::ZERO, &reason);
                            warn!(track_id, "{reason}");
                            actions.push(SessionOutboundAction::Control(
                                ControlMessage::RemoveVideoTrack { track_id },
                            ));
                        }
                    }
                    Err(err) if err.is_terminal() => {
                        let detail = err.to_string();
                        track
                            .health
                            .record_terminal_failure(Duration::ZERO, &detail);
                        warn!(
                            track_id,
                            "video track quarantined after terminal encoder reconfigure failure: {detail}"
                        );
                        actions.push(SessionOutboundAction::Control(
                            ControlMessage::RemoveVideoTrack { track_id },
                        ));
                    }
                    Err(err) => {
                        tracing::error!(track_id, "video track reconfigure failed: {err}");
                        return Ok(Self::track_backend_failure(format!(
                            "host capture/encode failed: video track {track_id} reconfigure failed: {err}"
                        )));
                    }
                }
            }
        }
        actions.extend(self.ensure_tracks_with_invalidation(false));
        Ok(actions)
    }

    /// Processes an inbound encrypted `ControlMessage` and returns immediate outbound replies/retransmits.
    ///
    /// Control messages that require an authenticated session are dropped with an empty action
    /// list until `Authenticate` succeeds. Authentication compares the client's SHA-256 proof
    /// against the salted (and, when allowed, unsalted) password digests in constant time and
    /// answers with `AuthResult`; `host_gpu_name` carries the `DisplayReconcileV1` capability
    /// suffix and the `;caps=420v2` `ClientCodecCapabilitiesV2` suffix so clients know they may
    /// send `ReconcileClientDisplays` and per-codec 4:2:0 capability feedback.
    ///
    /// Video feedback becomes shard retransmits, reference-frame invalidation, keyframe requests
    /// or encoder renegotiation, and virtual-display commands update topology, privacy state and
    /// mapping reports. For `ReconcileClientDisplays` on a real capture backend the OS topology
    /// is re-read and revalidated before the report is queued; a failed reconciliation returns a
    /// report whose entries are all failed instead of aborting the session.
    ///
    /// # Errors
    ///
    /// Returns an error when an encoder cannot be reconfigured, a non-reconciliation
    /// virtual-display command fails, input injection fails or a power command fails.
    pub fn handle_control_message(
        &mut self,
        msg: ControlMessage,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        self.handle_control_message_at(msg, Instant::now())
    }

    /// Same as [`Self::handle_control_message`] with an explicit clock for the authentication
    /// throttle, so tests can advance time without sleeping.
    ///
    /// Ordering rule: before handling any new control message, retry the single deferred
    /// order-sensitive queue. If earlier commands are still blocked and the new message is
    /// order-sensitive, enqueue (or coalesce) it behind them in that single bounded FIFO instead
    /// of letting it overtake them.
    pub(crate) fn handle_control_message_at(
        &mut self,
        msg: ControlMessage,
        now: Instant,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        let mut actions = self.retry_deferred_idd_command()?;
        if actions
            .iter()
            .any(|action| matches!(action, SessionOutboundAction::CloseSession))
        {
            return Ok(actions);
        }
        if self.has_deferred_control() && is_order_sensitive_control_message(&msg) {
            let auth_peer_source = self.auth_peer_source;
            actions.extend(self.defer_order_sensitive_control(msg, auth_peer_source));
            return Ok(actions);
        }
        actions.extend(self.handle_control_message_inner(msg, now)?);
        Ok(actions)
    }

    /// Handles one control message directly without retrying or enqueueing the deferred IDD FIFO.
    fn handle_control_message_inner(
        &mut self,
        msg: ControlMessage,
        now: Instant,
    ) -> Result<Vec<SessionOutboundAction>, HostError> {
        // Commands that mutate host state are never executed before authentication.
        if msg.requires_authenticated_session() && !self.is_authenticated() {
            warn!(?msg, "rejecting unauthenticated control command");
            return Ok(Vec::new());
        }

        let mut actions = Vec::new();

        match msg {
            ControlMessage::Ping { client_send_us } => {
                let host_recv_us = now_us();
                actions.push(SessionOutboundAction::Control(ControlMessage::Pong {
                    client_send_us,
                    host_recv_us,
                }));
            }
            ControlMessage::Pong { .. } => {}
            ControlMessage::Authenticate {
                device_id,
                password_proof_sha256,
                requested_mode,
            } => {
                // Keep the per-session retry budget, but never gate on the self-reported
                // `device_id`: only the observed direct source IP and the process-wide global
                // bucket can throttle attempts. A correct password is accepted unless this
                // session itself exhausted its retry budget or a source/global backoff is
                // active, and a successful auth clears the source + global accounting.
                let session_limit_reached =
                    self.session_auth_failures >= AUTH_MAX_FAILURES_PER_SESSION;
                let passwordless = self.config.effective_access_password().is_none();
                let mut rate_limited: Option<Duration> = None;
                let mut failure_outcome = AuthFailureOutcome::default();

                // Hold the throttle lock across gate-check, proof verification and accounting so
                // concurrent session tasks cannot race past the same failure budget.
                let throttle = Arc::clone(&self.auth_throttle);
                let mut throttle = throttle.lock();
                let accepted = if passwordless {
                    true
                } else if session_limit_reached {
                    false
                } else if let Some(remaining) = throttle.gate_remaining(self.auth_peer_source, now)
                {
                    rate_limited = Some(remaining);
                    false
                } else {
                    // Salted proofs bind the password to this session ID; the legacy unsalted
                    // proof is accepted only while the session is unbound or explicitly opted in.
                    let expected_pw = self
                        .config
                        .effective_access_password()
                        .expect("passwordless hosts are handled above");
                    let salted = compute_salted_password_proof_sha256(expected_pw, self.session_id);
                    let unsalted = compute_password_proof_sha256(expected_pw);
                    let match_salted = constant_time_eq_32(&password_proof_sha256, &salted);
                    let match_unsalted = constant_time_eq_32(&password_proof_sha256, &unsalted);
                    let matches = if self.session_id == 0 || self.allow_unsalted_auth {
                        match_salted | match_unsalted
                    } else {
                        match_salted
                    };
                    if matches {
                        true
                    } else {
                        failure_outcome = throttle.record_failure(self.auth_peer_source, now);
                        self.session_auth_failures = self.session_auth_failures.saturating_add(1);
                        false
                    }
                };
                // Application window capture is not implemented yet; reject the request instead
                // of accepting the session and streaming a desktop display in its place.
                self.password_verified = accepted;
                let unsupported_mode =
                    accepted && matches!(&requested_mode, SessionViewMode::SeamlessApp { .. });
                let accepted = accepted && !unsupported_mode;
                if accepted {
                    self.session_auth_failures = 0;
                    throttle.record_success(self.auth_peer_source);
                    self.view_mode = requested_mode;
                    self.application_capture_rejected = false;
                    info!(peer = %device_id, gpu = %self.gpu_profile.adapter_name, "client authenticated");
                }
                drop(throttle);
                let reason = if unsupported_mode {
                    warn!(
                        peer = %device_id,
                        "client authentication rejected: seamless application capture is not implemented"
                    );
                    SEAMLESS_APP_UNSUPPORTED_REASON.to_string()
                } else if accepted {
                    "authenticated".to_string()
                } else if session_limit_reached {
                    warn!(
                        peer = %device_id,
                        failures = self.session_auth_failures,
                        "client authentication rejected: per-session retry limit reached"
                    );
                    AUTH_LOCKED_REASON.to_string()
                } else if let Some(remaining) = rate_limited {
                    warn!(
                        peer = %device_id,
                        peer_source = ?self.auth_peer_source,
                        retry_after_secs = remaining.as_secs().max(1),
                        "client authentication rejected: throttled by source/global auth bucket"
                    );
                    AUTH_LOCKED_REASON.to_string()
                } else {
                    warn!(
                        peer = %device_id,
                        peer_source = ?self.auth_peer_source,
                        failures = self.session_auth_failures,
                        source_locked = failure_outcome.source_locked,
                        global_locked = failure_outcome.global_locked,
                        "client authentication rejected: invalid password proof"
                    );
                    if self.session_auth_failures >= AUTH_MAX_FAILURES_PER_SESSION {
                        AUTH_LOCKED_REASON.to_string()
                    } else {
                        "invalid access password".to_string()
                    }
                };
                self.initial_mode_accepted = accepted;
                self.codec_negotiation = if accepted {
                    ClientCodecNegotiationState::WaitingForCapabilities {
                        deadline: now + CAPS_WAIT,
                    }
                } else {
                    ClientCodecNegotiationState::Inactive
                };
                // Advertise DisplayReconcileV1 and ClientCodecCapabilitiesV2 in the GPU name field.
                actions.push(SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted,
                    reason,
                    host_gpu_name: prismadesk_proto::with_host_capabilities(
                        &self.gpu_profile.adapter_name,
                        true,
                    ),
                    topology: if accepted {
                        let mut topology = self.virtual_display.topology().clone();
                        topology
                            .displays
                            .retain(|display| !self.excluded_display_ids.contains(&display.display_id));
                        Some(topology)
                    } else {
                        None
                    },
                }));
                // Keep the prebuilt encoders idle and unannounced until either capability variant
                // arrives or the periodic media tick reaches CAPS_WAIT.
                if !accepted {
                    if unsupported_mode {
                        actions.extend(self.reject_application_capture());
                    }
                    // A rejected authentication ends the session: the runner flushes the
                    // AuthResult above and tears the transport down instead of reading more.
                    actions.push(SessionOutboundAction::CloseSession);
                }
            }
            ControlMessage::ConfigureVideoTrack(track_cfg) => {
                let track_id = track_cfg.track_id;
                if self.waiting_for_client_codec_caps() {
                    debug!(
                        track_id,
                        "ignoring explicit track configuration while waiting for codec capabilities"
                    );
                    return Ok(actions);
                }
                let allow_h264_fallback =
                    self.client_caps.supports_420.map_or(true, |caps| caps.h264);
                let explicit_rejection = explicit_video_track_config_rejection_reason(
                    track_id,
                    &track_cfg,
                    &self.gpu_profile,
                    &self.client_caps,
                )
                .or_else(|| {
                    // Defense in depth on the reconfigure path: never rebuild the encoder for a
                    // HEVC 4:2:0 configuration the host GPU is not confirmed to encode.
                    hevc_420_host_capability_rejection_reason(
                        track_id,
                        &track_cfg,
                        &self.gpu_profile,
                    )
                });
                let mut media_state_changed = false;
                if let Some(track) = self.tracks.get_mut(&track_id) {
                    if track.health.terminal {
                        debug!(
                            track_id,
                            "ignoring ConfigureVideoTrack for a terminal video track"
                        );
                    } else if let Some(reason) = explicit_rejection {
                        let was_quarantined = track.health.quarantined;
                        track
                            .health
                            .record_terminal_failure(Duration::ZERO, &reason);
                        warn!(track_id, "{reason}");
                        if !was_quarantined {
                            actions.push(SessionOutboundAction::Control(
                                ControlMessage::RemoveVideoTrack { track_id },
                            ));
                        }
                        media_state_changed = true;
                    } else {
                        let was_quarantined = track.health.quarantined;
                        let previous_config = track.encoder.config().clone();
                        let mut nvenc_cfg = NvencSessionConfig::from_track_config(&track_cfg);
                        // `from_track_config` cannot know the client decoder profile; enforce the
                        // negotiated H.264 capability so an explicit H.264 4:2:0 command cannot
                        // bypass the undecodable-stream guard.
                        nvenc_cfg.allow_h264_fallback = allow_h264_fallback;
                        match track.encoder.reconfigure(nvenc_cfg) {
                            Ok(()) => {
                                media_state_changed = true;
                                info!(
                                    track_id,
                                    codec = ?track_cfg.codec,
                                    chroma = ?track_cfg.chroma,
                                    quality = ?track_cfg.quality_mode,
                                    "reconfigured video track encoder"
                                );
                                if let Some(reason) =
                                    undecodable_h264_420_reason(track_id, track.encoder.config())
                                {
                                    track
                                        .health
                                        .record_terminal_failure(Duration::ZERO, &reason);
                                    warn!(track_id, "{reason}");
                                    if !was_quarantined {
                                        actions.push(SessionOutboundAction::Control(
                                            ControlMessage::RemoveVideoTrack { track_id },
                                        ));
                                    }
                                } else {
                                    let actual_config = track.encoder.config();
                                    let actual_announcement = Self::video_track_config_message(
                                        track_id,
                                        track.display_id,
                                        actual_config,
                                    );
                                    let differs_from_request = match &actual_announcement {
                                        ControlMessage::ConfigureVideoTrack(actual) => {
                                            actual != &track_cfg
                                        }
                                        _ => unreachable!(),
                                    };
                                    let config_changed =
                                        actual_config != &previous_config || differs_from_request;
                                    if was_quarantined {
                                        // Explicit configuration is the retry opportunity for an
                                        // isolated track; a successful reconfigure lifts quarantine
                                        // and starts a fresh incomplete-recovery budget.
                                        track.health = TrackHealth::default();
                                        track.incomplete_recovery_attempts = 0;
                                    }
                                    if was_quarantined || config_changed {
                                        // Reconfiguration may downgrade bit depth, quality or
                                        // intra-refresh. Announce every actual change, but never
                                        // repeat an identical configuration as a new generation.
                                        actions.push(SessionOutboundAction::Control(
                                            actual_announcement,
                                        ));
                                    }
                                }
                            }
                            Err(err) if err.is_terminal() => {
                                media_state_changed = true;
                                let detail = err.to_string();
                                track
                                    .health
                                    .record_terminal_failure(Duration::ZERO, &detail);
                                warn!(
                                    track_id,
                                    "video track quarantined after terminal encoder reconfigure failure: {detail}"
                                );
                                if !was_quarantined {
                                    actions.push(SessionOutboundAction::Control(
                                        ControlMessage::RemoveVideoTrack { track_id },
                                    ));
                                }
                            }
                            Err(err) if was_quarantined => {
                                // A quarantined track whose explicit reconfigure fails stays
                                // isolated: only that track is affected and the session plus healthy
                                // tracks keep running. The client already received its removal.
                                warn!(
                                    track_id,
                                    "video track reconfigure failed while quarantined; keeping track isolated: {err}"
                                );
                            }
                            Err(err) => {
                                tracing::error!(track_id, "video track reconfigure failed: {err}");
                                return Ok(Self::track_backend_failure(format!(
                                    "host capture/encode failed: video track {track_id} reconfigure failed: {err}"
                                )));
                            }
                        }
                    }
                } else {
                    debug!(
                        track_id,
                        "ignoring ConfigureVideoTrack for an unknown track"
                    );
                }
                if media_state_changed {
                    self.invalidate_media_state();
                }
            }
            ControlMessage::VideoFeedback(feedback) => match feedback {
                VideoFeedback::SelectiveNack {
                    track_id,
                    frame_id,
                    missing_shards,
                } => {
                    let found =
                        self.retransmit_cache
                            .lock()
                            .lookup(track_id, frame_id, &missing_shards);
                    debug!(
                        track_id,
                        frame_id,
                        requested = missing_shards.len(),
                        retransmitted = found.len(),
                        "handled SelectiveNack retransmission"
                    );
                    for shard in found {
                        actions.push(SessionOutboundAction::RetransmitShard(shard));
                    }
                }
                VideoFeedback::InvalidateReferenceFrame {
                    track_id,
                    damaged_frame_id,
                    last_good_frame_id,
                } => {
                    info!(
                        track_id,
                        damaged_frame_id,
                        last_good_frame_id,
                        "forwarding reference frame invalidation to NVENC"
                    );
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        track
                            .encoder
                            .invalidate_reference_frames(damaged_frame_id, last_good_frame_id)?;
                    }
                }
                VideoFeedback::SelectiveNackSubstream {
                    track_id,
                    substream_id,
                    frame_id,
                    missing_shards,
                } => {
                    let found =
                        self.retransmit_cache
                            .lock()
                            .lookup(track_id, frame_id, &missing_shards);
                    // The cache lookup is keyed by track and frame only; keep just the substream.
                    for shard in found {
                        if shard.header.substream_id == substream_id {
                            actions.push(SessionOutboundAction::RetransmitShard(shard));
                        }
                    }
                }
                VideoFeedback::RequestKeyframe { track_id } => {
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        track.recovery_pending = true;
                        track.keyframe_requested = true;
                        track.encoder.force_keyframe();
                    }
                }
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw,
                    supports_av1_444_hw,
                    supports_dual_nv12_shader,
                    supports_hdr10,
                    max_refresh_hz,
                } => {
                    if matches!(
                        self.codec_negotiation,
                        ClientCodecNegotiationState::WaitingForCapabilities { .. }
                    ) {
                        self.codec_negotiation = if host_advertises_client_codec_caps_v2() {
                            ClientCodecNegotiationState::WaitingForV2 {
                                deadline: now + CAPS_V2_GRACE,
                            }
                        } else {
                            ClientCodecNegotiationState::Ready
                        };
                    }
                    let caps = ClientCodecCaps {
                        supports_hevc_444_hw,
                        supports_av1_444_hw,
                        supports_dual_nv12_shader,
                        supports_hdr10,
                        max_refresh_hz,
                        supports_420: None,
                    };
                    // Duplicate legacy messages update only the candidate and never extend the
                    // original grace. Applying them early could quarantine a prebuilt track before
                    // V2 arrives; after Ready this is the normal renegotiation path.
                    self.client_caps = caps;
                    if self.waiting_for_client_codec_caps() {
                        debug!("recording legacy codec capabilities until the V2 grace expires");
                    } else {
                        actions.extend(self.apply_client_codec_caps(caps)?);
                    }
                }
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw,
                    supports_av1_444_hw,
                    supports_dual_nv12_shader,
                    supports_hdr10,
                    max_refresh_hz,
                    supports_420,
                } => {
                    // V2 settles either wait state immediately; after Ready this renegotiates.
                    self.codec_negotiation = ClientCodecNegotiationState::Ready;
                    actions.extend(self.apply_client_codec_caps(ClientCodecCaps {
                        supports_hevc_444_hw,
                        supports_av1_444_hw,
                        supports_dual_nv12_shader,
                        supports_hdr10,
                        max_refresh_hz,
                        supports_420: Some(supports_420),
                    })?);
                }
            },
            ControlMessage::SwitchViewMode(mode) => {
                info!(?mode, "switching host session view mode");
                if let SessionViewMode::SeamlessApp { app_id, .. } = &mode {
                    // Application window capture (WGC window, owned popup/dialog tree and
                    // process-isolated audio) is not implemented. Reject instead of falling back
                    // to a desktop or sandbox display, stop existing tracks and withhold audio
                    // until the peer explicitly asks for full desktop again.
                    warn!(app_id = %app_id, "rejecting unsupported seamless application view mode");
                    actions.extend(self.reject_application_capture());
                    actions.push(SessionOutboundAction::Control(
                        ControlMessage::SeamlessEvent(SeamlessWindowEvent::AppLaunchFailed {
                            app_id: app_id.clone(),
                            reason: SEAMLESS_APP_UNSUPPORTED_REASON.to_string(),
                        }),
                    ));
                    return Ok(actions);
                }
                // An explicit view-mode switch abandons any previous reconciliation selection.
                self.application_capture_rejected = false;
                self.mapped_display_ids = None;
                self.view_mode = mode;
                // Queued video and cached shards belong to the previous view; fence them before
                // the new track layout starts streaming.
                self.invalidate_media_state();
                self.request_audio_scope(AudioCaptureScope::SystemGlobal);
                actions.extend(self.ensure_tracks_with_invalidation(false));
            }
            ControlMessage::VirtualDisplay(cmd) => {
                let step = self.handle_virtual_display_command(cmd, false)?;
                match step {
                    ControlStep::Done(step_actions) => actions.extend(step_actions),
                    ControlStep::PendingIdd(_) => {
                        unreachable!("synchronous virtual-display command cannot stay pending")
                    }
                }
            }
            ControlMessage::SeamlessCommand(cmd) => {
                let step = self.handle_seamless_command(cmd, false)?;
                match step {
                    ControlStep::Done(step_actions) => actions.extend(step_actions),
                    ControlStep::PendingIdd(_) => {
                        unreachable!("synchronous seamless command cannot stay pending")
                    }
                }
            }
            ControlMessage::InputBatch(events) => {
                self.input.inject_batch(&events)?;
            }
            ControlMessage::Clipboard(payload) => {
                debug!("received remote clipboard synchronization payload");
                if let Err(err) = self.clipboard.write_payload(&payload) {
                    warn!("failed to synchronize remote clipboard to OS: {err}");
                }
                self.last_clipboard = Some(payload);
            }
            ControlMessage::ClipboardRequest { format } => {
                let from_os = self.clipboard.read_format(format).ok().flatten();
                // If the OS clipboard no longer holds this format, fall back to the last payload
                // exchanged in this session.
                let fallback = if from_os.is_none() {
                    match (&self.last_clipboard, format) {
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
                    }
                } else {
                    None
                };
                if let Some(payload) = from_os.or(fallback) {
                    actions.push(SessionOutboundAction::Control(ControlMessage::Clipboard(
                        payload,
                    )));
                }
            }
            ControlMessage::AudioConfig {
                enabled,
                codec,
                sample_rate_hz,
                channels,
            } => {
                if self.audio_enabled != enabled {
                    self.audio_enabled = enabled;
                    // Publish the new generation and flag under the engine lock; the backend
                    // transition runs on the audio lifecycle executor after the lock is released.
                    let epoch = self.media.advance_audio_epoch();
                    self.pending_audio_transitions
                        .push(PendingAudioTransition { epoch, enabled });
                    if self.audio_lifecycle.is_none() {
                        // Direct synchronous engine use has no executor; keep drain readiness in
                        // step with the flag so legacy synchronous callers keep working.
                        self.media.publish_audio_applied_epoch(epoch);
                    }
                }
                info!(
                    enabled,
                    ?codec,
                    sample_rate_hz,
                    channels,
                    "updated host audio streaming configuration"
                );
            }
            ControlMessage::Power(cmd) => {
                self.power.execute(cmd)?;
            }
            ControlMessage::PromoteTransport {
                new_tier,
                probe_token,
            } => {
                info!(
                    ?new_tier,
                    probe_token, "client notified transport promotion"
                );
            }
            ControlMessage::AuthResult { .. }
            | ControlMessage::RemoveVideoTrack { .. }
            | ControlMessage::DisplayTopologyChanged(_)
            | ControlMessage::DisplayMappingReport(_)
            | ControlMessage::PrivacyModeStatus { .. }
            | ControlMessage::SeamlessEvent(_)
            | ControlMessage::ClipboardOffer { .. }
            | ControlMessage::MediaSyncClock { .. } => {}
        }

        Ok(actions)
    }

    /// Drains all queued 48kHz stereo WASAPI audio packets (up to 16 per tick).
    ///
    /// Returns an empty list while audio is disabled and advances `last_audio_seq` to the
    /// sequence number of the last drained packet for the next `MediaSyncClock`.
    ///
    /// # Errors
    ///
    /// Returns an error when the audio backend fails to read packets.
    pub fn drain_audio_packets(&mut self) -> Result<Vec<AudioPacket>, HostError> {
        if !self.can_stream() || !self.audio_enabled || !self.media.audio_is_ready() {
            return Ok(Vec::new());
        }
        let packets = match self.audio.try_lock() {
            Some(mut audio) => audio.drain_packets()?,
            None => return Ok(Vec::new()),
        };
        self.record_drained_audio_packets(&packets);
        Ok(packets)
    }

    /// Polls the host OS clipboard for new local changes (suppressing echoes of remote writes)
    /// and returns `[ClipboardOffer, Clipboard]` messages when changed.
    ///
    /// Returns an empty list until the session is authenticated, and records the new payload as
    /// `last_clipboard` so a later `ClipboardRequest` can be served without the OS clipboard.
    pub fn poll_clipboard_updates(&mut self) -> Vec<ControlMessage> {
        if !self.is_authenticated() {
            return Vec::new();
        }
        let Some(change) = self.clipboard.poll_change() else {
            return Vec::new();
        };
        self.last_clipboard = Some(change.payload.clone());
        vec![
            ControlMessage::ClipboardOffer {
                sequence: change.sequence,
                formats: change.formats,
                byte_len: change.byte_len,
            },
            ControlMessage::Clipboard(change.payload),
        ]
    }

    /// Builds a periodic A/V clock correlation anchor tying the host's shared monotonic clock
    /// (`capture_pts_us`) to the latest video `frame_id` and `audio_sequence`.
    ///
    /// Returns `None` until the session is authenticated. The first non-quarantined track supplies
    /// the frame ID; with no healthy track the message reports `track_id = 1` and `video_frame_id = 0`.
    pub fn build_media_sync_clock(&self) -> Option<ControlMessage> {
        if !self.is_authenticated() {
            return None;
        }
        let (track_id, video_frame_id) = self
            .tracks
            .iter()
            .find(|(_, track)| !track.health.quarantined)
            .map(|(&tid, tr)| (tid, tr.encoder.last_frame_id()))
            .unwrap_or((1, 0));
        Some(ControlMessage::MediaSyncClock {
            host_monotonic_us: self.monotonic_pts_us(),
            track_id,
            video_frame_id,
            audio_sequence: self.last_audio_seq,
        })
    }

    /// Phase A (video + cursor + seamless diff only; used when `run_peer_session` drains audio on
    /// its dedicated 5ms high-priority timer).
    ///
    /// Leaves `RawMediaTick::audio` and `RawMediaTick::audio_packets` empty.
    ///
    /// # Errors
    ///
    /// Returns an error when capture or encoding fails.
    pub fn capture_and_encode_video_only(&mut self) -> Result<RawMediaTick, HostError> {
        self.capture_and_encode_inner(false)
    }

    /// Phase A: zero-copy capture -> GPU encode -> 0ms cursor fast-path -> WASAPI audio ->
    /// Seamless window diff. No FEC here, so the engine lock is held only for GPU work.
    ///
    /// # Errors
    ///
    /// Returns an error when capture, encoding or audio drain fails.
    pub fn capture_and_encode(&mut self) -> Result<RawMediaTick, HostError> {
        self.capture_and_encode_inner(true)
    }

    /// Shared implementation of Phase A; `include_audio` controls the audio drain.
    ///
    /// Every frame captured in one tick is stamped with the same `tick_pts_us` so all tracks
    /// share the audio/video clock. Seamless window diffs update the input mapper before they
    /// are returned.
    fn capture_and_encode_inner(&mut self, include_audio: bool) -> Result<RawMediaTick, HostError> {
        let mut out = RawMediaTick {
            fec_overhead_percent: self.config.fec_overhead_percent,
            ..RawMediaTick::default()
        };
        if !self.can_stream() {
            return Ok(out);
        }
        let tick_pts_us = self.monotonic_pts_us();

        let targets: Vec<(u16, CaptureTarget)> = self
            .tracks
            .iter()
            .filter(|(_, track)| !track.health.quarantined)
            .map(|(id, track)| (*id, track.target))
            .collect();
        // Multi-display (`N > 1`) and ultra-high-refresh (`> 120Hz`) use `timeout_ms = 0` on
        // `AcquireNextFrame` so idle secondary monitors return `WAIT_TIMEOUT` instantaneously
        // instead of stalling `1ms * N` inside DXGI every tick!
        let timeout_ms: u32 = if targets.len() > 1 || self.config.target_fps > 120 {
            0
        } else {
            1
        };
        let mut pending_configs: Vec<ControlMessage> = Vec::new();
        let mut newly_terminal_tracks: Vec<u16> = Vec::new();
        for (track_id, target) in targets {
            if self
                .tracks
                .get(&track_id)
                .is_some_and(|track| self.suspended_physical_displays.contains(&track.display_id))
            {
                continue;
            }
            if let Some(track) = self.tracks.get(&track_id) {
                if let Some(reason) = undecodable_h264_420_reason(track_id, track.encoder.config())
                {
                    let display_id = track.display_id;
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        track
                            .health
                            .record_terminal_failure(Duration::ZERO, &reason);
                    }
                    warn!(track_id, display_id, "{reason}");
                    newly_terminal_tracks.push(track_id);
                    continue;
                }
            }
            let surface_id = match target {
                CaptureTarget::DesktopDisplay { display_id } => display_id as u64,
                CaptureTarget::SeamlessWindow { hwnd, .. } => hwnd,
            };
            let started = Instant::now();
            // Keep one non-blocking guard through capture, last-frame recovery and cursor drain.
            // No path may release it and then wait to reacquire capture while holding the engine.
            let Some(mut capture) = self.capture.try_lock() else {
                debug!(
                    track_id,
                    "skipping media capture while topology enumeration owns capture"
                );
                continue;
            };
            if self.media.take_recovery_request(track_id)
                && let Some(track) = self.tracks.get_mut(&track_id)
            {
                track.recovery_pending = true;
                track.keyframe_requested = true;
            }
            let mut capture_result = capture.capture_next_frame(target, timeout_ms);
            if capture_result.as_ref().is_ok_and(Option::is_none)
                && self
                    .tracks
                    .get(&track_id)
                    .is_some_and(TrackState::needs_keyframe)
            {
                // A static desktop can still satisfy an IDR request from its last copied image.
                // Missing history leaves the request pending and follows the empty-tick path.
                if let Some(frame) = capture.last_captured_frame(target) {
                    capture_result = Ok(Some(frame));
                }
            }
            match capture_result {
                Ok(Some(mut frame)) => {
                    // All tracks sampled in one tick share the same presentation timestamp.
                    frame.capture_timestamp_us = tick_pts_us;
                    if let Some(cursor) = frame.cursor_update.clone() {
                        out.cursors.push(cursor);
                    }
                    let Some(track) = self.tracks.get_mut(&track_id) else {
                        continue;
                    };
                    let recovery_required = track.needs_keyframe();
                    if recovery_required {
                        // Re-arm on every attempt: hardware consumes `force_idr_next` before the
                        // encode can fail, so a previous failed attempt must not lose the request.
                        track.encoder.force_keyframe();
                    }
                    match track.encoder.encode_frame(&frame, false) {
                        Ok(encoded_frames) => {
                            if let Some(actual) = track.encoder.take_fallback_config() {
                                let display_id = track.display_id;
                                info!(
                                    track_id,
                                    display_id,
                                    requested_quality_mode = ?actual.requested_quality_mode,
                                    actual_quality_mode = ?actual.quality_mode,
                                    degradation_reason = actual.degradation_reason,
                                    codec = ?actual.codec,
                                    chroma = ?actual.chroma,
                                    "re-announcing video track configuration after encoder fallback"
                                );
                                pending_configs.push(Self::video_track_config_message(
                                    track_id, display_id, &actual,
                                ));
                            }
                            let dual_nv12 = track.encoder.config().dual_nv12_mode;
                            let complete_recovery = !recovery_required
                                || Self::is_complete_keyframe_recovery_batch(
                                    &encoded_frames,
                                    dual_nv12,
                                );
                            if complete_recovery && !encoded_frames.is_empty() {
                                // Only a real emitted batch clears failures and the explicit request.
                                track.health.record_success(started.elapsed());
                                track.recovery_pending = false;
                                track.keyframe_requested = false;
                                track.incomplete_recovery_attempts = 0;
                                for encoded in encoded_frames {
                                    out.frames.push(TrackFrame {
                                        track_id,
                                        frame: encoded,
                                    });
                                }
                            } else if recovery_required {
                                // Predicted, empty or partial output cannot complete recovery. Bound
                                // this forced-retry loop independently of transient error budgets.
                                track.incomplete_recovery_attempts =
                                    track.incomplete_recovery_attempts.saturating_add(1);
                                if track.incomplete_recovery_attempts
                                    >= MAX_INCOMPLETE_RECOVERY_ATTEMPTS
                                {
                                    let reason = format!(
                                        "forced keyframe recovery produced incomplete or empty output {MAX_INCOMPLETE_RECOVERY_ATTEMPTS} consecutive times while awaiting fence recovery"
                                    );
                                    Self::record_media_terminal_failure(
                                        track_id,
                                        track.display_id,
                                        &mut track.health,
                                        started.elapsed(),
                                        &reason,
                                    );
                                    newly_terminal_tracks.push(track_id);
                                } else {
                                    track.health.record_attempt(started.elapsed());
                                    debug!(
                                        track_id,
                                        attempts = track.incomplete_recovery_attempts,
                                        "discarding incomplete keyframe batch while awaiting fence recovery"
                                    );
                                }
                            } else {
                                track.health.record_attempt(started.elapsed());
                            }
                        }
                        Err(err) => {
                            if err.is_terminal() {
                                Self::record_media_terminal_failure(
                                    track_id,
                                    track.display_id,
                                    &mut track.health,
                                    started.elapsed(),
                                    &err,
                                );
                                newly_terminal_tracks.push(track_id);
                            } else if Self::record_media_failure(
                                track_id,
                                track.display_id,
                                &mut track.health,
                                started.elapsed(),
                                &err,
                            ) {
                                newly_terminal_tracks.push(track_id);
                            }
                        }
                    }
                }
                Ok(None) => {
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        // Empty polling preserves both consecutive failures and the last error.
                        track.health.record_attempt(started.elapsed());
                    }
                    // Reuse the capture guard acquired above; a busy enumerator can never cause a
                    // second lock wait while the engine is held.
                    if let Some(cursor) = capture.take_cursor_update(surface_id) {
                        out.cursors.push(cursor);
                    }
                }
                Err(err @ CaptureError::RetryDeferred { .. }) => {
                    debug!(
                        track_id,
                        error = %err,
                        "capture bind retry deferred without a new bind attempt"
                    );
                }
                Err(err) => {
                    if let Some(track) = self.tracks.get_mut(&track_id) {
                        if Self::record_media_failure(
                            track_id,
                            track.display_id,
                            &mut track.health,
                            started.elapsed(),
                            &err,
                        ) {
                            newly_terminal_tracks.push(track_id);
                        }
                    }
                }
            }
        }

        // Removing a track also revokes every previously queued frame and cached shard. Do this
        // under the caller's engine lock before its removal notification enters the control FIFO.
        if !newly_terminal_tracks.is_empty() {
            // Frames encoded earlier in this tick belong to the fenced reference epoch. Retain only
            // independently decodable keyframes; the fence forces every survivor's next frame too.
            out.frames.retain(|frame| frame.frame.is_keyframe);
            self.invalidate_media_state();
        }
        // Isolated tracks are removed at the client on the reliable control FIFO so it does not
        // keep showing a frozen track or receive later announcements for it.
        for track_id in newly_terminal_tracks {
            pending_configs.push(ControlMessage::RemoveVideoTrack { track_id });
        }
        self.pending_track_configs.extend(pending_configs);

        // Quarantined tracks stay configured while their display remains in the active set but
        // are no longer polled. Only when every remaining active track has exhausted its own
        // failure budget does the media session terminate with those active failing tracks
        // reported; isolated tracks dropped after their display left the view are excluded.
        if !self.tracks.is_empty() && self.tracks.values().all(|track| track.health.quarantined) {
            let failures = self
                .tracks
                .iter()
                .map(|(track_id, track)| {
                    format!(
                        "track {track_id} (display {}): {}",
                        track.display_id,
                        track.health.last_error.as_deref().unwrap_or("quarantined")
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            return Err(HostError::AllVideoTracksFailed(failures));
        }

        if include_audio {
            let packets = self.drain_audio_packets()?;
            out.audio = packets.first().cloned();
            out.audio_packets = packets;
        }

        // Keep seamless input surfaces in step with windows opened or closed between
        // control commands.
        let diffs = self.seamless.poll_os_window_diffs();
        for ev in &diffs {
            match ev {
                SeamlessWindowEvent::WindowCreated { meta } => {
                    self.input.mapper_mut().register_seamless_window(meta);
                }
                SeamlessWindowEvent::WindowClosed { window_id } => {
                    self.input.mapper_mut().remove_surface(*window_id);
                }
                _ => {}
            }
        }
        out.seamless_events = diffs;

        Ok(out)
    }

    /// Records one per-track capture or encode failure, logging the running failure rate and
    /// the quarantine transition once the independent consecutive-failure budget is exhausted.
    fn record_media_failure(
        track_id: u16,
        display_id: u32,
        health: &mut TrackHealth,
        elapsed: Duration,
        error: &dyn std::fmt::Display,
    ) -> bool {
        let detail = error.to_string();
        let newly_quarantined = health.record_failure(elapsed, &detail);
        let failures = health.consecutive_failures;
        if failures == 1 || failures % 10 == 0 {
            warn!(
                track_id,
                display_id,
                failures,
                failure_rate = health.failure_rate(),
                capture_ms = health.last_capture.map_or(0, |elapsed| elapsed.as_millis()),
                "capture/encode failed: {detail}"
            );
        }
        if newly_quarantined {
            warn!(
                track_id,
                display_id,
                failures,
                failure_rate = health.failure_rate(),
                "video track quarantined after independent failure budget"
            );
        }
        newly_quarantined
    }

    /// Immediately quarantines one track after a terminal encoder failure, recording the
    /// terminal reason as `last_error` without spending the consecutive-failure budget.
    fn record_media_terminal_failure(
        track_id: u16,
        display_id: u32,
        health: &mut TrackHealth,
        elapsed: Duration,
        error: &dyn std::fmt::Display,
    ) {
        let detail = error.to_string();
        health.record_terminal_failure(elapsed, &detail);
        warn!(
            track_id,
            display_id,
            attempts = health.attempts,
            "video track quarantined after terminal encoder failure: {detail}"
        );
    }

    /// Shared retransmit cache handle for the media pipeline (records shards without the engine lock).
    pub fn retransmit_cache(&self) -> Arc<Mutex<OutboundShardRetransmitCache>> {
        Arc::clone(&self.retransmit_cache)
    }

    /// Convenience: both phases in one call (capture + encode + FEC + retransmit cache). The
    /// session runner uses the two phases separately to keep large frames off the control path.
    ///
    /// Records the produced shards in the shared retransmit cache. `MediaTickOutput` keeps only
    /// the first cursor in `cursor` and the first audio packet in `audio`, while `audio_packets`
    /// holds every packet; call `capture_and_encode` when the full cursor list is needed.
    ///
    /// # Errors
    ///
    /// Returns an error when Phase A capture/encode or Phase B packetization fails.
    pub fn produce_media_tick(&mut self) -> Result<MediaTickOutput, HostError> {
        let raw = self.capture_and_encode()?;
        let shards = packetize_media_tick(&raw)?;
        self.retransmit_cache.lock().record_all(shards.clone());
        Ok(MediaTickOutput {
            cursor: raw.cursors.into_iter().next(),
            video_shards: shards,
            audio: raw.audio,
            audio_packets: raw.audio_packets,
            seamless_events: raw.seamless_events,
        })
    }
}

/// Computes unsalted SHA-256 proof matching `ControlMessage::Authenticate.password_proof_sha256`.
///
/// This is the legacy proof of the raw UTF-8 password bytes; it does not bind the proof to a
/// session. See `compute_salted_password_proof_sha256` for the session-bound variant.
pub fn compute_password_proof_sha256(password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Computes session-bound SHA-256(`password || session_id_be_bytes`) proof matching `ClientSession::hash_password_proof`.
///
/// The session ID is appended as 8 big-endian bytes after the UTF-8 password bytes, matching
/// the controller's proof so a captured proof cannot be replayed into another session.
pub fn compute_salted_password_proof_sha256(password: &str, session_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    hasher.update(session_id.to_be_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Returns the current wall-clock time in microseconds since the Unix epoch (`0` before epoch).
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Protected on-disk identity storage for the standalone host.
#[path = "identity_store.rs"]
pub mod identity_store;

/// Top-level async Windows Host daemon maintaining signaling registration with `prismadesk-serverd`
/// and spawning encrypted P2P/Relay streaming sessions on `SignalingMessage::PunchCoordinate`.
///
/// One STUN-probed UDP socket is kept for the next client; each `PunchCoordinate` hands that
/// socket to a spawned `run_peer_session` task and then prepares a fresh standby socket for
/// subsequent sessions.
pub struct HostRuntime {
    /// Host configuration cloned into every spawned peer session.
    config: HostConfig,
    /// Persistent X25519 device identity registered with signaling and used for session ECDH.
    identity: DeviceIdentity,
}

impl HostRuntime {
    /// Resolves an optional explicit identity directory or the configured default directory.
    fn resolve_identity_dir(identity_dir: Option<&std::path::Path>) -> std::path::PathBuf {
        identity_dir
            .map(std::path::PathBuf::from)
            .unwrap_or_else(identity_store::default_identity_dir)
    }

    /// Creates a runtime for `config` using the persisted host identity for `config.device_id`.
    ///
    /// The identity is loaded from (or created in) the default identity directory. Use
    /// [`HostRuntime::try_new_with_identity_dir`] to select an explicit directory.
    ///
    /// # Panics
    ///
    /// Panics when the persisted identity cannot be loaded; use [`HostRuntime::try_new`] or
    /// [`HostRuntime::try_new_with_identity_dir`] to surface a corrupt store as an error.
    pub fn new(config: HostConfig) -> Self {
        Self::try_new(config).expect("load persisted host identity")
    }

    /// Creates a runtime for `config` with the persisted host identity.
    ///
    /// A missing identity record is created on first run (the first-start upgrade path), a
    /// legacy plaintext record is upgraded in place, and a corrupt, mismatched or unreadable
    /// record fails closed instead of silently rotating the key.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Identity`] when the identity record cannot be loaded or created.
    pub fn try_new(config: HostConfig) -> Result<Self, HostError> {
        Self::try_new_with_identity_dir(config, None)
    }

    /// Creates a runtime for `config` using an explicit identity directory.
    ///
    /// `identity_dir == None` resolves `PRISMADESK_IDENTITY_DIR` or the per-user data directory.
    /// The host identity is stored under the `host` namespace keyed by `config.device_id`.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Identity`] when the identity record cannot be loaded or created.
    pub fn try_new_with_identity_dir(
        config: HostConfig,
        identity_dir: Option<&std::path::Path>,
    ) -> Result<Self, HostError> {
        let dir = Self::resolve_identity_dir(identity_dir);
        let identity = identity_store::load_or_create(&dir, "host", &config.device_id)
            .map_err(|err| HostError::Identity(err.to_string()))?;
        Ok(Self { config, identity })
    }

    /// Explicitly rotates the persisted host identity after user confirmation.
    ///
    /// The CLI exposes this as `--rotate-identity`; calling this API is the user confirmation.
    /// It overwrites any existing or corrupted record with a fresh key. Server-side pin
    /// validation is unchanged, so an operator may need to release the old server pin before
    /// the new key can register under the same device id.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Identity`] when the rotated record cannot be protected or written.
    pub fn rotate_persisted_identity(
        config: &HostConfig,
        identity_dir: Option<&std::path::Path>,
    ) -> Result<(), HostError> {
        let dir = Self::resolve_identity_dir(identity_dir);
        identity_store::rotate(&dir, "host", &config.device_id, true)
            .map(|_| ())
            .map_err(|err| HostError::Identity(err.to_string()))
    }

    /// Returns the runtime's device identity.
    pub fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    /// Connects to `prismadesk-serverd`, probes NAT via dual-port STUN, registers this Windows Host,
    /// and serves incoming client sessions until signaling disconnects or shutdown is triggered.
    ///
    /// Binds one dual-stack UDP socket, probes NAT and reflexive candidates, registers over TCP
    /// (wrapping signaling frames with `cluster_key` when set), then loops on a 15-second
    /// heartbeat and inbound signaling frames. Each `PunchCoordinate` derives the end-to-end
    /// session cipher as responder, spawns a peer-session task on the current STUN-probed socket,
    /// and prepares a fresh standby socket whose candidates are announced immediately.
    ///
    /// # Errors
    ///
    /// Returns `HostError::InvalidAddress` when a STUN address does not parse,
    /// `HostError::SignalingRejected` when registration is rejected, and network or I/O errors
    /// when probing, connecting, or reading/writing signaling frames fails.
    pub async fn run(&self) -> Result<(), HostError> {
        let stun_primary: SocketAddr =
            self.config
                .stun_primary
                .parse()
                .map_err(|e: std::net::AddrParseError| HostError::InvalidAddress {
                    addr: self.config.stun_primary.clone(),
                    reason: e.to_string(),
                })?;
        let stun_secondary: SocketAddr =
            self.config
                .stun_secondary
                .parse()
                .map_err(|e: std::net::AddrParseError| HostError::InvalidAddress {
                    addr: self.config.stun_secondary.clone(),
                    reason: e.to_string(),
                })?;

        let mut udp_socket = Arc::new(HybridSessionTransport::bind_dual_stack_any()?);
        let (mut nat_type, mut candidates) = probe_nat_and_reflexive_candidates(
            &udp_socket,
            stun_primary,
            stun_secondary,
            &self.config.device_id,
            Duration::from_millis(800),
        )
        .await?;

        info!(
            device_id = %self.config.device_id,
            ?nat_type,
            candidate_count = candidates.len(),
            server = %self.config.server_addr,
            "probed NAT and connecting to prismadesk-serverd"
        );

        let mut tcp = TcpStream::connect(&self.config.server_addr).await?;
        let register_msg = SignalingMessage::Register {
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            role: DeviceRole::WindowsHost,
            cluster_key: self.config.cluster_key.clone(),
            public_key_x25519: self.identity.public_bytes(),
            nat_type,
            candidates: candidates.clone(),
            host_mac_addrs: local_mac_addresses(),
        };
        let sig_key = self.config.cluster_key.as_deref();
        write_signaling_frame_auto(&mut tcp, &register_msg, sig_key).await?;

        let ack = read_maybe_encrypted_signaling_frame(&mut tcp, sig_key).await?;
        match ack {
            SignalingMessage::RegisterAck {
                ok: true,
                observed_ip,
                message,
            } => {
                info!(%observed_ip, %message, "registered Windows Host with signaling server");
            }
            SignalingMessage::RegisterAck {
                ok: false, message, ..
            } => {
                return Err(HostError::SignalingRejected(message));
            }
            other => {
                warn!(?other, "unexpected initial signaling frame");
            }
        }

        // Keeps the registration alive and refreshes advertised candidates every 15 seconds.
        let mut heartbeat_interval = tokio::time::interval(Duration::from_secs(15));
        heartbeat_interval.tick().await; // consume immediate tick

        loop {
            tokio::select! {
                _ = heartbeat_interval.tick() => {
                    let hb = SignalingMessage::Heartbeat {
                        device_id: self.config.device_id.clone(),
                        candidates: candidates.clone(),
                        nat_type,
                    };
                    write_signaling_frame_auto(&mut tcp, &hb, sig_key).await?;
                }
                frame_res = read_maybe_encrypted_signaling_frame(&mut tcp, sig_key) => {
                    let msg = frame_res?;
                    match msg {
                        SignalingMessage::HeartbeatAck { server_time_ms } => {
                            debug!(server_time_ms, "signaling heartbeat ack");
                        }
                        SignalingMessage::PunchCoordinate {
                            session_id,
                            punch_token,
                            peer_device_id,
                            peer_pubkey,
                            peer_nat,
                            peer_candidates,
                            relay_ticket,
                        } => {
                            info!(
                                session_id,
                                peer = %peer_device_id,
                                ?peer_nat,
                                has_relay = relay_ticket.is_some(),
                                "received PunchCoordinate; launching P2P/Relay session"
                            );
                            // Hand off the exact STUN-probed UDP socket so NAT port mapping is 100% preserved!
                            let session_sock = Arc::clone(&udp_socket);
                            // The host is the ECDH responder; the controller derives the same key
                            // as initiator.
                            let cipher = Arc::new(SessionCipher::from_ecdh(
                                &self.identity,
                                &peer_pubkey,
                                session_id,
                                false, // Host is responder (`is_initiator = false`)
                            )?);
                            let transport = Arc::new(HybridSessionTransport::new(
                                session_sock,
                                session_id,
                                self.config.device_id.clone(),
                                cipher,
                                punch_token,
                            ));
                            let cfg = self.config.clone();
                            tokio::spawn(async move {
                                if let Err(err) = run_peer_session(
                                    cfg,
                                    session_id,
                                    peer_device_id,
                                    transport,
                                    peer_nat,
                                    peer_candidates,
                                    relay_ticket,
                                ).await {
                                    warn!(session_id, "peer session ended: {err}");
                                }
                            });

                            // Pre-allocate and STUN-probe a fresh standby UDP socket for any subsequent client session
                            if let Ok(next_sock) = HybridSessionTransport::bind_dual_stack_any() {
                                let next_sock = Arc::new(next_sock);
                                if let Ok((next_nat, next_cands)) = probe_nat_and_reflexive_candidates(
                                    &next_sock,
                                    stun_primary,
                                    stun_secondary,
                                    &self.config.device_id,
                                    Duration::from_millis(500),
                                )
                                .await
                                {
                                    udp_socket = next_sock;
                                    nat_type = next_nat;
                                    candidates = next_cands;
                                    let hb = SignalingMessage::Heartbeat {
                                        device_id: self.config.device_id.clone(),
                                        candidates: candidates.clone(),
                                        nat_type,
                                    };
                                    let _ = write_signaling_frame_auto(&mut tcp, &hb, sig_key).await;
                                }
                            }
                        }
                        other => {
                            debug!(?other, "ignoring signaling message on host");
                        }
                    }
                }
            }
        }
    }
}

/// How long a peer may stay completely silent before the host ends the session. A live client
/// sends a control `Ping` every second, so silence this long means the client is gone.
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-host-device registry of live inbound sessions (`device_id -> session_id -> preempt flag`).
///
/// DXGI Desktop Duplication allows only **one** duplication object per physical output, so two
/// concurrent sessions of the SAME host can never capture the same displays. The newest
/// authenticated session of a host therefore preempts that host's older sessions ("newest
/// operator wins"), releasing stale duplications immediately instead of waiting for the 15 s
/// peer-silence timeout. Sessions of *different* host devices never preempt each other. Entries
/// are removed by `HostSessionGuard` when a session task ends.
static ACTIVE_SESSIONS: parking_lot::Mutex<
    std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<u64, Arc<std::sync::atomic::AtomicBool>>,
    >,
> = parking_lot::Mutex::new(std::collections::BTreeMap::new());
/// `(device_id, session_id)` currently allowed to stream physical displays.
///
/// Updated by `claim_host_display_ownership` after the session authenticates and cleared by
/// `HostSessionGuard` only if this session is still the recorded owner.
static STREAM_OWNER: parking_lot::Mutex<std::collections::BTreeMap<String, u64>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

/// Registers a live session for `device_id` and returns its preemption flag.
///
/// The returned atomic flag is set by `claim_host_display_ownership` when a newer session of the
/// same host device takes ownership of the physical displays.
fn register_host_session(device_id: &str, session_id: u64) -> Arc<std::sync::atomic::AtomicBool> {
    let preempt = Arc::new(std::sync::atomic::AtomicBool::new(false));
    ACTIVE_SESSIONS
        .lock()
        .entry(device_id.to_string())
        .or_default()
        .insert(session_id, Arc::clone(&preempt));
    preempt
}

/// Makes `session_id` the display owner of `device_id` and preempts its older sessions.
///
/// Every other live session of the same host device has its preemption flag set, so its control
/// loop exits and releases its DXGI duplication objects without waiting for the silence timeout.
fn claim_host_display_ownership(device_id: &str, session_id: u64) {
    STREAM_OWNER
        .lock()
        .insert(device_id.to_string(), session_id);
    if let Some(sessions) = ACTIVE_SESSIONS.lock().get(device_id) {
        for (other_id, flag) in sessions.iter() {
            if *other_id != session_id {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }
}

/// RAII guard that removes a session from the active-session registries on drop.
struct HostSessionGuard {
    /// Host device ID owning the session.
    device_id: String,
    /// Signaling session ID being guarded.
    session_id: u64,
}

impl Drop for HostSessionGuard {
    /// Removes the session entry and clears display ownership if this session still owns it.
    fn drop(&mut self) {
        {
            let mut sessions = ACTIVE_SESSIONS.lock();
            if let Some(map) = sessions.get_mut(&self.device_id) {
                map.remove(&self.session_id);
                if map.is_empty() {
                    sessions.remove(&self.device_id);
                }
            }
        }
        let mut owners = STREAM_OWNER.lock();
        if owners.get(&self.device_id) == Some(&self.session_id) {
            owners.remove(&self.device_id);
        }
    }
}

/// How long receive errors may persist without one good datagram before the host ends the
/// session. Once the peer's socket is closed, Windows reports ICMP port-unreachable as a sticky
/// receive error; a short burst is transient (path change), a sustained streak is not.
const RECV_ERROR_STREAK_TIMEOUT: Duration = Duration::from_secs(3);

/// Pause between receive errors, so a dead peer cannot spin a core on a sticky socket error.
const RECV_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// Short pause between consecutive receive errors while draining inbound ACKs during an egress
/// flush, so a sticky socket error cannot spin the task hot for the whole flush timeout.
const FLUSH_RECV_ERROR_BACKOFF: Duration = Duration::from_millis(10);

/// Bookkeeping that decides when the peer of a session is gone. No I/O, so the exit rules can be
/// unit-tested; `run_peer_session` owns one and stops its control loop when it says so.
#[derive(Debug)]
pub(crate) struct PeerLiveness {
    /// Time of the most recent decoded inbound event.
    last_inbound: Instant,
    /// Start of the current uninterrupted streak of receive errors, if any.
    error_streak_since: Option<Instant>,
}

impl PeerLiveness {
    /// Creates a tracker that treats `now` as the last proof of life.
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            last_inbound: now,
            error_streak_since: None,
        }
    }

    /// Any decoded inbound event proves the peer is alive.
    pub(crate) fn on_inbound(&mut self, now: Instant) {
        self.last_inbound = now;
        self.error_streak_since = None;
    }

    /// Time left before a silent peer is considered gone (zero = already gone).
    pub(crate) fn silence_remaining(&self, now: Instant) -> Duration {
        PEER_SILENCE_TIMEOUT.saturating_sub(now.saturating_duration_since(self.last_inbound))
    }

    /// Records a receive error; returns `true` once errors have persisted with no good datagram
    /// in between for `RECV_ERROR_STREAK_TIMEOUT`.
    pub(crate) fn on_recv_error(&mut self, now: Instant) -> bool {
        let since = *self.error_streak_since.get_or_insert(now);
        now.saturating_duration_since(since) >= RECV_ERROR_STREAK_TIMEOUT
    }
}

/// Runs one client session: transport race, capture engine, egress, media and liveness loop.
///
/// The host registers the session in `ACTIVE_SESSIONS` before creating the capture engine so a
/// newer session of the same host device can preempt it; display ownership is claimed only after
/// the client authenticates, and only then are older sessions told to release their DXGI
/// duplication objects. Three tasks are spawned: a single egress task that
/// serializes control replies, NACK retransmits and video bursts in priority order, a 5 ms
/// audio/clipboard/sync-clock helper, and a frame-paced capture task that runs FEC packetization
/// on the blocking pool. The control loop ends when a newer session preempts this one, when
/// receive errors persist for `RECV_ERROR_STREAK_TIMEOUT`, or when the peer is silent for
/// `PEER_SILENCE_TIMEOUT`. When every active video track exhausts its failure budget, the
/// media task reports the terminal failure over the reliable control FIFO, waits for the
/// egress flush barrier, and then signals the control loop to end the session. All tasks are
/// aborted and awaited before returning so the engine
/// (encoders, keys, privacy curtains, display mode guard) is dropped before the next session
/// starts.
///
/// # Errors
///
/// Returns an error when the transport race fails, the host engine cannot be initialized,
/// hardware encoding is required but no hardware track exists, control handling fails, or
/// every active video track exhausts its capture/encode failure budget.
/// Upper bound for best-effort reliable delivery of an engine-initialization rejection.
const INIT_FAILURE_DELIVERY_TIMEOUT: Duration = Duration::from_millis(1500);
/// Brief window to wait for an inbound path before giving up on an unqueued rejection.
const INIT_FAILURE_PATH_WAIT: Duration = Duration::from_millis(500);
/// Poll interval for checking whether the reliable control queue drained.
const RELIABLE_DELIVERY_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Best-effort reliable delivery of an engine-initialization rejection.
///
/// The egress task and its receive loop have not started yet, so this function drives
/// [`HybridSessionTransport::recv_event`] itself: that pumps reliable-control retransmits,
/// processes the client `ControlAckPacket`, and promotes an inbound probe path that appears
/// while waiting. It returns when [`HybridSessionTransport::pending_reliable_control_count`]
/// reaches zero, the bounded delivery deadline expires, or no path becomes available within
/// the short path-wait window.
async fn deliver_engine_initialization_failure(
    transport: &HybridSessionTransport,
    error: &HostError,
) {
    let reason = format!("host capture/encode failed: {error}");
    let rejection = ControlMessage::AuthResult {
        accepted: false,
        reason,
        host_gpu_name: String::new(),
        topology: None,
    };
    let initial_send = transport.send_control(&rejection).await;
    if let Err(send_error) = &initial_send {
        warn!(
            "engine initialization rejection initial send failed; relying on reliable retransmission: {send_error}"
        );
    }
    if transport.pending_reliable_control_count() == 0 {
        match initial_send {
            Ok(()) => info!("engine initialization rejection acknowledged immediately"),
            Err(send_error) => warn!(
                "engine initialization rejection was rejected before it could be queued: {send_error}"
            ),
        }
        return;
    }

    let start = Instant::now();
    let delivery_deadline = start + INIT_FAILURE_DELIVERY_TIMEOUT;
    let path_wait_deadline = start + INIT_FAILURE_PATH_WAIT;
    let mut waited_for_path_logged = false;
    let mut retry_after_recv_error = false;
    let mut recv = Box::pin(transport.recv_event());
    loop {
        let pending = transport.pending_reliable_control_count();
        if pending == 0 {
            info!(
                elapsed_ms = start.elapsed().as_millis() as u64,
                "engine initialization rejection acknowledged by client"
            );
            return;
        }
        let now = Instant::now();
        if now >= delivery_deadline {
            warn!(
                pending,
                elapsed_ms = start.elapsed().as_millis() as u64,
                "engine initialization rejection was not acknowledged before the delivery timeout"
            );
            return;
        }
        if transport.active_path().is_none() {
            if now >= path_wait_deadline {
                warn!(
                    pending,
                    waited_ms = INIT_FAILURE_PATH_WAIT.as_millis() as u64,
                    "no active transport path became available for the engine initialization rejection"
                );
                return;
            }
            if !waited_for_path_logged {
                waited_for_path_logged = true;
                debug!(
                    "no active transport path yet; waiting briefly for inbound path promotion before giving up on the engine initialization rejection"
                );
            }
        }
        if retry_after_recv_error {
            retry_after_recv_error = false;
            let remaining = delivery_deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                tokio::time::sleep(RELIABLE_DELIVERY_POLL_INTERVAL.min(remaining)).await;
            }
            continue;
        }
        let mut restart_recv = false;
        tokio::select! {
            _ = tokio::time::sleep(RELIABLE_DELIVERY_POLL_INTERVAL) => {}
            event = recv.as_mut() => {
                match event {
                    Ok(event) => debug!(
                        ?event,
                        "inbound event while waiting for engine initialization rejection acknowledgment"
                    ),
                    Err(err) => {
                        debug!(
                            "receive error while waiting for engine initialization rejection acknowledgment: {err}"
                        );
                        retry_after_recv_error = true;
                    }
                }
                restart_recv = true;
            }
        }
        if restart_recv {
            recv = Box::pin(transport.recv_event());
        }
    }
}

/// Bound for waiting until the reliable control queue drains at session teardown.
const EGRESS_FLUSH_TIMEOUT: Duration = Duration::from_millis(2000);
/// Extra time given to the egress task to report its flush outcome to the caller.
const EGRESS_FLUSH_GRACE: Duration = Duration::from_millis(250);
/// Poll interval while the egress task waits for unacknowledged reliable control messages.
const EGRESS_FLUSH_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Bounded admission attempts for reliable track configuration (`ConfigureVideoTrack`).
const TRACK_CONFIG_ADMISSION_ATTEMPTS: u32 = 3;
/// Delay between failed reliable track configuration admission attempts.
const TRACK_CONFIG_ADMISSION_RETRY_INTERVAL: Duration = Duration::from_millis(5);
/// Bounded FIFO admission attempts for critical reliable control messages.
const CRITICAL_CONTROL_ADMISSION_ATTEMPTS: u32 = 10;
/// Delay between failed critical reliable control admission attempts.
const CRITICAL_CONTROL_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Outbound item queued for the single egress task.
enum EgressItem {
    /// Control message sent before any queued video.
    Control(ControlMessage),
    /// Batch of video shards sent as one frame burst.
    Shards(u64, Vec<EncodedVideoShard>, Instant),
    /// Drain independent sends from the revoked epoch before delivering the rejection.
    MediaBarrier,
    /// Barrier that reports once earlier reliable control replies are acknowledged (or the
    /// bounded timeout expires).
    Flush(tokio::sync::oneshot::Sender<EgressFlushOutcome>),
}

/// Groups every substream and FEC shard by logical video frame before bounded-queue admission.
fn group_logical_video_frames(
    shards: Vec<EncodedVideoShard>,
) -> BTreeMap<(u16, u32), Vec<EncodedVideoShard>> {
    let mut frames = BTreeMap::new();
    for shard in shards {
        frames
            .entry((shard.header.track_id, shard.header.frame_id))
            .or_insert_with(Vec::new)
            .push(shard);
    }
    frames
}

const MAX_QUEUED_VIDEO_BYTES: usize = 64 * 1024 * 1024;

struct QueuedLogicalFrame {
    epoch: u64,
    batch: Vec<EncodedVideoShard>,
    queued_at: Instant,
    bytes: usize,
    is_keyframe: bool,
}

#[derive(Default)]
struct LatestMediaQueueState {
    slots: BTreeMap<u16, QueuedLogicalFrame>,
    bytes: usize,
    /// Bytes reserved by frames popped from slots and currently in flight in the egress task.
    inflight_bytes: usize,
    next_track_id: u16,
}

/// Per-track latest-frame slots with a global byte bound and round-robin scheduling.
///
/// The global budget covers queued slots plus in-flight egress pending bytes; a frame popped by
/// try_pop keeps its reservation until the egress task finishes, drops or requeues it.
struct LatestMediaQueue {
    media: Arc<MediaGate>,
    state: Mutex<LatestMediaQueueState>,
    notify: tokio::sync::Notify,
}

impl LatestMediaQueue {
    fn new(media: Arc<MediaGate>) -> Arc<Self> {
        Arc::new(Self {
            media,
            state: Mutex::new(LatestMediaQueueState::default()),
            notify: tokio::sync::Notify::new(),
        })
    }

    fn push(&self, item: EgressItem) {
        self.push_with_reservation(item, 0);
    }

    /// Re-inserts a frame whose bytes are already reserved in inflight_bytes (for example when
    /// the egress task found an older frame still sending on the same track).
    fn requeue_reserved(&self, item: EgressItem, reserved_bytes: usize) {
        self.push_with_reservation(item, reserved_bytes);
    }

    fn push_with_reservation(&self, item: EgressItem, reserved_bytes: usize) {
        let EgressItem::Shards(epoch, batch, queued_at) = item else {
            return;
        };
        let Some(first) = batch.first() else {
            return;
        };
        let track_id = first.header.track_id;
        let bytes: usize = batch.iter().map(|shard| shard.payload.len()).sum();
        let is_keyframe = first.header.is_keyframe();
        let reserved_bytes = reserved_bytes.min(bytes);
        let mut state = self.state.lock();
        let previous = state.slots.remove(&track_id);
        let previous_bytes = previous.as_ref().map_or(0, |frame| frame.bytes);
        let keep_previous_keyframe = previous
            .as_ref()
            .is_some_and(|frame| frame.is_keyframe && !is_keyframe);
        if keep_previous_keyframe {
            // Preserve the unsent recovery point; the newer predicted frame is dropped, so its
            // successors need a fresh keyframe rather than an undecodable reference chain.
            if let Some(frame) = previous {
                state.slots.insert(track_id, frame);
            }
            state.inflight_bytes = state.inflight_bytes.saturating_sub(reserved_bytes);
            drop(state);
            self.media.request_recovery(track_id);
            return;
        }
        let projected_bytes = state
            .bytes
            .saturating_sub(previous_bytes)
            .saturating_add(bytes);
        let projected_inflight = state.inflight_bytes.saturating_sub(reserved_bytes);
        let projected_total = projected_bytes.saturating_add(projected_inflight);
        if bytes > MAX_QUEUED_VIDEO_BYTES || projected_total > MAX_QUEUED_VIDEO_BYTES {
            // Keep any existing slot on byte-bound rejection; only the new frame is dropped.
            if let Some(frame) = previous {
                state.slots.insert(track_id, frame);
            }
            state.inflight_bytes = projected_inflight;
            drop(state);
            self.media.request_recovery(track_id);
            return;
        }
        let request_recovery = previous
            .as_ref()
            .is_some_and(|frame| !frame.is_keyframe && !is_keyframe);
        state.bytes = projected_bytes;
        state.inflight_bytes = projected_inflight;
        state.slots.insert(
            track_id,
            QueuedLogicalFrame {
                epoch,
                batch,
                queued_at,
                bytes,
                is_keyframe,
            },
        );
        drop(state);
        if request_recovery {
            self.media.request_recovery(track_id);
        }
        self.notify.notify_one();
    }

    /// Reserves budget for a frame entering egress pending that was not popped from a slot.
    fn try_reserve_inflight(&self, track_id: u16, bytes: usize) -> bool {
        let mut state = self.state.lock();
        let projected_total = state
            .bytes
            .saturating_add(state.inflight_bytes)
            .saturating_add(bytes);
        if bytes > MAX_QUEUED_VIDEO_BYTES || projected_total > MAX_QUEUED_VIDEO_BYTES {
            drop(state);
            self.media.request_recovery(track_id);
            false
        } else {
            state.inflight_bytes = state.inflight_bytes.saturating_add(bytes);
            true
        }
    }

    fn release_inflight(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut state = self.state.lock();
        state.inflight_bytes = state.inflight_bytes.saturating_sub(bytes);
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        let state = self.state.lock();
        state.bytes.saturating_add(state.inflight_bytes)
    }

    fn try_pop(&self) -> Option<EgressItem> {
        let mut state = self.state.lock();
        let start = state.next_track_id;
        let track_id = state
            .slots
            .range(start..)
            .next()
            .map(|(track_id, _)| *track_id)
            .or_else(|| state.slots.keys().next().copied())?;
        let frame = state.slots.remove(&track_id).expect("selected slot exists");
        state.bytes = state.bytes.saturating_sub(frame.bytes);
        // Keep the popped frame reserved until egress finishes or drops it.
        state.inflight_bytes = state.inflight_bytes.saturating_add(frame.bytes);
        state.next_track_id = track_id.saturating_add(1);
        Some(EgressItem::Shards(
            frame.epoch,
            frame.batch,
            frame.queued_at,
        ))
    }

    async fn pop(&self) -> EgressItem {
        loop {
            if let Some(item) = self.try_pop() {
                return item;
            }
            self.notify.notified().await;
        }
    }
}

/// Submits audio transitions produced under the engine lock to the lifecycle executor.
fn submit_pending_audio_transitions(
    lifecycle: &AudioLifecycle,
    transitions: Vec<PendingAudioTransition>,
    audio: &Arc<Mutex<Box<dyn AudioCaptureBackend>>>,
) {
    for transition in transitions {
        lifecycle.request_transition(transition.epoch, transition.enabled, Arc::clone(audio));
    }
}

/// Submits any deferred audio scope change produced by a handled control message.
fn submit_pending_audio_scope(engine: &Arc<Mutex<HostSessionEngine>>, lifecycle: &AudioLifecycle) {
    let pending = {
        let mut guard = engine.lock();
        guard
            .take_pending_audio_scope()
            .map(|(epoch, scope)| (epoch, scope, guard.audio_handle()))
    };
    if let Some((epoch, scope, audio)) = pending {
        lifecycle.request_scope(epoch, scope, audio);
    }
}

/// Applies one audio config command to the engine and completes its backend transition through
/// the attached audio lifecycle executor (or a temporary executor for synchronous tests).
#[cfg(test)]
async fn apply_audio_config_command(
    engine: &Arc<Mutex<HostSessionEngine>>,
    message: ControlMessage,
) -> Result<Vec<SessionOutboundAction>, HostError> {
    let (actions, transitions, audio, media, attached) = {
        let mut guard = engine.lock();
        let actions = guard.handle_control_message(message)?;
        let transitions = guard.take_pending_audio_transitions();
        let audio = guard.audio_handle();
        let media = Arc::clone(&guard.media);
        let attached = guard.audio_lifecycle.clone();
        (actions, transitions, audio, media, attached)
    };
    if transitions.is_empty() && attached.is_none() {
        return Ok(actions);
    }
    let temporary = attached.is_none();
    let lifecycle = attached.unwrap_or_else(|| AudioLifecycle::spawn(media));
    submit_pending_audio_transitions(&lifecycle, transitions, &audio);
    lifecycle.flush_future().await;
    if temporary {
        lifecycle.abort();
    }
    Ok(actions)
}

/// Sends one drained audio batch through the generation-gated direct-send barrier.
///
/// Stops at the first stale-generation packet so buffered packets from an older generation can
/// never drain after mute or after a rapid resume moved to the next generation.
async fn forward_audio_packets<'a, F, Fut, T>(
    media: &MediaGate,
    audio_epoch: u64,
    packets: &'a mut [AudioPacket],
    mut send: F,
) where
    F: FnMut(&'a AudioPacket) -> Fut,
    Fut: Future<Output = T>,
{
    for packet in packets {
        // The drained batch belongs to this capture epoch, even if a later config races the send.
        packet.generation = u32::try_from(audio_epoch).unwrap_or(u32::MAX);
        if media
            .send_audio_direct(audio_epoch, send(packet))
            .await
            .is_none()
        {
            break;
        }
    }
}

/// Enqueues the control replies from one handled control message while the caller holds the
/// engine lock; retransmit shards and close requests are returned for post-lock handling.
fn enqueue_control_actions(
    actions: Vec<SessionOutboundAction>,
    control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
) -> (Vec<EncodedVideoShard>, bool) {
    let mut retransmit = Vec::new();
    let mut close_session = false;
    for action in actions {
        match action {
            SessionOutboundAction::Control(reply) => {
                let _ = control_tx.send(EgressItem::Control(reply));
            }
            SessionOutboundAction::RetransmitShard(shard) => retransmit.push(shard),
            SessionOutboundAction::CloseSession => close_session = true,
        }
    }
    (retransmit, close_session)
}

/// Outcome reported by the egress task when an [`EgressItem::Flush`] barrier completes.
#[derive(Debug)]
struct EgressFlushOutcome {
    /// Whether every queued reliable control message was acknowledged before the timeout.
    acknowledged: bool,
    /// Number of reliable control messages still awaiting acknowledgement.
    pending_control: usize,
    /// Last reliable-control admission failure observed before the barrier, if any.
    ///
    /// Only failures to admit (queue) a reliable control message are recorded here. An initial
    /// send failure after reliable-queue ownership, unreliable control (Ping/Pong, pure pointer
    /// move) send failures and video/audio traffic failures never feed this field.
    send_error: Option<String>,
}

/// Spawns the single egress task that serializes control replies, NACK retransmissions and
/// video bursts. Returns the last unflushed `send_control` error when the task exits on its own.
/// One admitted logical video frame currently being sent by the egress task.
struct PendingEgressFrame {
    epoch: u64,
    batch: Vec<EncodedVideoShard>,
    offset: usize,
    queued_at: Instant,
    reserved_bytes: usize,
}

/// Egress pending frames that release their in-flight byte reservations on removal or drop.
struct PendingEgressFrames {
    frames: BTreeMap<u16, PendingEgressFrame>,
    media_queue: Arc<LatestMediaQueue>,
}

impl PendingEgressFrames {
    fn new(media_queue: Arc<LatestMediaQueue>) -> Self {
        Self {
            frames: BTreeMap::new(),
            media_queue,
        }
    }

    fn contains_key(&self, track_id: u16) -> bool {
        self.frames.contains_key(&track_id)
    }

    fn insert(&mut self, track_id: u16, frame: PendingEgressFrame) {
        self.frames.insert(track_id, frame);
    }

    fn next_track(&self, start: u16) -> Option<u16> {
        self.frames
            .range(start..)
            .next()
            .map(|(track_id, _)| *track_id)
            .or_else(|| self.frames.keys().next().copied())
    }

    fn get_mut(&mut self, track_id: u16) -> Option<&mut PendingEgressFrame> {
        self.frames.get_mut(&track_id)
    }

    fn remove(&mut self, track_id: u16) -> Option<PendingEgressFrame> {
        let frame = self.frames.remove(&track_id)?;
        self.media_queue.release_inflight(frame.reserved_bytes);
        Some(frame)
    }

    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

impl Drop for PendingEgressFrames {
    fn drop(&mut self) {
        let reserved: usize = self.frames.values().map(|frame| frame.reserved_bytes).sum();
        if reserved > 0 {
            self.media_queue.release_inflight(reserved);
        }
    }
}

/// Returns whether losing `message` would leave the peer with stale session or track state.
///
/// Mirrors the desktop host's critical set: track removal, every `AuthResult`, topology updates
/// and mapping reports.
fn is_critical_control_message(message: &ControlMessage) -> bool {
    matches!(
        message,
        ControlMessage::RemoveVideoTrack { .. }
            | ControlMessage::AuthResult { .. }
            | ControlMessage::DisplayTopologyChanged(_)
            | ControlMessage::DisplayMappingReport(_)
    )
}

/// Short message kind used in logs and the host-side session-ending reason.
fn critical_control_label(message: &ControlMessage) -> &'static str {
    match message {
        ControlMessage::RemoveVideoTrack { .. } => "RemoveVideoTrack",
        ControlMessage::AuthResult {
            accepted: false, ..
        } => "rejected AuthResult",
        ControlMessage::AuthResult { .. } => "AuthResult",
        ControlMessage::DisplayTopologyChanged(_) => "DisplayTopologyChanged",
        ControlMessage::DisplayMappingReport(_) => "DisplayMappingReport",
        _ => "control message",
    }
}

/// Returns whether `message` takes the transport's unreliable early-exit path.
///
/// Delegates to the transport's own classification (`Ping`/`Pong` liveness, or pure pointer
/// movement batches) so host and transport cannot disagree.
fn uses_unreliable_control_path(message: &ControlMessage) -> bool {
    prismadesk_net::uses_unreliable_control_path(message)
}

/// Admits one critical reliable control message into the reliable queue, retrying in place.
///
/// The egress task waits in FIFO order while retrying (10 attempts, 100 ms apart), preserving
/// order with later control messages. A message taken by the reliable queue is accepted even
/// when its initial network send fails, because retransmission then owns delivery. Exhausting
/// the bounded attempts returns a reason that ends the host-side session (teardown and local
/// `SessionEnded`) instead of silently dropping the message.
///
/// Client visibility boundary: when a critical message (for example `RemoveVideoTrack` or a
/// rejected `AuthResult`) cannot be queued, nothing about it reaches the peer. The host sends
/// no close packet; the peer can only learn of host loss through its inbound idle timeout
/// (10 s by default), and the client enters `Failed` only from that timeout or an
/// `AuthResult { accepted: false }`. The client treats `recv_event` errors as transient, and a
/// relay TCP disconnect is treated as transient and fails back to the UDP relay when an active
/// `RelayTls443` path with a valid relay ticket exists. During that window the peer keeps
/// rendering its last received frame. Ending the host session must not be read as the peer
/// having already removed the track.
async fn admit_critical_control(
    transport: &HybridSessionTransport,
    message: &ControlMessage,
) -> Result<(), String> {
    let label = critical_control_label(message);
    let mut last_error = None;
    for attempt in 1..=CRITICAL_CONTROL_ADMISSION_ATTEMPTS {
        match transport.admit_control_for_recovery(message).await {
            Ok(admission) => {
                if let Err(error) = admission.first_send_result {
                    debug!(
                        %error,
                        control = label,
                        "critical control initial send failed; reliable queue owns retransmission"
                    );
                }
                return Ok(());
            }
            Err(error) => {
                last_error = Some(error.to_string());
                if attempt < CRITICAL_CONTROL_ADMISSION_ATTEMPTS {
                    debug!(
                        %error,
                        control = label,
                        attempt,
                        "critical control was not admitted yet; retrying in order"
                    );
                    tokio::time::sleep(CRITICAL_CONTROL_RETRY_INTERVAL).await;
                }
            }
        }
    }
    Err(format!(
        "failed to queue critical control message {label} after {CRITICAL_CONTROL_ADMISSION_ATTEMPTS} attempts: {}",
        last_error.unwrap_or_else(|| "reliable control admission failed".into())
    ))
}

/// Admits one reliable track configuration message into the reliable queue with bounded retries.
///
/// Only an outer admission error (for example a full reliable queue) is retried; an accepted
/// message is never enqueued twice. An initial-send error after admission is logged at debug
/// level only because reliable retransmission owns delivery.
async fn admit_track_configuration(
    transport: &HybridSessionTransport,
    message: &ControlMessage,
) -> Result<(), String> {
    let mut last_error = None;
    for attempt in 1..=TRACK_CONFIG_ADMISSION_ATTEMPTS {
        match transport.admit_control_for_recovery(message).await {
            Ok(admission) => {
                if let Err(error) = admission.first_send_result {
                    debug!(
                        %error,
                        "reliable track configuration initial send failed; reliable queue owns retransmission"
                    );
                }
                return Ok(());
            }
            Err(error) => {
                last_error = Some(error.to_string());
                if attempt < TRACK_CONFIG_ADMISSION_ATTEMPTS {
                    debug!(
                        %error,
                        attempt,
                        "reliable track configuration was not admitted yet; retrying"
                    );
                    tokio::time::sleep(TRACK_CONFIG_ADMISSION_RETRY_INTERVAL).await;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| "reliable track configuration admission failed".into()))
}

fn spawn_egress_task(
    transport: Arc<HybridSessionTransport>,
    media: Arc<MediaGate>,
    mut control_rx: tokio::sync::mpsc::UnboundedReceiver<EgressItem>,
    mut retransmit_rx: tokio::sync::mpsc::Receiver<EgressItem>,
    media_queue: Arc<LatestMediaQueue>,
) -> tokio::task::JoinHandle<Option<String>> {
    tokio::spawn(async move {
        let mut pending = PendingEgressFrames::new(Arc::clone(&media_queue));
        let mut next_track_id = 0_u16;
        let mut last_send_error: Option<String> = None;
        // A track becomes eligible only after its actual configuration entered reliable transport.
        let mut ready_tracks = BTreeSet::new();
        loop {
            let (item, from_media_queue) = tokio::select! {
                // Reliable control remains first. Video bursts from different tracks rotate every
                // eight shards, and new tracks may be admitted while another burst is in flight.
                biased;
                item = control_rx.recv() => {
                    let Some(item) = item else { break };
                    (Some(item), false)
                }
                Some(item) = retransmit_rx.recv() => (Some(item), false),
                item = media_queue.pop() => (Some(item), true),
                _ = tokio::task::yield_now(), if !pending.is_empty() => (None, false),
            };
            let mut control_handled = false;
            match item {
                Some(EgressItem::Control(msg)) => {
                    control_handled = true;
                    let config_track = match &msg {
                        ControlMessage::ConfigureVideoTrack(config) => Some(config.track_id),
                        _ => None,
                    };
                    if let ControlMessage::RemoveVideoTrack { track_id } = &msg {
                        ready_tracks.remove(track_id);
                    }
                    if let Some(track_id) = config_track {
                        // Block both old and new media until this configuration is reliably queued.
                        ready_tracks.remove(&track_id);
                        match admit_track_configuration(&transport, &msg).await {
                            Ok(()) => {
                                ready_tracks.insert(track_id);
                                // A configuration change or a period with failed configuration
                                // delivery always restarts this track from a keyframe.
                                media.request_recovery(track_id);
                            }
                            Err(error) => {
                                warn!(
                                    %error,
                                    track_id,
                                    "video track configuration was not admitted; isolating track and removing it at the client"
                                );
                                last_send_error = Some(error);
                                // Explicitly terminate the affected track instead of leaving it
                                // silently blocked forever: keep it out of `ready_tracks` so no
                                // media escapes, and send `RemoveVideoTrack` over the critical
                                // path. A later admitted `ConfigureVideoTrack` starts a new track
                                // lifetime. If the removal itself cannot be queued, egress ends and
                                // the host session tears down with that reason.
                                let removal = ControlMessage::RemoveVideoTrack { track_id };
                                if let Err(reason) =
                                    admit_critical_control(&transport, &removal).await
                                {
                                    warn!(
                                        %reason,
                                        track_id,
                                        "critical RemoveVideoTrack could not be queued; ending host session"
                                    );
                                    media.record_egress_termination(reason.clone());
                                    return Some(reason);
                                }
                            }
                        }
                    } else if is_critical_control_message(&msg) {
                        if let Err(reason) = admit_critical_control(&transport, &msg).await {
                            warn!(
                                %reason,
                                control = critical_control_label(&msg),
                                "critical control message could not be queued; ending host session"
                            );
                            media.record_egress_termination(reason.clone());
                            return Some(reason);
                        }
                    } else {
                        match transport.admit_control_for_recovery(&msg).await {
                            Ok(admission) => {
                                if let Err(error) = admission.first_send_result {
                                    debug!(
                                        %error,
                                        "reliable control initial send failed; reliable queue owns retransmission"
                                    );
                                }
                            }
                            Err(error)
                                if uses_unreliable_control_path(&msg)
                                    && matches!(&error, prismadesk_net::NetError::Protocol(_)) =>
                            {
                                // Ping/Pong and pure pointer-move batches use the unreliable
                                // early-exit path. Their send failures are not reliable-control
                                // admission failures and never feed Flush `send_error`.
                                if let Err(error) = transport.send_control(&msg).await {
                                    debug!(%error, "unreliable control send failed");
                                }
                            }
                            Err(error) => {
                                warn!(%error, "reliable control was not admitted");
                                last_send_error = Some(error.to_string());
                            }
                        }
                    }
                }
                Some(EgressItem::MediaBarrier) => {
                    control_handled = true;
                    media.wait_for_direct_sends().await;
                }
                Some(EgressItem::Shards(epoch, batch, queued_at)) => {
                    let bytes: usize = batch.iter().map(|shard| shard.payload.len()).sum();
                    let ready = batch
                        .first()
                        .is_some_and(|shard| ready_tracks.contains(&shard.header.track_id));
                    if !ready {
                        debug!(
                            "dropping video from a track whose configuration is not reliably queued"
                        );
                        if from_media_queue {
                            media_queue.release_inflight(bytes);
                        }
                        continue;
                    }
                    let Some(track_id) = batch.first().map(|shard| shard.header.track_id) else {
                        if from_media_queue {
                            media_queue.release_inflight(bytes);
                        }
                        continue;
                    };
                    let reserved_bytes = if from_media_queue {
                        bytes
                    } else if media_queue.try_reserve_inflight(track_id, bytes) {
                        bytes
                    } else {
                        debug!(
                            track_id,
                            bytes,
                            "dropping video frame that exceeds the queue and in-flight byte budget"
                        );
                        continue;
                    };
                    if pending.contains_key(track_id) {
                        // Never mix a newer logical frame into an offset that is already sending.
                        media_queue.requeue_reserved(
                            EgressItem::Shards(epoch, batch, queued_at),
                            reserved_bytes,
                        );
                    } else {
                        pending.insert(
                            track_id,
                            PendingEgressFrame {
                                epoch,
                                batch,
                                offset: 0,
                                queued_at,
                                reserved_bytes,
                            },
                        );
                    }
                }
                Some(EgressItem::Flush(ack)) => {
                    control_handled = true;
                    let deadline = Instant::now() + EGRESS_FLUSH_TIMEOUT;
                    loop {
                        let pending_control = transport.pending_reliable_control_count();
                        if pending_control == 0 || Instant::now() >= deadline {
                            if pending_control > 0 {
                                warn!(
                                    pending_control,
                                    timeout_ms = EGRESS_FLUSH_TIMEOUT.as_millis() as u64,
                                    "egress flush timed out with unacknowledged reliable control messages"
                                );
                            }
                            let _ = ack.send(EgressFlushOutcome {
                                acknowledged: pending_control == 0,
                                pending_control,
                                send_error: last_send_error.take(),
                            });
                            break;
                        }
                        tokio::time::sleep(EGRESS_FLUSH_POLL_INTERVAL).await;
                    }
                }
                None => {}
            }
            let mut recovery_track = None;
            if !control_handled {
                if let Some(track_id) = pending.next_track(next_track_id) {
                    next_track_id = track_id.saturating_add(1);
                    let done;
                    {
                        let frame = pending
                            .get_mut(track_id)
                            .expect("selected pending track exists");
                        let end = (frame.offset + 8).min(frame.batch.len());
                        let is_keyframe = frame
                            .batch
                            .first()
                            .is_some_and(|shard| shard.header.is_keyframe());
                        // Stale predicted frames are useless and their successors are not safely
                        // decodable. A keyframe remains eligible as the recovery restart point.
                        let expired = !is_keyframe
                            && frame.queued_at.elapsed() > Duration::from_millis(100);
                        if expired {
                            recovery_track = Some(track_id);
                        }
                        let ready = frame
                            .batch
                            .first()
                            .is_some_and(|shard| ready_tracks.contains(&shard.header.track_id));
                        let mut valid = ready && !expired;
                        if valid {
                            for shard in &frame.batch[frame.offset..end] {
                                let Some(result) = media
                                    .send_if_current(frame.epoch, transport.send_video_shard(shard))
                                    .await
                                else {
                                    valid = false;
                                    break;
                                };
                                if let Err(err) = result {
                                    debug!("video shard send failed: {err}");
                                    recovery_track = Some(shard.header.track_id);
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        frame.offset = end;
                        done = !valid || frame.offset >= frame.batch.len();
                    }
                    if done {
                        let _ = pending.remove(track_id);
                    }
                }
            }
            if let Some(track_id) = recovery_track {
                media.request_recovery(track_id);
            }
        }
        last_send_error
    })
}

/// Queues a [`EgressItem::Flush`] barrier and waits for its outcome within `timeout`.
async fn await_egress_flush(
    control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
    timeout: Duration,
) -> Option<EgressFlushOutcome> {
    let (flush_tx, mut flush_rx) = tokio::sync::oneshot::channel();
    if control_tx.send(EgressItem::Flush(flush_tx)).is_err() {
        warn!("egress task stopped before the flush barrier could be queued");
        return None;
    }
    match tokio::time::timeout(timeout, &mut flush_rx).await {
        Ok(Ok(outcome)) => Some(outcome),
        Ok(Err(_)) => {
            warn!("egress task dropped the flush barrier without reporting an outcome");
            None
        }
        Err(_) => {
            warn!(
                timeout_ms = timeout.as_millis() as u64,
                "timed out waiting for the egress flush barrier"
            );
            None
        }
    }
}

/// Logs the outcome of an egress flush barrier, including any propagated control send error.
fn log_egress_flush_outcome(outcome: &Option<EgressFlushOutcome>, context: &str) {
    match outcome {
        Some(outcome) => {
            if let Some(send_error) = &outcome.send_error {
                warn!(
                    context,
                    send_error, "egress reported a control send error before flush"
                );
            }
            if outcome.acknowledged {
                debug!(
                    context,
                    "egress flush acknowledged all reliable control messages"
                );
            } else {
                warn!(
                    context,
                    pending_control = outcome.pending_control,
                    "egress flush finished with unacknowledged reliable control messages"
                );
            }
        }
        None => warn!(context, "egress flush did not complete before the timeout"),
    }
}

/// Queues a [`EgressItem::Flush`] barrier while this task keeps draining inbound datagrams so
/// client `ControlAckPacket` replies are processed while the session is closing.
async fn flush_egress_pumping_inbound(
    transport: &HybridSessionTransport,
    control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
    timeout: Duration,
) -> Option<EgressFlushOutcome> {
    let (flush_tx, mut flush_rx) = tokio::sync::oneshot::channel();
    if control_tx.send(EgressItem::Flush(flush_tx)).is_err() {
        warn!("egress task stopped before the session-termination flush barrier could be queued");
        return None;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    let mut recv = Box::pin(transport.recv_event());
    let mut consecutive_errors: u32 = 0;
    let mut backing_off = false;
    loop {
        tokio::select! {
            biased;
            outcome = &mut flush_rx => {
                return match outcome {
                    Ok(outcome) => Some(outcome),
                    Err(_) => {
                        warn!("egress task dropped the session-termination flush barrier");
                        None
                    }
                };
            }
            _ = tokio::time::sleep_until(deadline) => {
                warn!(
                    timeout_ms = timeout.as_millis() as u64,
                    "timed out waiting for the session-termination egress flush barrier"
                );
                return None;
            }
            event = recv.as_mut(), if !backing_off => {
                match event {
                    Ok(event) => {
                        consecutive_errors = 0;
                        debug!(
                            ?event,
                            "draining inbound event while flushing session termination reply"
                        );
                        recv = Box::pin(transport.recv_event());
                    }
                    Err(err) => {
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        backing_off = true;
                        debug!(
                            consecutive_errors,
                            "ignoring inbound receive error while flushing session termination reply: {err}"
                        );
                    }
                }
            }
            // Consecutive receive errors back off briefly instead of rebuilding and retrying
            // immediately in a hot loop; the flush outcome and deadline still win immediately.
            _ = tokio::time::sleep(FLUSH_RECV_ERROR_BACKOFF), if backing_off => {
                backing_off = false;
                recv = Box::pin(transport.recv_event());
            }
        }
    }
}

/// Sends the terminal rejection on the reliable control FIFO and waits for the egress flush
/// barrier to report that every queued reliable control message was acknowledged (bounded).
async fn send_terminal_rejection_and_flush(
    control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
    rejection: ControlMessage,
) -> bool {
    if control_tx.send(EgressItem::Control(rejection)).is_err() {
        warn!("egress task stopped before the terminal rejection could be queued");
        return false;
    }
    let outcome = await_egress_flush(control_tx, EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE).await;
    log_egress_flush_outcome(&outcome, "terminal rejection flush");
    outcome.is_some_and(|outcome| outcome.acknowledged && outcome.send_error.is_none())
}

async fn run_peer_session(
    config: HostConfig,
    session_id: u64,
    peer_device_id: String,
    transport: Arc<HybridSessionTransport>,
    peer_nat: prismadesk_proto::NatType,
    peer_candidates: Vec<prismadesk_proto::EndpointCandidate>,
    relay_ticket: Option<prismadesk_proto::RelayAllocation>,
) -> Result<(), HostError> {
    let active = transport
        .start_punch_and_relay_race(
            peer_nat,
            &peer_candidates,
            relay_ticket.as_ref(),
            5,
            Duration::from_millis(30),
        )
        .await?;

    if let Some(path) = active {
        info!(?path, "established encrypted session transport path");
    } else {
        warn!(
            "no initial transport path established during punch race; waiting for inbound probes"
        );
    }

    let frame_period = compute_frame_period(config.target_fps);
    // Newest session of THIS host device wins the physical displays: register before creating the
    // capture engine so this session can be tracked and later preempted by a newer one; older
    // sessions are told to release their DXGI duplication only when ownership is claimed.
    let host_device_id = config.device_id.clone();
    let preempted = register_host_session(&host_device_id, session_id);
    let _session_guard = HostSessionGuard {
        device_id: host_device_id.clone(),
        session_id,
    };
    // Ownership is claimed only after authentication so an unauthenticated peer cannot preempt
    // a live session.
    let mut ownership_claimed = false;
    let initialized = HostSessionEngine::new_platform_best(config).and_then(|engine| {
        // Production sessions never stream synthetic test payloads even when the legacy config
        // flag is false: every active track must remain hardware-backed.
        if engine.all_tracks_hardware() {
            Ok(engine)
        } else {
            Err(HostError::Encoder(EncoderError::InvalidConfig(
                "hardware NVENC encoder required but unavailable".into(),
            )))
        }
    });
    let mut initial_engine = match initialized {
        Ok(engine) => engine,
        Err(error) => {
            deliver_engine_initialization_failure(&transport, &error).await;
            return Err(error);
        }
    };
    initial_engine.set_session_id(session_id);
    let media = Arc::clone(&initial_engine.media);
    let capture_handle = initial_engine.capture_handle();
    let audio_handle = initial_engine.audio_handle();
    let audio_lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
    initial_engine.set_audio_lifecycle(audio_lifecycle.clone());
    let engine = Arc::new(Mutex::new(initial_engine));

    // One egress task serializes every burst: control replies first, then NACK retransmissions,
    // then new-frame shards. Control therefore jumps ahead of queued video, and overlapping
    // senders can never multiply a burst.
    let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<EgressItem>();
    let (retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel::<EgressItem>(8);
    // Per-track latest slots prevent one large keyframe from blocking unrelated tracks.
    let media_queue = LatestMediaQueue::new(Arc::clone(&media));
    // Set only after the media task flushed its terminal rejection through the reliable control
    // FIFO; the control loop watches it to stop the session and tear down all tasks.
    let session_terminated = Arc::new(AtomicBool::new(false));
    let egress_task = spawn_egress_task(
        Arc::clone(&transport),
        Arc::clone(&media),
        control_rx,
        retransmit_rx,
        Arc::clone(&media_queue),
    );

    // Independent fast 5ms audio drain + periodic MediaSyncClock + OS clipboard change poller:
    // decoupled from video FPS & heavy keyframe FEC so 48kHz audio never underruns or bursts.
    let audio_aux_task = {
        let media = Arc::clone(&media);
        let engine = Arc::clone(&engine);
        let audio_handle = Arc::clone(&audio_handle);
        let transport = Arc::clone(&transport);
        let control_tx = control_tx.clone();
        let session_terminated = Arc::clone(&session_terminated);
        tokio::spawn(async move {
            let mut audio_tick = tokio::time::interval(Duration::from_millis(5));
            audio_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut tick_count: u64 = 0;
            loop {
                audio_tick.tick().await;
                if session_terminated.load(Ordering::Acquire) {
                    break;
                }
                if transport.active_path().is_none() {
                    continue;
                }
                tick_count = tick_count.wrapping_add(1);
                let (audio_allowed, epoch, clip_msgs, sync_clock) = {
                    let mut guard = engine.lock();
                    if !guard.can_stream() {
                        continue;
                    }
                    // At 5 ms per tick: clipboard poll every ~150 ms, sync clock every ~250 ms.
                    let clips = if tick_count.is_multiple_of(30) {
                        guard.poll_clipboard_updates()
                    } else {
                        Vec::new()
                    };
                    let sync = if tick_count.is_multiple_of(50) {
                        guard.build_media_sync_clock()
                    } else {
                        None
                    };
                    (
                        guard.audio_enabled && media.audio_is_ready(),
                        media.current_audio_epoch(),
                        clips,
                        sync,
                    )
                };
                let mut audio_packets = if audio_allowed {
                    let audio = Arc::clone(&audio_handle);
                    let drain_media = Arc::clone(&media);
                    match tokio::task::spawn_blocking(move || {
                        let mut audio = audio.lock();
                        // Re-check after taking the audio lock: a mute/resume generation that
                        // advanced while this task was queued must not drain and forward a batch
                        // captured under the old epoch.
                        if drain_media.current_audio_epoch() != epoch
                            || !drain_media.audio_is_ready()
                        {
                            return Ok(Vec::new());
                        }
                        audio.drain_packets()
                    })
                    .await
                    {
                        Ok(Ok(packets)) => packets,
                        Ok(Err(err)) => {
                            debug!("audio drain failed: {err}");
                            Vec::new()
                        }
                        Err(err) => {
                            warn!("audio drain task failed: {err}");
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                if media.current_audio_epoch() == epoch && media.audio_is_ready() {
                    let mut guard = engine.lock();
                    if guard.audio_enabled {
                        guard.record_drained_audio_packets(&audio_packets);
                    }
                }
                forward_audio_packets(&media, epoch, &mut audio_packets, |packet| {
                    transport.send_audio(packet)
                })
                .await;
                for msg in clip_msgs {
                    let _ = control_tx.send(EgressItem::Control(msg));
                }
                if let Some(clock_msg) = sync_clock {
                    let _ = control_tx.send(EgressItem::Control(clock_msg));
                }
            }
        })
    };

    // The media pipeline runs in its own task: a multi-megabyte lossless keyframe takes long to
    // FEC-encode and send, and must never delay control messages (input, NACK, RFI, power).
    let media_task = {
        let engine = Arc::clone(&engine);
        let transport = Arc::clone(&transport);
        let media = Arc::clone(&media);
        let control_tx = control_tx.clone();
        let session_terminated = Arc::clone(&session_terminated);
        tokio::spawn(async move {
            let mut media_tick = tokio::time::interval(frame_period);
            // Never burst to catch up: a late tick just means the next frame is captured late.
            media_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                media_tick.tick().await;
                if transport.active_path().is_none() {
                    continue;
                }
                let capture_result = {
                    let mut guard = engine.lock();
                    if !guard.media_session_active() {
                        continue;
                    }
                    // Waiting for capabilities still runs an empty periodic tick so CAPS_WAIT can
                    // expire; `can_stream` inside capture keeps all actual media gated.
                    // Enqueue per-track notifications into the control FIFO before releasing the
                    // engine lock, so a concurrent control-thread state change cannot overtake
                    // or reorder them.
                    guard.capture_and_enqueue_video_only(&media, &control_tx)
                };
                let (epoch, cache, raw, close_session) = match capture_result {
                    Ok(tick) => tick,
                    Err(HostError::AllVideoTracksFailed(reason)) => {
                        // Every active track is quarantined: report the terminal failure over the
                        // reliable control FIFO (never a droppable video/retransmit path) and wait
                        // for the egress flush barrier before ending the media task.
                        let rejection = ControlMessage::AuthResult {
                            accepted: false,
                            reason: format!("host capture/encode failed: {reason}"),
                            host_gpu_name: String::new(),
                            topology: None,
                        };
                        if !send_terminal_rejection_and_flush(&control_tx, rejection).await {
                            warn!(
                                session_id,
                                "terminal rejection was not acknowledged before the flush deadline"
                            );
                        }
                        session_terminated.store(true, Ordering::Release);
                        warn!(session_id, "all active video tracks failed; ending session");
                        break;
                    }
                    Err(err) => {
                        warn!("media tick failed: {err}");
                        continue;
                    }
                };
                if close_session {
                    // A timeout-driven track initialization failure already queued its rejection.
                    let outcome =
                        await_egress_flush(&control_tx, EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE)
                            .await;
                    log_egress_flush_outcome(&outcome, "capability fallback close flush");
                    session_terminated.store(true, Ordering::Release);
                    break;
                }

                // Small, latency-sensitive items go out directly, before the video burst.
                for cursor in &raw.cursors {
                    let _ = media
                        .send_direct(epoch, transport.send_cursor(cursor))
                        .await;
                }
                for ev in &raw.seamless_events {
                    let _ = transport
                        .send_control(&ControlMessage::SeamlessEvent(ev.clone()))
                        .await;
                }

                // GF(256) FEC is CPU-bound: run it on the blocking pool, without the engine lock.
                let packetized = tokio::task::spawn_blocking(move || {
                    let shards = packetize_media_tick(&raw)?;
                    cache.lock().record_all(shards.clone());
                    Ok::<_, prismadesk_net::NetError>(shards)
                })
                .await;
                let shards = match packetized {
                    Ok(Ok(shards)) => shards,
                    Ok(Err(err)) => {
                        warn!("FEC packetization failed: {err}");
                        continue;
                    }
                    Err(err) => {
                        warn!("FEC packetization task failed: {err}");
                        continue;
                    }
                };
                // One channel item is one complete logical frame, including every Dual-NV12
                // substream. Capacity, expiry and dependency recovery therefore apply atomically.
                let frames = group_logical_video_frames(shards);
                for ((track_id, _), batch) in frames {
                    let bytes: usize = batch.iter().map(|shard| shard.payload.len()).sum();
                    if bytes > MAX_QUEUED_VIDEO_BYTES {
                        debug!(track_id, bytes, "oversized video frame dropped");
                        media.request_recovery(track_id);
                        continue;
                    }
                    // Admission is non-blocking for every track, including keyframes. Per-track
                    // replacement and the shared byte bound are handled by the queue itself.
                    media_queue.push(EgressItem::Shards(epoch, batch, Instant::now()));
                }
            }
        })
    };

    // The loop below is the only place that notices the peer is gone; see `PeerLiveness`.
    let mut liveness = PeerLiveness::new(Instant::now());
    // Anti-silent-control banner guard, created once this session passes authentication and
    // dropped (hiding the banner entry) when the session loop ends or this future is dropped.
    let mut banner_guard: Option<ControlBannerGuard> = None;
    let control_result: Result<(), HostError> = async {
        let mut next_privacy_poll = Instant::now();
        let mut next_physical_topology_poll = Instant::now() + PHYSICAL_TOPOLOGY_POLL_INTERVAL;
        let physical_topology_poll_in_flight = Arc::new(AtomicBool::new(false));
        loop {
            if preempted.load(std::sync::atomic::Ordering::Acquire) {
                info!(
                    session_id,
                    "superseded by a newer remote session; ending session"
                );
                break;
            }
            if session_terminated.load(Ordering::Acquire) {
                info!(session_id, "all active video tracks failed; ending session");
                break;
            }
            if let Some(reason) = media.egress_termination_reason() {
                warn!(
                    %reason,
                    session_id,
                    "egress stopped after critical control admission failed; ending session"
                );
                break;
            }
            let deferred_epoch = media.current();
            let deferred_actions = retry_deferred_idd_command_off_lock(
                &engine,
                &capture_handle,
                &audio_lifecycle,
            )
            .await?;
            if deferred_epoch != media.current() {
                let _ = control_tx.send(EgressItem::MediaBarrier);
            }
            let (retransmit, close_after_deferred) =
                enqueue_control_actions(deferred_actions, &control_tx);
            debug_assert!(retransmit.is_empty());
            if close_after_deferred {
                let outcome = flush_egress_pumping_inbound(
                    &transport,
                    &control_tx,
                    EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
                )
                .await;
                log_egress_flush_outcome(&outcome, "deferred IDD command close flush");
                break;
            }
            let now = Instant::now();
            if now >= next_privacy_poll {
                next_privacy_poll = now + Duration::from_millis(200);
                for update in engine.lock().poll_privacy_updates(now) {
                    let _ = control_tx.send(EgressItem::Control(update));
                }
            }
            if now >= next_physical_topology_poll {
                // Unauthenticated sessions never read the OS topology. The OS enumeration runs
                // on the blocking pool with only the capture lock, never the engine lock. A
                // stalled or failed read is reported as a failed observation so the engine
                // keeps the previous topology; the in-flight guard prevents timed-out tasks
                // from piling up until the blocking call returns.
                if engine.lock().is_authenticated() {
                    let observation = refresh_physical_topology_off_lock(
                        Arc::clone(&capture_handle),
                        Arc::clone(&physical_topology_poll_in_flight),
                        PHYSICAL_TOPOLOGY_POLL_TIMEOUT,
                    )
                    .await;
                    let epoch = media.current();
                    let close_session = {
                        let mut guard = engine.lock();
                        let actions = guard.poll_physical_topology_observation(observation);
                        if epoch != media.current() {
                            let _ = control_tx.send(EgressItem::MediaBarrier);
                        }
                        if actions.is_empty() {
                            false
                        } else {
                            let (_, close_session) = enqueue_control_actions(actions, &control_tx);
                            close_session
                        }
                    };
                    if close_session {
                        let outcome = flush_egress_pumping_inbound(
                            &transport,
                            &control_tx,
                            EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
                        )
                        .await;
                        log_egress_flush_outcome(&outcome, "physical topology close flush");
                        info!(
                            session_id,
                            "closing session after physical topology track failure"
                        );
                        break;
                    }
                }
                next_physical_topology_poll = Instant::now() + PHYSICAL_TOPOLOGY_POLL_INTERVAL;
            }
            // Bound privacy, physical hotplug and preemption latency on a quiet control channel.
            let wait_now = Instant::now();
            let wait = liveness
                .silence_remaining(wait_now)
                .min(next_privacy_poll.saturating_duration_since(wait_now))
                .min(next_physical_topology_poll.saturating_duration_since(wait_now));
            match tokio::time::timeout(wait, transport.recv_event()).await {
                Ok(Ok(InboundMediaEvent::Control(ctrl_msg))) => {
                    liveness.on_inbound(Instant::now());
                    if let ControlMessage::Ping { client_send_us } = &ctrl_msg {
                        // Same-machine measurement: how long the ping waited before the host
                        // control loop picked it up (socket queue + engine lock).
                        debug!(
                            queue_delay_us = now_us().saturating_sub(*client_send_us),
                            "control ping reached the host"
                        );
                    }
                    // Resolve the observed peer source before taking the engine lock. Relay paths
                    // report the shared relay address, so they are bucketed globally only.
                    let auth_peer = auth_peer_source_from_path(transport.active_path());
                    let epoch = media.current();
                    let actions = process_inbound_control_off_lock(
                        &engine,
                        &capture_handle,
                        &audio_lifecycle,
                        auth_peer,
                        ctrl_msg,
                    )
                    .await?;
                    let (retransmit, close_session, authenticated_now) = {
                        let guard = engine.lock();
                        let mut authenticated_now = false;
                        if !ownership_claimed && guard.is_authenticated() {
                            ownership_claimed = true;
                            claim_host_display_ownership(&host_device_id, session_id);
                            authenticated_now = true;
                        }
                        // Only this control loop advances the video epoch. Audio has an independent
                        // generation and an ordered direct-send barrier in its command helper.
                        if epoch != media.current() {
                            let _ = control_tx.send(EgressItem::MediaBarrier);
                        }
                        let (retransmit, close_session) =
                            enqueue_control_actions(actions, &control_tx);
                        (retransmit, close_session, authenticated_now)
                    };
                    // Show the anti-silent-control banner only after authentication succeeded;
                    // unauthenticated or rejected connections never reach this branch.
                    if authenticated_now && banner_guard.is_none() {
                        banner_guard = Some(show_control_banner(session_id, &peer_device_id));
                    }
                    // Never block the control loop on egress backpressure. Bound each queued
                    // retransmit to one shard; the client NACKs any missing shards again.
                    let mut dropped_retransmits = 0usize;
                    for shard in retransmit {
                        if retransmit_tx
                            .try_send(EgressItem::Shards(epoch, vec![shard], Instant::now()))
                            .is_err()
                        {
                            dropped_retransmits += 1;
                        }
                    }
                    if dropped_retransmits > 0 {
                        debug!(
                            dropped_retransmits,
                            "retransmit queue full; client will NACK missing shards again"
                        );
                    }
                    if close_session {
                        // Explicit rejection (authentication or reconfigure failure): pump inbound
                        // ACKs until the queued AuthResult is acknowledged or the bounded flush
                        // timeout expires, then stop reading and release the transport.
                        let outcome = flush_egress_pumping_inbound(
                            &transport,
                            &control_tx,
                            EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
                        )
                        .await;
                        log_egress_flush_outcome(&outcome, "session close flush");
                        info!(
                            session_id,
                            "closing session after explicit termination reply"
                        );
                        break;
                    }
                }
                Ok(Ok(InboundMediaEvent::PathPromoted(new_path))) => {
                    liveness.on_inbound(Instant::now());
                    info!(
                        ?new_path,
                        "hot-promoted session transport from Relay to Direct P2P"
                    );
                }
                Ok(Ok(_)) => {
                    liveness.on_inbound(Instant::now());
                }
                Ok(Err(err)) => {
                    if liveness.on_recv_error(Instant::now()) {
                        info!(session_id, "peer socket is gone ({err}); ending session");
                        break;
                    }
                    debug!("ignoring transient UDP receive error: {err}");
                    // A closed peer port makes Windows report the same error on every receive;
                    // pause between attempts so a dead peer cannot spin a core while we wait it out.
                    tokio::time::sleep(RECV_ERROR_BACKOFF).await;
                }
                Err(_elapsed) => {
                    if preempted.load(std::sync::atomic::Ordering::Acquire) {
                        info!(
                            session_id,
                            "superseded by a newer remote session; ending session"
                        );
                        break;
                    }
                    if liveness.silence_remaining(Instant::now()).is_zero() {
                        info!(
                            session_id,
                            "peer silent for {PEER_SILENCE_TIMEOUT:?}; ending session"
                        );
                        break;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        Ok(())
    }
    .await;
    // Lower this session's banner entry as soon as the control loop ends, before the media and
    // egress tasks are torn down.
    drop(banner_guard);
    media_task.abort();
    audio_aux_task.abort();
    audio_lifecycle.abort();
    let _ = media_task.await;
    let _ = audio_aux_task.await;
    // Never abort the egress task before its queued reliable control replies are acknowledged
    // (or the bounded flush timeout expires): the terminal rejection must leave before the
    // transport is dropped. The control loop still owns the single inbound reader here, so pump
    // ACKs while waiting for the egress flush barrier.
    let final_flush = flush_egress_pumping_inbound(
        &transport,
        &control_tx,
        EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
    )
    .await;
    log_egress_flush_outcome(&final_flush, "session teardown flush");
    egress_task.abort();
    let egress_result = egress_task.await;
    if let Ok(Some(send_error)) = egress_result {
        warn!(
            send_error,
            "egress task reported an unflushed control send error"
        );
    }
    // Wait for all tasks to drop their engine and transport references before returning: the
    // next session can only bind an output once this session's duplication object is released,
    // and dropping `engine` releases any held keys, tears down privacy curtains, and restores display modes.
    match control_result {
        Ok(()) if session_terminated.load(Ordering::Acquire) => {
            Err(HostError::AllVideoTracksFailed(
                "all active video tracks exhausted their failure budget".into(),
            ))
        }
        Ok(()) => match media.egress_termination_reason() {
            Some(reason) => Err(HostError::ControlAdmission(reason)),
            None => Ok(()),
        },
        other => other,
    }
}

#[cfg(test)]
mod f06_tests;

/// Returns the entry rejection guidance when `new_platform_best` runs inside an RDP session.
#[cfg(any(windows, test))]
fn rdp_platform_best_rejection(remote_session: bool) -> Option<&'static str> {
    remote_session.then_some(crate::capture_dxgi_wgc::RDP_SESSION_GUIDANCE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    use crate::capture_dxgi_wgc::{CaptureError, CapturedFrame};
    use prismadesk_proto::{AudioCodec, InputEvent, SessionViewMode, TransportTier, WindowBounds};

    #[test]
    fn privacy_session_reports_emergency_unlock_without_another_request() {
        let mut engine = local_auth_engine("", 101);
        assert!(engine.virtual_display.is_dry_run());
        assert!(engine.poll_privacy_updates(Instant::now()).is_empty());
        engine
            .handle_control_message(auth_message("operator", [0; 32]))
            .unwrap();
        let ordinary = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::MatchClientDisplays {
                    specs: Vec::new(),
                    restore_on_disconnect: false,
                },
            ))
            .unwrap();
        assert!(!ordinary.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::PrivacyModeStatus { .. })
        )));
        let enabled = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::SetPrivacyMode {
                    blank_physical_monitors: true,
                    block_physical_input: true,
                    mute_local_speakers: false,
                },
            ))
            .unwrap();
        assert!(enabled.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::PrivacyModeStatus { active: true, .. })
        )));
        let now = Instant::now();
        assert!(engine.poll_privacy_updates(now).is_empty());
        assert_eq!(
            engine
                .poll_privacy_updates(now + Duration::from_secs(1))
                .len(),
            1
        );
        // Simulate a local worker reset without issuing a virtual display command.
        engine.virtual_display.privacy_curtain_mut().disable_all();
        let updates = engine.poll_privacy_updates(now + Duration::from_millis(1100));
        assert!(matches!(updates.as_slice(), [
            ControlMessage::DisplayTopologyChanged(topology),
            ControlMessage::PrivacyModeStatus {
                active: false, curtain_monitors, physical_input_blocked: false,
                local_speakers_muted: false,
            },
        ] if !topology.privacy_blank_screen
            && prismadesk_proto::decode_privacy_curtain_coverage(*curtain_monitors).verified
            && prismadesk_proto::decode_privacy_curtain_coverage(*curtain_monitors).curtain_monitors == 0));
        assert!(!engine.virtual_display.topology().privacy_blank_screen);
    }

    fn hotplug_descriptor(
        display_id: u32,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
    ) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!(r"\\.\DISPLAY{}", display_id + 1),
            gpu_adapter_name: "NVIDIA GeForce RTX 5070 Ti".into(),
            is_primary: display_id == 0,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y,
            width,
            height,
            refresh_hz: 120,
            dpi_scale_percent: 150,
            hdr_enabled: false,
        }
    }

    fn hotplug_virtual_descriptor(
        display_id: u32,
        desktop_x: i32,
        desktop_y: i32,
        width: u32,
        height: u32,
    ) -> DisplayDescriptor {
        let mut descriptor = hotplug_descriptor(display_id, desktop_x, desktop_y, width, height);
        descriptor.name = format!(r"\\.\PRISMA_IDD_{display_id}");
        descriptor.gpu_adapter_name = "PrismaDesk Indirect Display Driver (IDD)".into();
        descriptor.is_primary = false;
        descriptor.is_virtual_idd = true;
        descriptor
    }

    /// Capture backend whose OS-enumerated topology a test can change without real displays.
    struct MutableTopologyCapture {
        topology: Arc<Mutex<DisplayTopology>>,
        inner: SyntheticTestCaptureBackend,
    }

    impl FrameCaptureBackend for MutableTopologyCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.topology.lock().clone())
        }

        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            self.inner.capture_next_frame(target, timeout_ms)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            self.inner.reconfigure_target(target)
        }
    }

    fn mutable_topology_engine(
        initial: DisplayTopology,
    ) -> (HostSessionEngine, Arc<Mutex<DisplayTopology>>) {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let topology = Arc::new(Mutex::new(initial));
        let capture = Box::new(MutableTopologyCapture {
            topology: Arc::clone(&topology),
            inner: SyntheticTestCaptureBackend::new(640, 360, gpu.adapter_name.clone()),
        });
        let engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            capture,
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("mutable topology synthetic engine");
        (engine, topology)
    }

    struct ControlledRefreshState {
        topology: DisplayTopology,
        complete: bool,
        fail: bool,
        refresh_calls: usize,
        block_first: bool,
        reconfigure_fail_ids: BTreeSet<u32>,
        capture_error_display: Option<u32>,
    }

    struct ControlledRefreshCapture {
        state: Arc<Mutex<ControlledRefreshState>>,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl ControlledRefreshCapture {
        fn refresh_impl(
            &mut self,
            _identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            let should_block = {
                let mut state = self.state.lock();
                state.refresh_calls += 1;
                std::mem::replace(&mut state.block_first, false)
            };
            if should_block {
                if let Some(entered) = self.entered.take() {
                    let _ = entered.send(());
                }
                if let Some(release) = self.release.take() {
                    let _ = release.recv_timeout(Duration::from_secs(5));
                }
            }
            let state = self.state.lock();
            if state.fail {
                Err(CaptureError::Platform(
                    "injected IDD topology refresh failure".into(),
                ))
            } else {
                Ok(PhysicalTopologyRefresh {
                    topology: state.topology.clone(),
                    complete: state.complete,
                })
            }
        }
    }

    impl FrameCaptureBackend for ControlledRefreshCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.state.lock().topology.clone())
        }

        fn refresh_display_topology_with_idd_identities(
            &mut self,
            identities: &[IddOsIdentity],
        ) -> Result<DisplayTopology, CaptureError> {
            self.refresh_impl(identities).map(|refresh| refresh.topology)
        }

        fn refresh_display_topology_with_idd_identities_complete(
            &mut self,
            identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            self.refresh_impl(identities)
        }

        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            let state = self.state.lock();
            if let (CaptureTarget::DesktopDisplay { display_id }, Some(fail_id)) =
                (target, state.capture_error_display)
            {
                if display_id == fail_id {
                    return Err(CaptureError::Platform(format!(
                        "injected capture failure for display {display_id}"
                    )));
                }
            }
            Ok(None)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            let state = self.state.lock();
            if let CaptureTarget::DesktopDisplay { display_id } = target {
                if state.reconfigure_fail_ids.contains(&display_id) {
                    return Err(CaptureError::Platform(format!(
                        "injected target reconfigure failure for display {display_id}"
                    )));
                }
            }
            Ok(())
        }
    }

    fn controlled_refresh_engine(
        initial: DisplayTopology,
    ) -> (
        HostSessionEngine,
        Arc<Mutex<ControlledRefreshState>>,
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let state = Arc::new(Mutex::new(ControlledRefreshState {
            topology: initial,
            complete: true,
            fail: false,
            refresh_calls: 0,
            block_first: false,
            reconfigure_fail_ids: BTreeSet::new(),
            capture_error_display: None,
        }));
        let capture = Box::new(ControlledRefreshCapture {
            state: Arc::clone(&state),
            entered: Some(entered_tx),
            release: Some(release_rx),
        });
        let engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            capture,
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("controlled refresh synthetic engine");
        (engine, state, entered_rx, release_tx)
    }

    struct SequencedRefreshState {
        topology: DisplayTopology,
        queued: VecDeque<DisplayTopology>,
        refresh_calls: usize,
    }

    struct SequencedRefreshCapture {
        state: Arc<Mutex<SequencedRefreshState>>,
    }

    impl FrameCaptureBackend for SequencedRefreshCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            let state = self.state.lock();
            Ok(state
                .queued
                .front()
                .cloned()
                .unwrap_or_else(|| state.topology.clone()))
        }

        fn refresh_display_topology_with_idd_identities(
            &mut self,
            _identities: &[IddOsIdentity],
        ) -> Result<DisplayTopology, CaptureError> {
            let mut state = self.state.lock();
            state.refresh_calls += 1;
            if let Some(next) = state.queued.pop_front() {
                state.topology = next.clone();
                Ok(next)
            } else {
                Ok(state.topology.clone())
            }
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(None)
        }

        fn reconfigure_target(&mut self, _target: CaptureTarget) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    enum ScriptedRefreshResult {
        Ok {
            topology: DisplayTopology,
            complete: bool,
        },
        Err(String),
    }

    struct ScriptedRefreshState {
        default_topology: DisplayTopology,
        refreshes: VecDeque<ScriptedRefreshResult>,
        refresh_calls: usize,
        reconfigure_calls: Vec<u32>,
        reconfigure_outcomes: BTreeMap<u32, VecDeque<Result<(), String>>>,
    }

    /// Capture backend that serves scripted enumeration results and per-display rebind outcomes,
    /// so tests can drive retry boundaries, read-back mismatches and lost bindings.
    struct ScriptedRefreshCapture {
        state: Arc<Mutex<ScriptedRefreshState>>,
    }

    impl FrameCaptureBackend for ScriptedRefreshCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.state.lock().default_topology.clone())
        }

        fn refresh_display_topology_with_idd_identities_complete(
            &mut self,
            _identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            let mut state = self.state.lock();
            state.refresh_calls += 1;
            match state.refreshes.pop_front() {
                Some(ScriptedRefreshResult::Ok {
                    topology,
                    complete,
                }) => Ok(PhysicalTopologyRefresh { topology, complete }),
                Some(ScriptedRefreshResult::Err(detail)) => Err(CaptureError::Platform(detail)),
                None => Ok(PhysicalTopologyRefresh {
                    topology: state.default_topology.clone(),
                    complete: true,
                }),
            }
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(None)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            let CaptureTarget::DesktopDisplay { display_id } = target else {
                return Ok(());
            };
            let mut state = self.state.lock();
            state.reconfigure_calls.push(display_id);
            if let Some(outcomes) = state.reconfigure_outcomes.get_mut(&display_id)
                && let Some(outcome) = outcomes.pop_front()
            {
                return outcome.map_err(CaptureError::Platform);
            }
            Ok(())
        }
    }

    fn scripted_refresh_engine(
        initial: DisplayTopology,
    ) -> (HostSessionEngine, Arc<Mutex<ScriptedRefreshState>>) {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let state = Arc::new(Mutex::new(ScriptedRefreshState {
            default_topology: initial,
            refreshes: VecDeque::new(),
            refresh_calls: 0,
            reconfigure_calls: Vec::new(),
            reconfigure_outcomes: BTreeMap::new(),
        }));
        let engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(ScriptedRefreshCapture {
                state: Arc::clone(&state),
            }),
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("scripted refresh synthetic engine");
        (engine, state)
    }

    struct BlockingRefreshCapture {
        topology: DisplayTopology,
        refresh_calls: Arc<Mutex<usize>>,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
        finished: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl FrameCaptureBackend for BlockingRefreshCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.topology.clone())
        }

        fn refresh_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            *self.refresh_calls.lock() += 1;
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
                let _ = self.release.recv();
                if let Some(finished) = self.finished.take() {
                    let _ = finished.send(());
                }
            }
            Ok(PhysicalTopologyRefresh {
                topology: self.topology.clone(),
                complete: true,
            })
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(None)
        }

        fn reconfigure_target(&mut self, _target: CaptureTarget) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    struct BindingRefreshCapture {
        topology: Arc<Mutex<DisplayTopology>>,
        bound_display_ids: Arc<Mutex<std::collections::BTreeSet<u32>>>,
        refresh_calls: Arc<Mutex<usize>>,
        enumerate_calls: Arc<Mutex<usize>>,
    }

    impl FrameCaptureBackend for BindingRefreshCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            *self.enumerate_calls.lock() += 1;
            Ok(self.topology.lock().clone())
        }

        fn observe_physical_display_topology(
            &mut self,
        ) -> Result<PhysicalTopologyObservation, CaptureError> {
            *self.refresh_calls.lock() += 1;
            Ok(PhysicalTopologyObservation {
                topology: self.topology.lock().clone(),
                complete: true,
                observation_id: 1,
                identities: BTreeMap::new(),
                changed_display_ids: BTreeSet::new(),
            })
        }

        fn commit_physical_display_observation(
            &mut self,
            observation_id: u64,
        ) -> Result<(), CaptureError> {
            assert_eq!(observation_id, 1);
            let topology = self.topology.lock().clone();
            let live_ids: BTreeSet<u32> = topology
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect();
            self.bound_display_ids
                .lock()
                .retain(|display_id| live_ids.contains(display_id));
            Ok(())
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(None)
        }

        fn reconfigure_target(&mut self, _target: CaptureTarget) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    fn authenticate_passwordless_engine(
        engine: &mut HostSessionEngine,
        session_id: u64,
        active_display_ids: Vec<u32>,
    ) {
        engine.set_session_id(session_id);
        let actions = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "e06-hotplug-client".into(),
                password_proof_sha256: [0; 32],
                requested_mode: SessionViewMode::FullDesktop { active_display_ids },
            })
            .expect("authenticate passwordless hotplug engine");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        let _ = settle_legacy_caps(engine);
    }

    fn complete_physical_observation(
        topology: DisplayTopology,
    ) -> Result<PhysicalTopologyRefresh, CaptureError> {
        Ok(PhysicalTopologyRefresh {
            topology,
            complete: true,
        })
    }

    fn partial_physical_observation(
        topology: DisplayTopology,
    ) -> Result<PhysicalTopologyRefresh, CaptureError> {
        Ok(PhysicalTopologyRefresh {
            topology,
            complete: false,
        })
    }

    /// Feeds one differing observation twice and returns the second poll's actions.
    fn confirm_physical_topology_change(
        engine: &mut HostSessionEngine,
        observed: DisplayTopology,
    ) -> Vec<SessionOutboundAction> {
        let first =
            engine.poll_physical_topology_updates(complete_physical_observation(observed.clone()));
        assert!(
            first.is_empty(),
            "first differing physical observation must be debounced: {first:?}"
        );
        engine.poll_physical_topology_updates(complete_physical_observation(observed))
    }

    #[test]
    fn e06_physical_topology_comparison_tracks_only_physical_hotplug_fields() {
        let base = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 1920, 1080),
                hotplug_descriptor(1, -1920, 0, 2560, 1440),
            ],
            privacy_blank_screen: false,
        };
        let mut privacy_only = base.clone();
        privacy_only.privacy_blank_screen = true;
        assert!(!physical_display_topology_changed(&base, &privacy_only));

        let mut virtual_only = base.clone();
        virtual_only
            .displays
            .push(hotplug_virtual_descriptor(100, 0, 0, 1280, 720));
        assert!(!physical_display_topology_changed(&base, &virtual_only));
        let mut virtual_changed = virtual_only.clone();
        let virtual_last = virtual_changed
            .displays
            .last_mut()
            .expect("virtual display");
        virtual_last.desktop_x = -4096;
        virtual_last.desktop_y = -256;
        virtual_last.width = 800;
        virtual_last.height = 600;
        virtual_last.refresh_hz = 60;
        virtual_last.dpi_scale_percent = 100;
        virtual_last.is_primary = true;
        assert!(!physical_display_topology_changed(
            &virtual_only,
            &virtual_changed
        ));

        let mut reordered = base.clone();
        reordered.displays.reverse();
        assert!(!physical_display_topology_changed(&base, &reordered));

        let mut added = base.clone();
        added
            .displays
            .push(hotplug_descriptor(2, 2560, 0, 1024, 768));
        assert!(physical_display_topology_changed(&base, &added));

        let mut removed = base.clone();
        removed.displays.retain(|display| display.display_id != 1);
        assert!(physical_display_topology_changed(&base, &removed));

        let mut moved = base.clone();
        moved.displays[1].desktop_x = -3000;
        moved.displays[1].desktop_y = -200;
        assert!(physical_display_topology_changed(&base, &moved));

        let mut resized_width = base.clone();
        resized_width.displays[0].width = 2560;
        assert!(physical_display_topology_changed(&base, &resized_width));
        let mut resized_height = base.clone();
        resized_height.displays[0].height = 1440;
        assert!(physical_display_topology_changed(&base, &resized_height));
        let mut refresh = base.clone();
        refresh.displays[0].refresh_hz = 60;
        assert!(physical_display_topology_changed(&base, &refresh));
        let mut dpi = base.clone();
        dpi.displays[0].dpi_scale_percent = 100;
        assert!(physical_display_topology_changed(&base, &dpi));

        let mut primary = base.clone();
        primary.displays[0].is_primary = false;
        primary.displays[1].is_primary = true;
        assert!(physical_display_topology_changed(&base, &primary));

        let mut renumbered = base.clone();
        renumbered.displays[1].display_id = 7;
        assert!(physical_display_topology_changed(&base, &renumbered));

        let mut virtualized = base.clone();
        virtualized.displays[0].is_virtual_idd = true;
        assert!(physical_display_topology_changed(&base, &virtualized));
    }

    #[test]
    fn e06_physical_topology_merge_preserves_virtual_and_os_invisible_fields() {
        let mut previous_physical = hotplug_descriptor(0, 0, 0, 1920, 1080);
        previous_physical.is_seamless_sandbox = true;
        let virtual_descriptor = hotplug_virtual_descriptor(100, 1920, 0, 1280, 720);
        let previous = DisplayTopology {
            displays: vec![previous_physical, virtual_descriptor.clone()],
            privacy_blank_screen: true,
        };
        let observed = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, -2560, -360, 2560, 1440),
                hotplug_virtual_descriptor(100, 0, 0, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let merged = merge_physical_topology(&previous, &observed);
        assert!(merged.privacy_blank_screen);
        let physical = merged
            .displays
            .iter()
            .find(|display| display.display_id == 0)
            .expect("physical display");
        assert_eq!(
            (
                physical.width,
                physical.height,
                physical.desktop_x,
                physical.desktop_y
            ),
            (2560, 1440, -2560, -360)
        );
        assert!(physical.is_seamless_sandbox);
        let virtual_output = merged
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .expect("virtual display");
        assert_eq!(virtual_output, &virtual_descriptor);
        assert!(physical_display_topology_changed(&previous, &merged));
    }

    #[test]
    fn e06_physical_display_removal_announces_topology_and_removes_track() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 360),
                hotplug_descriptor(1, 1280, 0, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        assert_eq!(engine.tracks.len(), 2);
        let removed_track_id = engine
            .tracks
            .iter()
            .find_map(|(id, track)| (track.display_id == 1).then_some(*id))
            .expect("track for display 1");
        let kept_track_id = engine
            .tracks
            .iter()
            .find_map(|(id, track)| (track.display_id == 0).then_some(*id))
            .expect("track for display 0");
        let _ = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::SetPrivacyMode {
                    blank_physical_monitors: true,
                    block_physical_input: false,
                    mute_local_speakers: false,
                },
            ))
            .expect("enable privacy blanking");
        assert!(engine.virtual_display.topology().privacy_blank_screen);

        os_topology
            .lock()
            .displays
            .retain(|display| display.display_id != 1);
        let observed = os_topology.lock().clone();
        let actions = confirm_physical_topology_change(&mut engine, observed);
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology),
                _ => None,
            })
            .expect("DisplayTopologyChanged");
        assert!(topology.privacy_blank_screen);
        assert_eq!(
            topology
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id })
                    if *track_id == removed_track_id
            )),
            "expected RemoveVideoTrack for {removed_track_id}, got {actions:?}"
        );
        assert_eq!(engine.track_ids(), vec![kept_track_id]);
        assert_eq!(engine.virtual_display.topology(), topology);
        let again = engine.poll_physical_topology_updates(complete_physical_observation(
            os_topology.lock().clone(),
        ));
        assert!(
            again.is_empty(),
            "unchanged topology must not notify: {again:?}"
        );
    }

    #[test]
    fn e06_physical_display_addition_announces_topology_and_creates_track() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        assert_eq!(engine.tracks.len(), 1);
        let original_track_id = engine.track_ids()[0];

        os_topology
            .lock()
            .displays
            .push(hotplug_descriptor(1, -1280, -360, 800, 600));
        let actions = confirm_physical_topology_change(&mut engine, os_topology.lock().clone());
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology),
                _ => None,
            })
            .expect("DisplayTopologyChanged");
        assert_eq!(topology.displays.len(), 2);
        assert!(
            topology
                .displays
                .iter()
                .any(|display| display.display_id == 1
                    && display.desktop_x == -1280
                    && display.desktop_y == -360)
        );
        let config = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                    if config.target_id == 1 =>
                {
                    Some(config)
                }
                _ => None,
            })
            .expect("ConfigureVideoTrack for the new display");
        assert_eq!((config.width, config.height), (800, 600));
        assert_eq!(engine.tracks.len(), 2);
        assert!(engine.track_ids().contains(&original_track_id));
        let new_track_id = engine
            .tracks
            .iter()
            .find_map(|(id, track)| (track.display_id == 1).then_some(*id))
            .expect("track for the new display");
        assert_ne!(new_track_id, original_track_id);
        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(
                    os_topology.lock().clone(),
                ))
                .is_empty()
        );
    }

    #[test]
    fn e06_physical_poll_ignores_unchanged_privacy_only_and_virtual_only_observations() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(
                    os_topology.lock().clone(),
                ))
                .is_empty()
        );

        let mut privacy_only = os_topology.lock().clone();
        privacy_only.privacy_blank_screen = true;
        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(privacy_only))
                .is_empty()
        );
        assert!(!engine.virtual_display.topology().privacy_blank_screen);

        let before_displays = engine.virtual_display.topology().displays.clone();
        let mut virtual_only = os_topology.lock().clone();
        virtual_only
            .displays
            .push(hotplug_virtual_descriptor(100, 0, 0, 1280, 720));
        let actions =
            engine.poll_physical_topology_updates(complete_physical_observation(virtual_only));
        assert!(
            actions.is_empty(),
            "virtual-only change must not notify: {actions:?}"
        );
        assert_eq!(engine.virtual_display.topology().displays, before_displays);
        assert_eq!(engine.tracks.len(), 1);

        let actions = engine.poll_physical_topology_updates(Err(CaptureError::Platform(
            "simulated topology enumeration failure".into(),
        )));
        assert!(actions.is_empty());
        assert_eq!(engine.virtual_display.topology().displays, before_displays);
        assert_eq!(engine.tracks.len(), 1);
    }

    #[test]
    fn e06_physical_poll_skips_unauthenticated_sessions() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        engine.set_session_id(0xE06);
        assert!(!engine.is_authenticated());
        let before_topology = engine.virtual_display.topology().clone();
        let before_tracks = engine.track_ids();
        os_topology
            .lock()
            .displays
            .push(hotplug_descriptor(1, 640, 0, 800, 600));
        let actions = engine.poll_physical_topology_updates(complete_physical_observation(
            os_topology.lock().clone(),
        ));
        assert!(actions.is_empty());
        assert_eq!(engine.virtual_display.topology(), &before_topology);
        assert_eq!(engine.track_ids(), before_tracks);
        let failed = engine.poll_physical_topology_updates(Err(CaptureError::Platform(
            "ignored unauthenticated failure".into(),
        )));
        assert!(failed.is_empty());
    }

    #[test]
    fn e06_physical_poll_respects_capability_barrier_before_track_announcements() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        engine.set_session_id(0xE06);
        let t0 = Instant::now();
        let auth = engine
            .handle_control_message_at(
                ControlMessage::Authenticate {
                    device_id: "e06-caps-client".into(),
                    password_proof_sha256: [0; 32],
                    requested_mode: SessionViewMode::FullDesktop {
                        active_display_ids: Vec::new(),
                    },
                },
                t0,
            )
            .expect("authenticate before capabilities settle");
        assert!(auth.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(engine.waiting_for_client_codec_caps());
        os_topology
            .lock()
            .displays
            .push(hotplug_descriptor(1, 640, 0, 800, 600));
        let actions = confirm_physical_topology_change(&mut engine, os_topology.lock().clone());
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(_))
        )));
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(
                    ControlMessage::ConfigureVideoTrack(_)
                        | ControlMessage::RemoveVideoTrack { .. }
                )
            )),
            "tracks must not be announced before capabilities settle: {actions:?}"
        );
        assert_eq!(engine.tracks.len(), 1);
        assert!(engine.virtual_display.find_display(1).is_some());

        let actions = engine.poll_client_codec_caps_wait_at(t0 + CAPS_WAIT);
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                if config.target_id == 1
        )));
        assert_eq!(engine.tracks.len(), 2);
    }

    #[test]
    fn e06_physical_poll_preserves_session_virtual_displays_and_flags() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06, vec![0]);
        let _ = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::SetPrivacyMode {
                    blank_physical_monitors: true,
                    block_physical_input: true,
                    mute_local_speakers: false,
                },
            ))
            .expect("enable privacy");
        let created = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: true,
                },
            ))
            .expect("create sandbox virtual display");
        assert!(created.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(_))
        )));
        let virtual_before = engine
            .virtual_display
            .topology()
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .cloned()
            .expect("session virtual display");
        assert!(virtual_before.is_seamless_sandbox);
        assert!(engine.virtual_display.topology().privacy_blank_screen);
        let track_ids_before = engine.track_ids();

        os_topology
            .lock()
            .displays
            .push(hotplug_descriptor(1, -1024, 0, 800, 600));
        let actions = confirm_physical_topology_change(&mut engine, os_topology.lock().clone());
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology.clone()),
                _ => None,
            })
            .expect("DisplayTopologyChanged");
        assert!(topology.privacy_blank_screen);
        assert!(
            topology
                .displays
                .iter()
                .any(|display| display.display_id == 1 && display.desktop_x == -1024)
        );
        let virtual_after = topology
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .expect("virtual display preserved");
        assert_eq!(virtual_after, &virtual_before);
        assert_eq!(
            engine
                .virtual_display
                .topology()
                .displays
                .iter()
                .find(|display| display.is_virtual_idd),
            Some(&virtual_before)
        );
        assert_eq!(engine.track_ids(), track_ids_before);

        // OS observations that omit or rewrite the virtual output must not touch it.
        let mut os_rewrite = os_topology.lock().clone();
        os_rewrite
            .displays
            .retain(|display| display.display_id != virtual_before.display_id);
        let mut wrong_virtual = hotplug_descriptor(virtual_before.display_id, 4096, 4096, 640, 480);
        wrong_virtual.is_virtual_idd = true;
        os_rewrite.displays.push(wrong_virtual);
        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(os_rewrite))
                .is_empty()
        );
        let virtual_still = engine
            .virtual_display
            .topology()
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .cloned()
            .expect("virtual display still present");
        assert_eq!(virtual_still, virtual_before);
    }

    #[test]
    fn e06_ghost_display_tombstone_filters_switch_and_privacy_topology() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 360),
                hotplug_virtual_descriptor(100, 640, 0, 1280, 720),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        assert!(engine.tracks.values().any(|track| track.display_id == 100));
        // Simulate a removed IDD output that one OS revalidation branch still returns.
        engine.excluded_display_ids.insert(100);
        engine.mapped_display_ids = Some(vec![100]);

        let switched = engine
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: Vec::new(),
                },
            ))
            .expect("ordinary view switch");
        assert!(engine.mapped_display_ids.is_none());
        assert!(!engine.tracks.values().any(|track| track.display_id == 100));
        assert!(!switched.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                if config.target_id == 100
        )));

        let privacy = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled: true },
            ))
            .expect("privacy topology update");
        assert!(privacy.iter().all(|action| match action {
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
            }
            _ => true,
        }));
    }

    #[test]
    fn e06_physical_transient_absence_is_debounced_until_two_consistent_polls() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 360),
                hotplug_descriptor(1, 1280, 0, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial.clone());
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        let track_ids_before = engine.track_ids();
        let mut removed = initial.clone();
        removed.displays.retain(|display| display.display_id != 1);

        let first =
            engine.poll_physical_topology_updates(complete_physical_observation(removed.clone()));
        assert!(
            first.is_empty(),
            "a single missing poll must be debounced: {first:?}"
        );
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert_eq!(engine.track_ids(), track_ids_before);

        let recovered =
            engine.poll_physical_topology_updates(complete_physical_observation(initial.clone()));
        assert!(
            recovered.is_empty(),
            "a recovered observation must not announce changes: {recovered:?}"
        );
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert_eq!(engine.track_ids(), track_ids_before);

        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(removed.clone()))
                .is_empty()
        );
        let actions = engine.poll_physical_topology_updates(complete_physical_observation(removed));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
        )));
        assert_eq!(engine.virtual_display.topology().displays.len(), 1);
        assert_eq!(engine.track_ids().len(), 1);
    }

    #[test]
    fn e06_physical_partial_snapshot_never_removes_and_restarts_debounce() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 360),
                hotplug_descriptor(1, 1280, 0, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial.clone());
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        let mut removed = initial.clone();
        removed.displays.retain(|display| display.display_id != 1);
        let mut partial_added = initial.clone();
        partial_added
            .displays
            .push(hotplug_descriptor(2, 1920, 0, 1024, 768));

        let addition =
            engine.poll_physical_topology_updates(partial_physical_observation(partial_added));
        assert!(addition.is_empty());
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert_eq!(engine.track_ids().len(), 2);

        let partial_removal =
            engine.poll_physical_topology_updates(partial_physical_observation(removed.clone()));
        assert!(
            partial_removal.is_empty(),
            "a partial snapshot must not remove a live display"
        );
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert_eq!(engine.track_ids().len(), 2);

        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(removed.clone()))
                .is_empty()
        );
        assert!(
            engine
                .poll_physical_topology_updates(partial_physical_observation(removed.clone()))
                .is_empty()
        );
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(removed.clone()))
                .is_empty()
        );
        assert_eq!(engine.virtual_display.topology(), &initial);
        let actions = engine.poll_physical_topology_updates(complete_physical_observation(removed));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
        )));
        assert_eq!(engine.virtual_display.topology().displays.len(), 1);
    }

    #[test]
    fn e06_physical_poll_failure_clears_pending_confirmation_and_keeps_topology() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 360),
                hotplug_descriptor(1, 1280, 0, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial.clone());
        authenticate_passwordless_engine(&mut engine, 0xE06, Vec::new());
        let mut removed = initial.clone();
        removed.displays.retain(|display| display.display_id != 1);

        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(removed.clone()))
                .is_empty()
        );
        let failed = engine.poll_physical_topology_updates(Err(CaptureError::Platform(
            "physical display topology poll timed out after 2000 ms".into(),
        )));
        assert!(failed.is_empty());
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert_eq!(engine.track_ids().len(), 2);

        // The failure cleared the pending confirmation: one complete omission stays silent.
        assert!(
            engine
                .poll_physical_topology_updates(complete_physical_observation(removed.clone()))
                .is_empty()
        );
        assert_eq!(engine.virtual_display.topology(), &initial);
        let actions = engine.poll_physical_topology_updates(complete_physical_observation(removed));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
        )));
        assert_eq!(engine.virtual_display.topology().displays.len(), 1);
    }

    #[test]
    fn e06_identity_reuse_pauses_old_track_before_confirmation_and_replaces_generation() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial.clone());
        authenticate_passwordless_engine(&mut engine, 0xE06, vec![0]);
        let old_track_id = engine.track_ids()[0];
        let mut replacement = hotplug_descriptor(0, 0, 0, 640, 360);
        replacement.name = r"\\.\DISPLAY2".into();
        let observed = DisplayTopology {
            displays: vec![replacement],
            privacy_blank_screen: false,
        };
        let observation = PhysicalTopologyObservation {
            topology: observed,
            complete: true,
            observation_id: 7,
            identities: BTreeMap::from([(
                0,
                crate::capture_dxgi_wgc::PhysicalOutputIdentity {
                    adapter_luid_high: 2,
                    adapter_luid_low: 3,
                    device_name: r"\\.\DISPLAY2".into(),
                    monitor_device_path: Some("monitor-b".into()),
                    container_id: Some(0xB),
                },
            )]),
            changed_display_ids: BTreeSet::from([0]),
        };

        let epoch_before_observation = engine.media.current();
        assert!(
            engine
                .poll_physical_topology_observation(Ok(observation.clone()))
                .is_empty()
        );
        assert_eq!(engine.media.current(), epoch_before_observation + 1);
        assert_eq!(engine.track_ids(), vec![old_track_id]);
        assert_eq!(engine.virtual_display.topology(), &initial);
        assert!(engine.suspended_physical_displays.contains(&0));
        assert!(
            engine
                .capture_and_encode_video_only()
                .expect("suspended old track yields an empty tick")
                .frames
                .is_empty(),
            "the first changed observation must stop the old physical binding"
        );

        let actions = engine.poll_physical_topology_observation(Ok(observation));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id })
                if *track_id == old_track_id
        )));
        let new_track_id = engine.track_ids()[0];
        assert_ne!(new_track_id, old_track_id);
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                if config.track_id == new_track_id
        )));
        assert!(engine.suspended_physical_displays.is_empty());
    }

    #[tokio::test]
    async fn e06_physical_refresh_timeout_keeps_topology_and_prevents_overlapping_polls() {
        struct ReleaseGuard(std::sync::mpsc::Sender<()>);
        impl Drop for ReleaseGuard {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
        let refresh_calls = Arc::new(Mutex::new(0usize));
        let capture: Arc<Mutex<Box<dyn FrameCaptureBackend>>> =
            Arc::new(Mutex::new(Box::new(BlockingRefreshCapture {
                topology: initial.clone(),
                refresh_calls: Arc::clone(&refresh_calls),
                entered: Some(entered_tx),
                release: release_rx,
                finished: Some(finished_tx),
            })));
        let in_flight = Arc::new(AtomicBool::new(false));
        let release_guard = ReleaseGuard(release_tx);

        let poll_task = tokio::spawn(refresh_physical_topology_off_lock(
            Arc::clone(&capture),
            Arc::clone(&in_flight),
            Duration::from_millis(20),
        ));
        entered_rx.await.expect("blocking refresh must start");
        let timed_out = poll_task.await.expect("poll task must finish");
        assert!(
            matches!(
                timed_out,
                Err(CaptureError::Platform(ref message)) if message.contains("timed out")
            ),
            "blocked refresh must time out: {timed_out:?}"
        );
        assert!(
            in_flight.load(Ordering::Acquire),
            "timed-out blocking work must keep the in-flight flag until it returns"
        );
        assert_eq!(*refresh_calls.lock(), 1);

        let overlapping = refresh_physical_topology_off_lock(
            Arc::clone(&capture),
            Arc::clone(&in_flight),
            Duration::from_secs(1),
        )
        .await;
        assert!(
            matches!(
                overlapping,
                Err(CaptureError::Platform(ref message)) if message.contains("still running")
            ),
            "overlapping poll must be rejected: {overlapping:?}"
        );
        assert_eq!(
            *refresh_calls.lock(),
            1,
            "overlapping poll must not invoke the backend"
        );

        release_guard.0.send(()).expect("release blocked refresh");
        finished_rx.await.expect("blocking refresh must finish");
        tokio::time::timeout(Duration::from_secs(1), async {
            while in_flight.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("in-flight guard must clear after blocking work returns");

        let recovered = refresh_physical_topology_off_lock(
            Arc::clone(&capture),
            Arc::clone(&in_flight),
            Duration::from_secs(1),
        )
        .await
        .expect("poll after the stalled task exits must succeed");
        assert_eq!(recovered.topology, initial);
        assert!(recovered.complete);
        assert_eq!(*refresh_calls.lock(), 2);
        drop(release_guard);
    }

    #[tokio::test]
    async fn e06_stalled_enumeration_does_not_trap_engine_lock_in_video_thread() {
        struct ReleaseGuard(std::sync::mpsc::Sender<()>);
        impl Drop for ReleaseGuard {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_guard = ReleaseGuard(release_tx);
        let (finished_tx, _finished_rx) = tokio::sync::oneshot::channel();
        let refresh_calls = Arc::new(Mutex::new(0usize));
        let capture = BlockingRefreshCapture {
            topology: initial,
            refresh_calls,
            entered: Some(entered_tx),
            release: release_rx,
            finished: Some(finished_tx),
        };
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(capture),
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("engine with blocking topology capture");
        authenticate_passwordless_engine(&mut engine, 0xE06, vec![0]);
        let capture_handle = engine.capture_handle();
        let engine = Arc::new(Mutex::new(engine));
        let in_flight = Arc::new(AtomicBool::new(false));
        let poll = tokio::spawn(refresh_physical_topology_off_lock(
            capture_handle,
            Arc::clone(&in_flight),
            Duration::from_secs(5),
        ));
        tokio::time::timeout(Duration::from_secs(1), entered_rx)
            .await
            .expect("enumeration entered")
            .expect("enumeration signal");

        let media_engine = Arc::clone(&engine);
        let media_task = tokio::task::spawn_blocking(move || {
            let mut guard = media_engine.lock();
            guard.capture_and_encode_video_only()
        });
        let media = tokio::time::timeout(Duration::from_millis(250), media_task)
            .await
            .expect("video thread must skip a busy capture lock while holding the engine lock")
            .expect("media task join")
            .expect("media tick");
        assert!(media.frames.is_empty());
        assert!(
            engine.try_lock().is_some(),
            "control must recover the engine lock while enumeration remains stalled"
        );

        drop(release_guard);
        tokio::time::timeout(Duration::from_secs(1), poll)
            .await
            .expect("released enumeration finishes")
            .expect("poll task join")
            .expect("poll result");
    }

    #[tokio::test]
    async fn e06_physical_observation_prunes_bindings_only_after_explicit_commit() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 360),
                hotplug_descriptor(1, 1280, 0, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let topology = Arc::new(Mutex::new(initial.clone()));
        let bound_display_ids = Arc::new(Mutex::new(std::collections::BTreeSet::from([0u32, 1])));
        let refresh_calls = Arc::new(Mutex::new(0usize));
        let enumerate_calls = Arc::new(Mutex::new(0usize));
        let capture: Arc<Mutex<Box<dyn FrameCaptureBackend>>> =
            Arc::new(Mutex::new(Box::new(BindingRefreshCapture {
                topology: Arc::clone(&topology),
                bound_display_ids: Arc::clone(&bound_display_ids),
                refresh_calls: Arc::clone(&refresh_calls),
                enumerate_calls: Arc::clone(&enumerate_calls),
            })));
        let in_flight = Arc::new(AtomicBool::new(false));

        let initial_refresh = refresh_physical_topology_off_lock(
            Arc::clone(&capture),
            Arc::clone(&in_flight),
            Duration::from_secs(1),
        )
        .await
        .expect("initial physical refresh");
        assert!(initial_refresh.complete);
        assert_eq!(initial_refresh.topology, initial);
        assert_eq!(*refresh_calls.lock(), 1);
        assert_eq!(
            *enumerate_calls.lock(),
            0,
            "physical polling must use the dedicated observation entry"
        );
        assert_eq!(
            *bound_display_ids.lock(),
            std::collections::BTreeSet::from([0u32, 1])
        );

        topology
            .lock()
            .displays
            .retain(|display| display.display_id != 1);
        let after_removal = refresh_physical_topology_off_lock(
            Arc::clone(&capture),
            Arc::clone(&in_flight),
            Duration::from_secs(1),
        )
        .await
        .expect("refresh after physical removal");
        assert!(after_removal.complete);
        assert_eq!(after_removal.topology.displays.len(), 1);
        assert_eq!(*refresh_calls.lock(), 2);
        assert_eq!(*enumerate_calls.lock(), 0);
        assert_eq!(
            *bound_display_ids.lock(),
            std::collections::BTreeSet::from([0u32, 1]),
            "read-only observation must not release a live binding"
        );
        capture
            .lock()
            .commit_physical_display_observation(after_removal.observation_id)
            .expect("commit confirmed observation");
        assert_eq!(
            *bound_display_ids.lock(),
            std::collections::BTreeSet::from([0u32]),
            "only the explicit commit releases the disappeared binding"
        );
    }

    #[test]
    fn empty_access_password_is_treated_as_passwordless_open_host() {
        let mut cfg = HostConfig::default();
        assert!(cfg.effective_access_password().is_none());

        cfg.access_password = Some(String::new());
        assert!(cfg.effective_access_password().is_none());

        cfg.access_password = Some("Secret99".into());
        assert_eq!(cfg.effective_access_password(), Some("Secret99"));

        cfg.access_password = Some(String::new());
        let mut engine = HostSessionEngine::new_synthetic_rtx5070ti(cfg, 640, 360)
            .expect("synthetic host engine");
        engine.set_session_id(42);
        let out = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "open-client".into(),
                password_proof_sha256: compute_salted_password_proof_sha256("anything", 42),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            })
            .expect("open-host auth handled");
        assert!(engine.is_authenticated());
        assert!(out.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
    }

    #[derive(Default)]
    struct AudioGenerationState {
        transitions: Vec<bool>,
        pending_old_packets: usize,
    }

    struct AudioGenerationCapture {
        state: Arc<Mutex<AudioGenerationState>>,
        scope: AudioCaptureScope,
    }

    impl AudioCaptureBackend for AudioGenerationCapture {
        fn reconfigure_scope(
            &mut self,
            scope: AudioCaptureScope,
        ) -> Result<(), crate::audio_wasapi::AudioError> {
            self.scope = scope;
            self.state.lock().pending_old_packets = 0;
            Ok(())
        }

        fn set_enabled(&mut self, enabled: bool) -> Result<(), crate::audio_wasapi::AudioError> {
            let mut state = self.state.lock();
            state.transitions.push(enabled);
            state.pending_old_packets = 0;
            Ok(())
        }

        fn current_scope(&self) -> AudioCaptureScope {
            self.scope
        }

        fn read_next_packet(
            &mut self,
        ) -> Result<Option<AudioPacket>, crate::audio_wasapi::AudioError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn audio_mute_resume_and_scope_advance_wire_generations_once() {
        let state = Arc::new(Mutex::new(AudioGenerationState::default()));
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let capture = SyntheticTestCaptureBackend::new(640, 360, gpu.adapter_name.clone());
        let audio = AudioGenerationCapture {
            state: Arc::clone(&state),
            scope: AudioCaptureScope::SystemGlobal,
        };
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(capture),
            Box::new(audio),
            gpu,
            None,
        )
        .expect("audio generation engine");
        engine.set_session_id(0xA010);
        engine
            .handle_control_message(auth_message("audio-generation", [0; 32]))
            .expect("authenticate");
        settle_legacy_caps(&mut engine);
        let media = Arc::clone(&engine.media);
        let initial_epoch = media.current_audio_epoch();
        assert_eq!(initial_epoch, 1);
        let audio_config = |enabled| ControlMessage::AudioConfig {
            enabled,
            codec: AudioCodec::PcmI16Lossless,
            sample_rate_hz: 48_000,
            channels: 2,
        };
        let engine = Arc::new(Mutex::new(engine));

        state.lock().pending_old_packets = 1;
        apply_audio_config_command(&engine, audio_config(false))
            .await
            .expect("mute audio");
        assert!(!engine.lock().audio_enabled);
        assert_eq!(state.lock().pending_old_packets, 0);
        let muted_epoch = media.current_audio_epoch();
        assert_eq!(muted_epoch, initial_epoch + 1);
        apply_audio_config_command(&engine, audio_config(false))
            .await
            .expect("duplicate audio disable");
        assert_eq!(media.current_audio_epoch(), muted_epoch);
        assert_eq!(state.lock().transitions, vec![false]);
        assert!(
            engine
                .lock()
                .drain_audio_packets()
                .expect("muted drain")
                .is_empty()
        );

        state.lock().pending_old_packets = 1;
        apply_audio_config_command(&engine, audio_config(true))
            .await
            .expect("resume audio");
        assert!(engine.lock().audio_enabled);
        assert_eq!(state.lock().pending_old_packets, 0);
        let resumed_epoch = media.current_audio_epoch();
        assert_eq!(resumed_epoch, muted_epoch + 1);
        apply_audio_config_command(&engine, audio_config(true))
            .await
            .expect("duplicate audio enable");
        assert_eq!(media.current_audio_epoch(), resumed_epoch);
        assert_eq!(state.lock().transitions, vec![false, true]);
        assert!(
            engine
                .lock()
                .drain_audio_packets()
                .expect("new generation drain")
                .is_empty()
        );

        let isolated = AudioCaptureScope::ProcessIsolated { root_pid: 42 };
        engine.lock().request_audio_scope(isolated);
        let scope_epoch = media.current_audio_epoch();
        assert_eq!(scope_epoch, resumed_epoch + 1);
        assert!(!media.audio_is_ready());
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        submit_pending_audio_scope(&engine, &lifecycle);
        lifecycle.flush_future().await;
        assert_eq!(media.audio_applied_epoch(), scope_epoch);
        assert!(media.audio_is_ready());
        let audio = engine.lock().audio_handle();
        assert_eq!(audio.lock().current_scope(), isolated);
        engine.lock().request_audio_scope(isolated);
        assert_eq!(media.current_audio_epoch(), scope_epoch);
        assert!(engine.lock().take_pending_audio_scope().is_none());
        lifecycle.abort();
    }

    fn session_mode() -> SessionViewMode {
        SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        }
    }

    fn local_auth_engine(password: &str, session_id: u64) -> HostSessionEngine {
        local_auth_engine_with(
            password,
            session_id,
            Arc::new(Mutex::new(AuthThrottle::new())),
            AuthPeerSource::SharedOrUnknown,
        )
    }

    fn local_auth_engine_with(
        password: &str,
        session_id: u64,
        throttle: Arc<Mutex<AuthThrottle>>,
        peer_source: AuthPeerSource,
    ) -> HostSessionEngine {
        let cfg = HostConfig {
            access_password: Some(password.into()),
            dry_run_power: true,
            ..HostConfig::default()
        };
        let mut engine = HostSessionEngine::new_synthetic_rtx5070ti(cfg, 640, 360)
            .expect("synthetic host engine");
        engine.set_session_id(session_id);
        engine.auth_throttle = throttle;
        engine.set_auth_peer_source(peer_source);
        engine
    }

    fn direct_ip(last: u8) -> AuthPeerSource {
        AuthPeerSource::Direct(IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)))
    }

    fn auth_message(device_id: &str, proof: [u8; 32]) -> ControlMessage {
        ControlMessage::Authenticate {
            device_id: device_id.to_owned(),
            password_proof_sha256: proof,
            requested_mode: session_mode(),
        }
    }

    fn legacy_caps_message() -> ControlMessage {
        legacy_caps_message_for(&ClientCodecCaps::default())
    }

    fn legacy_caps_message_for(caps: &ClientCodecCaps) -> ControlMessage {
        ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilities {
            supports_hevc_444_hw: caps.supports_hevc_444_hw,
            supports_av1_444_hw: caps.supports_av1_444_hw,
            supports_dual_nv12_shader: caps.supports_dual_nv12_shader,
            supports_hdr10: caps.supports_hdr10,
            max_refresh_hz: caps.max_refresh_hz,
        })
    }

    fn client_caps_message(caps: &ClientCodecCaps) -> ControlMessage {
        match caps.supports_420 {
            Some(supports_420) => {
                ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: caps.supports_hevc_444_hw,
                    supports_av1_444_hw: caps.supports_av1_444_hw,
                    supports_dual_nv12_shader: caps.supports_dual_nv12_shader,
                    supports_hdr10: caps.supports_hdr10,
                    max_refresh_hz: caps.max_refresh_hz,
                    supports_420,
                })
            }
            None => legacy_caps_message_for(caps),
        }
    }

    fn settle_legacy_caps(engine: &mut HostSessionEngine) -> Vec<SessionOutboundAction> {
        let now = Instant::now();
        let waiting = engine
            .handle_control_message_at(legacy_caps_message(), now)
            .expect("apply legacy codec capabilities");
        assert!(!waiting.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        engine.poll_client_codec_caps_wait_at(now + CAPS_V2_GRACE)
    }

    #[test]
    fn e10_authentication_waits_for_capabilities_before_tracks_or_media() {
        let mut engine = local_auth_engine("", 0xE10C0);
        let t0 = Instant::now();
        let actions = engine
            .handle_control_message_at(auth_message("caps-wait", [0; 32]), t0)
            .expect("authenticate without capabilities");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert_eq!(
            engine.codec_negotiation,
            ClientCodecNegotiationState::WaitingForCapabilities {
                deadline: t0 + CAPS_WAIT
            }
        );
        let prebuilt_tracks = engine.track_ids();
        assert!(
            !prebuilt_tracks.is_empty(),
            "constructor validation tracks remain internal"
        );
        assert!(engine.ensure_tracks().is_empty());
        assert_eq!(engine.track_ids(), prebuilt_tracks);

        let media = engine
            .capture_and_encode()
            .expect("capability wait produces an empty media tick");
        assert!(media.frames.is_empty());
        assert!(media.cursors.is_empty());
        assert!(media.audio.is_none());
        assert!(media.audio_packets.is_empty());

        let track_id = prebuilt_tracks[0];
        let before = engine
            .track_encoder(track_id)
            .expect("prebuilt track")
            .config()
            .clone();
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            before.codec,
            before.chroma,
            before.bit_depth,
            before.quality_mode,
        );
        let before_epoch = engine.media.current();
        assert!(
            engine
                .handle_control_message_at(
                    ControlMessage::ConfigureVideoTrack(track_cfg),
                    t0 + Duration::from_millis(1),
                )
                .expect("explicit configuration is gated")
                .is_empty()
        );
        assert_eq!(engine.media.current(), before_epoch);
        assert_eq!(
            engine
                .track_encoder(track_id)
                .expect("prebuilt track")
                .config()
                .target_fps,
            before.target_fps
        );
        let switched = engine
            .handle_control_message_at(
                ControlMessage::SwitchViewMode(session_mode()),
                t0 + Duration::from_millis(2),
            )
            .expect("view changes defer track announcements");
        assert!(!switched.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert!(engine.take_pending_track_configs().is_empty());
    }

    #[test]
    fn e10_legacy_capabilities_wait_for_bounded_v2_grace_before_tracks() {
        let mut engine = local_auth_engine("", 0xE10C1);
        let t0 = Instant::now();
        engine
            .handle_control_message_at(auth_message("legacy-caps", [0; 32]), t0)
            .expect("authenticate");
        let legacy_at = t0 + Duration::from_millis(1);
        let grace_deadline = legacy_at + CAPS_V2_GRACE;
        let track_id = engine.track_ids()[0];
        let config_before_legacy = engine
            .track_encoder(track_id)
            .expect("prebuilt track")
            .config()
            .clone();
        let epoch_before_legacy = engine.media.current();
        let actions = engine
            .handle_control_message_at(legacy_caps_message(), legacy_at)
            .expect("first legacy capabilities");
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert_eq!(
            engine.codec_negotiation,
            ClientCodecNegotiationState::WaitingForV2 {
                deadline: grace_deadline
            }
        );
        assert_eq!(
            engine
                .track_encoder(track_id)
                .expect("prebuilt track")
                .config(),
            &config_before_legacy,
            "legacy candidates must not reconfigure an encoder during the V2 grace"
        );
        assert_eq!(engine.media.current(), epoch_before_legacy);
        assert!(!engine.tracks[&track_id].health.quarantined);
        assert!(
            engine
                .capture_and_encode_video_only()
                .expect("V2 grace media tick")
                .frames
                .is_empty()
        );

        // Repeated legacy feedback may update capabilities but cannot extend the bounded grace.
        let duplicate = engine
            .handle_control_message_at(
                legacy_caps_message(),
                legacy_at + Duration::from_millis(250),
            )
            .expect("duplicate legacy capabilities");
        assert!(duplicate.is_empty());
        assert_eq!(
            engine.codec_negotiation,
            ClientCodecNegotiationState::WaitingForV2 {
                deadline: grace_deadline
            }
        );
        assert!(
            engine
                .poll_client_codec_caps_wait_at(grace_deadline - Duration::from_millis(1))
                .is_empty()
        );
        assert!(
            engine
                .capture_and_encode_video_only()
                .expect("pre-grace-deadline media tick")
                .frames
                .is_empty()
        );

        let actions = engine.poll_client_codec_caps_wait_at(grace_deadline);
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.codec == VideoCodec::H264 && cfg.chroma == ChromaFormat::Yuv420
        )));
        assert!(!engine.waiting_for_client_codec_caps());
        let media = engine
            .capture_and_encode_video_only()
            .expect("expired V2 grace permits legacy media");
        assert!(!media.frames.is_empty());
    }

    #[test]
    fn e10_legacy_then_v2_within_grace_never_emits_default_h264_media() {
        let mut engine = local_auth_engine("", 0xE10C2);
        let t0 = Instant::now();
        engine
            .handle_control_message_at(auth_message("v2-only-caps", [0; 32]), t0)
            .expect("authenticate");
        assert!(
            engine
                .capture_and_encode_video_only()
                .expect("waiting media tick")
                .frames
                .is_empty(),
            "no default H.264 frame may precede V2"
        );
        let legacy_at = t0 + Duration::from_millis(1);
        let legacy = engine
            .handle_control_message_at(legacy_caps_message(), legacy_at)
            .expect("legacy capabilities precede V2");
        assert!(!legacy.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert!(
            engine
                .capture_and_encode_video_only()
                .expect("V2 grace remains gated")
                .frames
                .is_empty()
        );
        let caps = client_caps_v2(true, false, true, false, false, true, false);
        let actions = engine
            .handle_control_message_at(
                client_caps_message(&caps),
                legacy_at + Duration::from_millis(1),
            )
            .expect("V2 arrives inside the post-legacy grace");
        let track_id = engine.track_ids()[0];
        let cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(cfg.codec, VideoCodec::Hevc);
        assert_eq!(cfg.chroma, ChromaFormat::Yuv444Native);
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(announced))
                if announced.codec == VideoCodec::Hevc
                    && announced.chroma == ChromaFormat::Yuv444Native
        )));
        let media = engine
            .capture_and_encode_video_only()
            .expect("V2 capabilities permit media");
        let frame = media
            .frames
            .iter()
            .find(|frame| frame.track_id == track_id)
            .expect("V2 frame");
        assert_eq!(frame.frame.format_tag, cfg.format_tag());
        assert_ne!(
            frame.frame.format_tag,
            (2 << 4) | 2,
            "H.264 4:2:0 is forbidden"
        );
    }

    #[test]
    fn e10_caps_wait_timeout_releases_legacy_defaults_with_explicit_clock() {
        let mut engine = local_auth_engine("", 0xE10C3);
        let t0 = Instant::now();
        engine
            .handle_control_message_at(auth_message("caps-timeout", [0; 32]), t0)
            .expect("authenticate");
        assert!(
            engine
                .poll_client_codec_caps_wait_at(t0 + CAPS_WAIT - Duration::from_millis(1))
                .is_empty()
        );
        assert!(
            engine
                .capture_and_encode_video_only()
                .expect("pre-deadline tick")
                .frames
                .is_empty()
        );
        let actions = engine.poll_client_codec_caps_wait_at(t0 + CAPS_WAIT);
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.codec == VideoCodec::H264 && cfg.chroma == ChromaFormat::Yuv420
        )));
        assert!(!engine.waiting_for_client_codec_caps());
        assert!(
            engine
                .poll_client_codec_caps_wait_at(t0 + CAPS_WAIT * 2)
                .is_empty()
        );
        assert!(
            !engine
                .capture_and_encode_video_only()
                .expect("post-deadline media")
                .frames
                .is_empty()
        );
    }

    #[test]
    fn auth_throttle_locks_after_threshold_with_exponential_backoff_and_expiry() {
        let mut throttle = AuthThrottle::new();
        let t0 = Instant::now();
        let source = AuthPeerSource::Direct(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)));

        // Four failures stay below the source threshold and do not throttle the peer IP.
        for _ in 0..AUTH_FAILURE_THRESHOLD - 1 {
            let outcome = throttle.record_failure(source, t0);
            assert!(!outcome.source_locked);
            assert!(throttle.gate_remaining(source, t0).is_none());
        }
        // The fifth failure inside the window triggers the initial 15 s source backoff.
        let outcome = throttle.record_failure(source, t0);
        assert!(outcome.source_locked);
        assert!(!outcome.global_locked);
        assert_eq!(
            throttle.gate_remaining(source, t0 + Duration::from_secs(14)),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            throttle.gate_remaining(source, t0 + Duration::from_secs(15)),
            None,
            "source backoff must expire so the peer can retry"
        );

        // Repeated threshold crossings double the source backoff until the 5 minute cap; once
        // a full failure window passes without failures the level resets to the initial delay.
        // Clear the global bucket between cycles so this test observes only the source bucket.
        let mut now = t0 + Duration::from_secs(16);
        for expected_secs in [30u64, 60, 120, 240, 300, 15] {
            for _ in 0..AUTH_FAILURE_THRESHOLD - 1 {
                assert!(!throttle.record_failure(source, now).source_locked);
            }
            assert!(
                throttle.record_failure(source, now).source_locked,
                "threshold failure must re-throttle the source"
            );
            throttle.global = None;
            assert_eq!(
                throttle.gate_remaining(source, now + Duration::from_secs(expected_secs - 1)),
                Some(Duration::from_secs(1)),
                "source backoff should last {expected_secs}s"
            );
            assert!(
                throttle
                    .gate_remaining(source, now + Duration::from_secs(expected_secs))
                    .is_none(),
                "source backoff should end after {expected_secs}s"
            );
            now += Duration::from_secs(expected_secs + 1);
        }
    }

    #[test]
    fn auth_throttle_success_clears_failures_and_restarts_backoff() {
        let mut throttle = AuthThrottle::new();
        let t0 = Instant::now();
        let source = AuthPeerSource::Direct(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8)));
        for _ in 0..AUTH_FAILURE_THRESHOLD {
            throttle.record_failure(source, t0);
        }
        assert!(throttle.gate_remaining(source, t0).is_some());
        assert!(throttle.global.is_some());

        // A successful authentication clears the source bucket and the global failure state.
        throttle.record_success(source);
        assert!(throttle.sources.is_empty());
        assert!(throttle.global.is_none());
        assert!(throttle.gate_remaining(source, t0).is_none());

        let later = t0 + Duration::from_secs(1);
        for _ in 0..AUTH_FAILURE_THRESHOLD - 1 {
            assert!(!throttle.record_failure(source, later).source_locked);
        }
        assert!(throttle.record_failure(source, later).source_locked);
        assert_eq!(
            throttle.gate_remaining(source, later + Duration::from_secs(14)),
            Some(Duration::from_secs(1)),
            "after a successful auth the backoff must restart at 15 s"
        );
    }

    #[test]
    fn auth_throttle_prunes_expired_entries_and_caps_table_size() {
        let mut throttle = AuthThrottle::new();
        let t0 = Instant::now();
        let stale_ip = IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1));
        let fresh_ip = IpAddr::V4(Ipv4Addr::new(10, 1, 0, 2));
        throttle.record_failure(AuthPeerSource::Direct(stale_ip), t0);
        throttle.record_failure(
            AuthPeerSource::Direct(fresh_ip),
            t0 + AUTH_FAILURE_WINDOW + Duration::from_secs(1),
        );
        assert!(
            !throttle.sources.contains_key(&stale_ip),
            "sources outside the failure window must be pruned"
        );
        assert!(throttle.sources.contains_key(&fresh_ip));

        // Capacity pressure from new source IPs must not evict a source that is actively
        // serving a backoff; unlocked/oldest entries are evicted first.
        let mut throttle = AuthThrottle::new();
        let locked_ip = IpAddr::V4(Ipv4Addr::new(10, 9, 9, 9));
        let locked_source = AuthPeerSource::Direct(locked_ip);
        for _ in 0..AUTH_FAILURE_THRESHOLD {
            throttle.record_failure(locked_source, t0);
        }
        assert!(
            throttle
                .sources
                .get(&locked_ip)
                .is_some_and(|entry| entry.backoff_until.is_some_and(|until| until > t0))
        );
        let total = AUTH_TRACKED_SOURCE_LIMIT + 128;
        let first_new_ip = IpAddr::V4(Ipv4Addr::from(0x0A01_0001u32));
        for index in 0..total as u32 {
            let ip = IpAddr::V4(Ipv4Addr::from(0x0A01_0001u32 + index));
            throttle.record_failure(AuthPeerSource::Direct(ip), t0);
        }
        assert_eq!(
            throttle.sources.len(),
            AUTH_TRACKED_SOURCE_LIMIT,
            "tracked source IPs must stay capped"
        );
        assert!(
            throttle.sources.contains_key(&locked_ip),
            "a throttled source must survive eviction pressure from new sources"
        );
        assert!(!throttle.sources.contains_key(&first_new_ip));
    }

    #[test]
    fn engine_rejected_auth_emits_close_session_and_keeps_commands_gated() {
        let mut engine = local_auth_engine("vault-pw", 77);
        let wrong = compute_salted_password_proof_sha256("wrong", 77);
        let auth = |proof: [u8; 32]| ControlMessage::Authenticate {
            device_id: "attacker".into(),
            password_proof_sha256: proof,
            requested_mode: session_mode(),
        };

        let actions = engine
            .handle_control_message(auth(wrong))
            .expect("rejected auth handled");
        assert!(!engine.is_authenticated());
        let auth_index = actions
            .iter()
            .position(|a| {
                matches!(
                    a,
                    SessionOutboundAction::Control(ControlMessage::AuthResult {
                        accepted: false,
                        reason,
                        ..
                    }) if reason == "invalid access password"
                )
            })
            .expect("rejected AuthResult queued");
        let close_index = actions
            .iter()
            .position(|a| matches!(a, SessionOutboundAction::CloseSession))
            .expect("CloseSession queued after a rejected authentication");
        assert!(
            auth_index < close_index,
            "AuthResult must be queued before CloseSession so the runner can flush it"
        );

        // Commands gated by requires_authenticated_session stay blocked before auth.
        let gated = engine
            .handle_control_message(ControlMessage::SwitchViewMode(session_mode()))
            .expect("gated command");
        assert!(gated.is_empty());

        // The second failure keeps the session below its retry budget; the third reaches it.
        let second = engine
            .handle_control_message(auth(wrong))
            .expect("second failure");
        assert!(second.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == "invalid access password"
        )));
        let third = engine
            .handle_control_message(auth(wrong))
            .expect("third failure");
        assert!(third.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == AUTH_LOCKED_REASON
        )));
        assert!(
            third
                .iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession))
        );
        assert_eq!(engine.session_auth_failures, AUTH_MAX_FAILURES_PER_SESSION);

        // Even the correct password is rejected once the per-session limit is reached.
        let expected = compute_salted_password_proof_sha256("vault-pw", 77);
        let blocked = engine
            .handle_control_message(auth(expected))
            .expect("blocked auth handled");
        assert!(!engine.is_authenticated());
        assert!(blocked.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == AUTH_LOCKED_REASON
        )));
        assert!(
            blocked
                .iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession))
        );
    }

    #[test]
    fn engine_valid_auth_clears_failures_and_global_lockout_expires_with_injected_clock() {
        let t0 = Instant::now();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        let victim_device = "peer-b";
        let attacker_source = direct_ip(1);
        let victim_source = direct_ip(2);

        // An attacker on source IP .1 submits repeated wrong passwords claiming the victim's
        // device_id. Failures are charged to the observed source IP, never to the device_id, so
        // the victim on another source with the same device_id still authenticates.
        for attempt in 0..AUTH_FAILURE_THRESHOLD {
            let session_id = 100 + attempt as u64;
            let mut attacker = local_auth_engine_with(
                "vault-pw",
                session_id,
                Arc::clone(&throttle),
                attacker_source,
            );
            let wrong = compute_salted_password_proof_sha256("bad", session_id);
            let out = attacker
                .handle_control_message_at(auth_message(victim_device, wrong), t0)
                .expect("attacker failure handled");
            assert!(!attacker.is_authenticated());
            assert!(out.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                })
            )));
        }
        assert!(
            throttle
                .lock()
                .gate_remaining(attacker_source, t0 + Duration::from_secs(1))
                .is_some(),
            "the attacker's observed source IP must be throttled"
        );

        let victim_session = 150;
        let right = compute_salted_password_proof_sha256("vault-pw", victim_session);
        let mut victim = local_auth_engine_with(
            "vault-pw",
            victim_session,
            Arc::clone(&throttle),
            victim_source,
        );
        let ok = victim
            .handle_control_message_at(
                auth_message(victim_device, right),
                t0 + Duration::from_secs(1),
            )
            .expect("victim auth handled");
        assert!(
            victim.is_authenticated(),
            "spoofed device_id failures must not lock out the victim's correct password"
        );
        assert!(ok.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(
            !ok.iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession))
        );
        assert_eq!(victim.session_auth_failures, 0);
        {
            let mut guard = throttle.lock();
            assert!(
                guard.global.is_none(),
                "successful auth must clear the global failure counter"
            );
            assert!(
                !guard
                    .sources
                    .contains_key(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)))
            );
            assert!(
                guard
                    .gate_remaining(attacker_source, t0 + Duration::from_secs(1))
                    .is_some(),
                "another client's success must not clear the attacker's source backoff"
            );
        }

        // Failures across distinct source IPs exhaust the device-id-independent global budget;
        // new attempts get retry-later until the short global backoff expires.
        let global_throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        for index in 0..AUTH_GLOBAL_FAILURE_THRESHOLD {
            let ip = IpAddr::V4(Ipv4Addr::new(
                10,
                2,
                (index / 250) as u8,
                (index % 250) as u8 + 1,
            ));
            global_throttle
                .lock()
                .record_failure(AuthPeerSource::Direct(ip), t0);
        }
        assert!(
            global_throttle
                .lock()
                .gate_remaining(direct_ip(99), t0)
                .is_some()
        );

        let blocked_session = 200;
        let blocked_right = compute_salted_password_proof_sha256("vault-pw", blocked_session);
        let mut blocked_engine = local_auth_engine_with(
            "vault-pw",
            blocked_session,
            Arc::clone(&global_throttle),
            direct_ip(99),
        );
        let blocked = blocked_engine
            .handle_control_message_at(
                auth_message("peer-c", blocked_right),
                t0 + Duration::from_secs(1),
            )
            .expect("throttled auth handled");
        assert!(!blocked_engine.is_authenticated());
        assert_eq!(
            blocked_engine.session_auth_failures, 0,
            "attempts rejected by the throttle gate must not count as password failures"
        );
        assert!(blocked.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == AUTH_LOCKED_REASON
        )));
        assert!(
            blocked
                .iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession))
        );
        assert!(
            global_throttle
                .lock()
                .gate_remaining(direct_ip(99), t0 + Duration::from_secs(1))
                .is_some(),
            "a rejected gate probe must not extend or clear the global backoff"
        );

        let retried = blocked_engine
            .handle_control_message_at(
                auth_message("peer-c", blocked_right),
                t0 + AUTH_GLOBAL_BACKOFF_INITIAL,
            )
            .expect("retry after global backoff");
        assert!(blocked_engine.is_authenticated());
        assert!(retried.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(global_throttle.lock().global.is_none());
    }

    #[test]
    fn rotating_device_ids_are_throttled_by_observed_source_ip() {
        let t0 = Instant::now();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        let attacker_source = direct_ip(10);
        for attempt in 0..AUTH_FAILURE_THRESHOLD {
            let session_id = 300 + attempt as u64;
            let mut engine = local_auth_engine_with(
                "vault-pw",
                session_id,
                Arc::clone(&throttle),
                attacker_source,
            );
            let wrong = compute_salted_password_proof_sha256("guess", session_id);
            let out = engine
                .handle_control_message_at(
                    auth_message(&format!("rotated-device-{attempt}"), wrong),
                    t0,
                )
                .expect("failure handled");
            assert!(!engine.is_authenticated());
            assert!(out.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                })
            )));
        }
        // A fresh random device id from the same source is throttled even with a correct proof:
        // it only learns "retry later", closing the one-guess-per-connection rotation bypass.
        let throttled_session = 400;
        let mut throttled = local_auth_engine_with(
            "vault-pw",
            throttled_session,
            Arc::clone(&throttle),
            attacker_source,
        );
        let right = compute_salted_password_proof_sha256("vault-pw", throttled_session);
        let rejected = throttled
            .handle_control_message_at(
                auth_message("rotated-device-final", right),
                t0 + Duration::from_secs(1),
            )
            .expect("throttled auth handled");
        assert!(!throttled.is_authenticated());
        assert!(rejected.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == AUTH_LOCKED_REASON
        )));
        assert!(
            rejected
                .iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession))
        );

        // A different observed source IP is unaffected by the attacker's source bucket.
        let victim_session = 401;
        let mut other = local_auth_engine_with(
            "vault-pw",
            victim_session,
            Arc::clone(&throttle),
            direct_ip(11),
        );
        let other_right = compute_salted_password_proof_sha256("vault-pw", victim_session);
        let accepted = other
            .handle_control_message_at(
                auth_message("other-client", other_right),
                t0 + Duration::from_secs(1),
            )
            .expect("other source auth handled");
        assert!(other.is_authenticated());
        assert!(accepted.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));

        // Once the source backoff expires the throttled source can authenticate again, and its
        // success clears the source bucket entry.
        let retried = throttled
            .handle_control_message_at(
                auth_message("rotated-device-final", right),
                t0 + AUTH_SOURCE_BACKOFF_INITIAL,
            )
            .expect("retry handled");
        assert!(throttled.is_authenticated());
        assert!(retried.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(
            !throttle
                .lock()
                .sources
                .contains_key(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 10)))
        );
    }

    #[test]
    fn relay_shared_source_uses_global_budget_not_per_ip_lockout() {
        let t0 = Instant::now();
        let mut throttle = AuthThrottle::new();
        // Failures from relayed sessions (shared relay address) never populate the per-IP table,
        // so one relay client cannot lock out every other client sharing that relay address.
        for _ in 0..AUTH_FAILURE_THRESHOLD {
            throttle.record_failure(AuthPeerSource::SharedOrUnknown, t0);
        }
        assert!(throttle.sources.is_empty());
        assert!(
            throttle
                .gate_remaining(AuthPeerSource::SharedOrUnknown, t0)
                .is_none()
        );

        // Another relay client authenticates normally while only a few failures accumulated;
        // its success clears the global failure state.
        let throttle = Arc::new(Mutex::new(throttle));
        let session_id = 500;
        let mut engine = local_auth_engine_with(
            "vault-pw",
            session_id,
            Arc::clone(&throttle),
            AuthPeerSource::SharedOrUnknown,
        );
        let right = compute_salted_password_proof_sha256("vault-pw", session_id);
        let out = engine
            .handle_control_message_at(
                auth_message("relay-client", right),
                t0 + Duration::from_secs(1),
            )
            .expect("relay auth handled");
        assert!(engine.is_authenticated());
        assert!(out.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(throttle.lock().global.is_none());

        // Rotating device ids over the relay still hits the process-wide failure budget, which
        // applies short backoff to every source and recovers automatically.
        {
            let mut guard = throttle.lock();
            for _ in 0..AUTH_GLOBAL_FAILURE_THRESHOLD {
                guard.record_failure(AuthPeerSource::SharedOrUnknown, t0);
            }
            assert!(guard.sources.is_empty());
            assert_eq!(
                guard.gate_remaining(AuthPeerSource::SharedOrUnknown, t0),
                Some(AUTH_GLOBAL_BACKOFF_INITIAL)
            );
            assert_eq!(
                guard.gate_remaining(direct_ip(12), t0),
                Some(AUTH_GLOBAL_BACKOFF_INITIAL),
                "global backoff protects every source, including direct peers"
            );
        }
        let blocked_session = 501;
        let correct_proof = compute_salted_password_proof_sha256("vault-pw", blocked_session);
        let mut blocked = local_auth_engine_with(
            "vault-pw",
            blocked_session,
            Arc::clone(&throttle),
            AuthPeerSource::SharedOrUnknown,
        );
        let rejected = blocked
            .handle_control_message_at(
                auth_message("rotating-relay-device", correct_proof),
                t0 + Duration::from_secs(1),
            )
            .expect("globally throttled auth handled");
        assert!(!blocked.is_authenticated());
        assert!(rejected.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == AUTH_LOCKED_REASON
        )));
        let retried = blocked
            .handle_control_message_at(
                auth_message("rotating-relay-device", correct_proof),
                t0 + AUTH_GLOBAL_BACKOFF_INITIAL,
            )
            .expect("retry after global backoff");
        assert!(blocked.is_authenticated());
        assert!(retried.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        assert!(throttle.lock().global.is_none());
    }

    #[test]
    fn auth_peer_source_uses_direct_peer_ip_and_skips_shared_relay_address() {
        let direct_addr: SocketAddr = "203.0.113.10:41234".parse().expect("direct addr");
        let direct = ActivePathState {
            tier: TransportTier::LanDirect,
            remote_addr: direct_addr,
            is_relayed: false,
            rtt_us: 0,
        };
        assert_eq!(
            auth_peer_source_from_path(Some(direct)),
            AuthPeerSource::Direct(direct_addr.ip())
        );
        let relay_addr: SocketAddr = "198.51.100.2:21119".parse().expect("relay addr");
        let relay = ActivePathState {
            tier: TransportTier::RelayUdp,
            remote_addr: relay_addr,
            is_relayed: true,
            rtt_us: 0,
        };
        assert_eq!(
            auth_peer_source_from_path(Some(relay)),
            AuthPeerSource::SharedOrUnknown,
            "the relay server address must never become a per-client bucket"
        );
        assert_eq!(
            auth_peer_source_from_path(None),
            AuthPeerSource::SharedOrUnknown
        );
    }

    fn seamless_app_mode() -> SessionViewMode {
        SessionViewMode::SeamlessApp {
            app_id: "notepad.exe".into(),
            use_virtual_display_sandbox: true,
            isolate_process_audio: true,
        }
    }

    fn full_desktop_mode() -> SessionViewMode {
        SessionViewMode::FullDesktop {
            active_display_ids: Vec::new(),
        }
    }

    #[test]
    fn passwordless_peer_must_authenticate_a_supported_mode_before_media() {
        for session_id in [0, 604] {
            let mut engine = local_auth_engine("", session_id);
            assert!(engine.password_verified && !engine.is_authenticated());
            assert!(!engine.can_stream());
            // Neither a ping nor a premature desktop switch substitutes for Authenticate.
            engine
                .handle_control_message(ControlMessage::Ping { client_send_us: 1 })
                .unwrap();
            assert!(
                engine
                    .handle_control_message(ControlMessage::SwitchViewMode(full_desktop_mode()))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                engine
                    .capture_and_encode_video_only()
                    .unwrap()
                    .frames
                    .is_empty()
            );
            assert!(engine.drain_audio_packets().unwrap().is_empty());
            assert!(engine.build_media_sync_clock().is_none());
            let actions = engine
                .handle_control_message(ControlMessage::Authenticate {
                    device_id: "open-peer".into(),
                    password_proof_sha256: [0; 32],
                    requested_mode: seamless_app_mode(),
                })
                .unwrap();
            assert!(
                matches!(actions.first(), Some(SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: false, reason, .. })) if reason == SEAMLESS_APP_UNSUPPORTED_REASON)
            );
            assert!(!engine.can_stream() && engine.track_ids().is_empty());
            let tick = engine.produce_media_tick().unwrap();
            assert!(tick.video_shards.is_empty() && tick.audio_packets.is_empty());
        }
        let mut engine = local_auth_engine("", 605);
        let authenticated_at = Instant::now();
        engine
            .handle_control_message_at(auth_message("open-peer", [0; 32]), authenticated_at)
            .unwrap();
        assert!(!engine.can_stream());
        let waiting = engine.capture_and_encode().unwrap();
        assert!(waiting.frames.is_empty() && waiting.audio_packets.is_empty());
        let announced = engine.poll_client_codec_caps_wait_at(authenticated_at + CAPS_WAIT);
        assert!(announced.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert!(engine.can_stream());
        let tick = engine.capture_and_encode().unwrap();
        assert!(!tick.frames.is_empty() && !tick.audio_packets.is_empty());
    }

    #[tokio::test]
    async fn seamless_rejection_fences_inflight_video_retransmits_and_direct_audio() {
        let mut engine = local_auth_engine("", 606);
        engine
            .handle_control_message(auth_message("peer", [0; 32]))
            .unwrap();
        settle_legacy_caps(&mut engine);
        let media = Arc::clone(&engine.media);
        let epoch = media.current();
        let cache = engine.retransmit_cache();
        let raw = engine.capture_and_encode().unwrap();
        let shards = packetize_media_tick(&raw).unwrap();
        cache.lock().record_all(shards.clone());
        let header = &shards[0].header;
        let nack = || {
            ControlMessage::VideoFeedback(VideoFeedback::SelectiveNackSubstream {
                track_id: header.track_id,
                substream_id: header.substream_id,
                frame_id: header.frame_id,
                missing_shards: vec![header.shard_index],
            })
        };
        let retx = engine.handle_control_message(nack()).unwrap();
        assert!(matches!(
            retx.as_slice(),
            [SessionOutboundAction::RetransmitShard(_)]
        ));
        assert!(
            media
                .send_if_current(epoch, async { &shards[0] })
                .await
                .is_some()
        );

        // Hold one direct send open after the engine lock was released. The rejection must
        // wait for that send, but a packet that has not started yet must never be sent.
        let (done, blocked) = tokio::sync::oneshot::channel::<()>();
        let sending = media.send_direct(epoch, blocked);
        tokio::pin!(sending);
        tokio::select! { biased;
            _ = &mut sending => panic!("audio should still be in flight"),
            _ = std::future::ready(()) => {}
        }
        let pending_audio = media.send_direct(epoch, async { &raw.audio_packets[0] });
        engine
            .handle_control_message(ControlMessage::SwitchViewMode(seamless_app_mode()))
            .unwrap();
        let barrier = media.wait_for_direct_sends();
        tokio::pin!(barrier);
        tokio::select! { biased;
            _ = &mut barrier => panic!("rejection overtook in-flight audio"),
            _ = std::future::ready(()) => {}
        }
        done.send(()).unwrap();
        assert!(matches!(sending.await, Some(Ok(()))));
        barrier.await;
        assert!(pending_audio.await.is_none());
        assert!(
            media
                .send_if_current(epoch, async { &shards[1..] })
                .await
                .is_none()
        );
        assert!(media.send_if_current(epoch, async { retx }).await.is_none());

        // A late FEC job writes through its captured handle, not into the new desktop cache.
        engine
            .handle_control_message(ControlMessage::SwitchViewMode(full_desktop_mode()))
            .unwrap();
        cache.lock().record_all(packetize_media_tick(&raw).unwrap());
        assert!(engine.handle_control_message(nack()).unwrap().is_empty());
        assert!(media.send_direct(epoch, async { "old" }).await.is_none());
        assert_eq!(
            media.send_direct(media.current(), async { "new" }).await,
            Some("new")
        );
    }

    #[test]
    fn seamless_app_authenticate_is_rejected_before_any_track_or_media_is_produced() {
        let session_id = 601;
        let mut engine = local_auth_engine("vault-pw", session_id);
        let proof = compute_salted_password_proof_sha256("vault-pw", session_id);
        let out = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "legacy-seamless-client".into(),
                password_proof_sha256: proof,
                requested_mode: seamless_app_mode(),
            })
            .expect("rejected auth handled");
        assert!(!engine.is_authenticated());
        assert!(
            engine.track_ids().is_empty(),
            "no desktop track may remain for a rejected application session"
        );
        assert!(
            out.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }) if reason == SEAMLESS_APP_UNSUPPORTED_REASON
            )),
            "peer must receive a clear rejection reason"
        );
        assert!(
            out.iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession)),
            "rejected application authentication must end the session"
        );
        assert!(
            !out.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
            )),
            "no track may be announced"
        );
        let tick = engine
            .capture_and_encode()
            .expect("media tick after rejection");
        assert!(
            tick.frames.is_empty(),
            "rejected application session must not emit desktop frames"
        );
        assert!(
            tick.audio_packets.is_empty(),
            "rejected application session must not emit system audio"
        );
    }

    #[test]
    fn seamless_app_switch_rejects_and_withholds_media_until_explicit_desktop_switch() {
        let session_id = 602;
        let mut engine = local_auth_engine("vault-pw", session_id);
        let proof = compute_salted_password_proof_sha256("vault-pw", session_id);
        engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "desktop-client".into(),
                password_proof_sha256: proof,
                requested_mode: session_mode(),
            })
            .expect("desktop auth accepted");
        assert!(engine.is_authenticated());
        settle_legacy_caps(&mut engine);
        assert!(!engine.track_ids().is_empty());
        let baseline = engine.capture_and_encode().expect("baseline media tick");
        assert!(
            !baseline.frames.is_empty(),
            "baseline desktop should produce video frames"
        );
        assert!(
            !baseline.audio_packets.is_empty(),
            "baseline desktop should produce synthetic audio"
        );

        let actions = engine
            .handle_control_message(ControlMessage::SwitchViewMode(seamless_app_mode()))
            .expect("rejected switch handled");
        assert!(
            engine.is_authenticated(),
            "a rejected mode switch keeps the session alive for explicit desktop selection"
        );
        assert!(
            engine.track_ids().is_empty(),
            "old desktop tracks must be stopped"
        );
        assert!(actions.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
        )));
        assert!(
            actions.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                    SeamlessWindowEvent::AppLaunchFailed { app_id, reason }
                )) if app_id == "notepad.exe" && reason == SEAMLESS_APP_UNSUPPORTED_REASON
            )),
            "peer must receive a clear rejection reason"
        );
        assert!(!actions.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, SessionOutboundAction::CloseSession)),
            "the session stays open so the peer can explicitly select desktop mode"
        );
        let after = engine
            .capture_and_encode()
            .expect("media tick after rejection");
        assert!(
            after.frames.is_empty(),
            "no desktop fallback frames after rejecting application capture"
        );
        assert!(
            after.audio_packets.is_empty(),
            "no system audio after rejecting application capture"
        );
        assert!(after.audio.is_none());
        assert!(
            engine
                .drain_audio_packets()
                .expect("audio drain")
                .is_empty()
        );

        // Wait past one audio packet period: rejection must keep audio gated, not merely
        // race the capturer clock.
        std::thread::sleep(Duration::from_millis(25));
        let after_wait = engine.capture_and_encode().expect("tick while rejected");
        assert!(after_wait.frames.is_empty());
        assert!(
            after_wait.audio_packets.is_empty(),
            "audio must stay gated while application capture is rejected"
        );

        // Other control traffic while rejected must not recreate tracks or re-enable audio.
        let caps = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 160,
                },
            ))
            .expect("caps handled");
        assert!(engine.track_ids().is_empty());
        assert!(!caps.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        engine
            .handle_control_message(ControlMessage::AudioConfig {
                enabled: true,
                codec: AudioCodec::PcmI16Lossless,
                sample_rate_hz: 48_000,
                channels: 2,
            })
            .expect("audio config while rejected");
        let still = engine.capture_and_encode().expect("tick while rejected");
        assert!(still.frames.is_empty() && still.audio_packets.is_empty());

        // Explicitly selecting full desktop restores desktop tracks, video and audio.
        let restored = engine
            .handle_control_message(ControlMessage::SwitchViewMode(full_desktop_mode()))
            .expect("explicit desktop switch");
        assert!(!engine.track_ids().is_empty());
        assert!(restored.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        let restored_tick = engine.capture_and_encode().expect("restored media tick");
        assert!(
            !restored_tick.frames.is_empty(),
            "explicit desktop selection must restore video"
        );
        assert!(
            !restored_tick.audio_packets.is_empty(),
            "explicit desktop selection must restore audio after the gated period"
        );
    }

    #[test]
    fn seamless_app_switch_rejects_with_tracked_and_destroyed_window() {
        use crate::seamless_app::WindowSnapshot;

        let session_id = 603;
        let mut engine = local_auth_engine("vault-pw", session_id);
        let proof = compute_salted_password_proof_sha256("vault-pw", session_id);
        engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "desktop-client".into(),
                password_proof_sha256: proof,
                requested_mode: full_desktop_mode(),
            })
            .expect("desktop auth accepted");
        settle_legacy_caps(&mut engine);
        assert!(!engine.track_ids().is_empty());

        // An app window is tracked: application capture is still rejected, not captured as
        // the desktop or as an unverified window track.
        let snapshot = WindowSnapshot {
            hwnd: 0x1001,
            owner_hwnd: 0,
            process_id: 4242,
            class_name: "Notepad".into(),
            title: "Test App".into(),
            bounds: WindowBounds {
                x: 10,
                y: 10,
                width: 800,
                height: 600,
            },
            dpi_scale_percent: 100,
            is_resizable: true,
            is_focused: true,
            z_order: 0,
            is_tool_window: false,
            has_caption: true,
        };
        engine.seamless.tracker_mut().track_pid(snapshot.process_id);
        engine
            .seamless
            .tracker_mut()
            .reconcile_snapshot(std::slice::from_ref(&snapshot));
        assert_eq!(engine.seamless().tracker().windows().len(), 1);
        let with_window = engine
            .handle_control_message(ControlMessage::SwitchViewMode(seamless_app_mode()))
            .expect("switch with tracked window handled");
        assert!(engine.track_ids().is_empty());
        assert!(with_window.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                SeamlessWindowEvent::AppLaunchFailed { reason, .. }
            )) if reason == SEAMLESS_APP_UNSUPPORTED_REASON
        )));
        let tick = engine.capture_and_encode().expect("tick after rejection");
        assert!(tick.frames.is_empty() && tick.audio_packets.is_empty());

        // The window is destroyed (no window at all): the retry is rejected the same way.
        engine.seamless.tracker_mut().reconcile_snapshot(&[]);
        assert!(engine.seamless().tracker().windows().is_empty());
        let without_window = engine
            .handle_control_message(ControlMessage::SwitchViewMode(seamless_app_mode()))
            .expect("switch without window handled");
        assert!(engine.track_ids().is_empty());
        assert!(without_window.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                SeamlessWindowEvent::AppLaunchFailed { reason, .. }
            )) if reason == SEAMLESS_APP_UNSUPPORTED_REASON
        )));
        let tick = engine
            .capture_and_encode()
            .expect("tick after destroyed window");
        assert!(tick.frames.is_empty() && tick.audio_packets.is_empty());
    }

    #[test]
    fn f05_legacy_client_and_window_capture_failure_never_fall_back_to_desktop() {
        use prismadesk_proto::SeamlessClientCommand;

        // 1) Legacy client (never sends ClientCodecCapabilities / V2) authenticating directly
        // into SeamlessApp mode is rejected with zero desktop frames and zero audio.
        let session_id = 604;
        let mut legacy_engine = local_auth_engine("vault-pw", session_id);
        let proof = compute_salted_password_proof_sha256("vault-pw", session_id);
        let auth_out = legacy_engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "legacy-client-no-caps".into(),
                password_proof_sha256: proof,
                requested_mode: seamless_app_mode(),
            })
            .expect("legacy seamless auth handled");
        assert!(!legacy_engine.is_authenticated());
        assert!(legacy_engine.track_ids().is_empty());
        assert!(auth_out.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason == SEAMLESS_APP_UNSUPPORTED_REASON
        )));
        let auth_tick = legacy_engine
            .capture_and_encode()
            .expect("tick after legacy seamless auth rejection");
        assert!(
            auth_tick.frames.is_empty() && auth_tick.audio_packets.is_empty(),
            "rejected legacy seamless auth must not emit desktop frames or system audio"
        );

        // 2) Legacy client authenticated in desktop mode without any V2 capability message
        // switching to SeamlessApp is also rejected; subsequent seamless launch commands or
        // capture ticks must never fall back to display 0.
        let session_id2 = 605;
        let mut switch_engine = local_auth_engine("vault-pw", session_id2);
        let proof2 = compute_salted_password_proof_sha256("vault-pw", session_id2);
        switch_engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "legacy-desktop-then-seamless".into(),
                password_proof_sha256: proof2,
                requested_mode: full_desktop_mode(),
            })
            .expect("legacy desktop auth accepted");
        // Intentionally do NOT call settle_legacy_caps or send V2 caps before switching.
        let switch_out = switch_engine
            .handle_control_message(ControlMessage::SwitchViewMode(seamless_app_mode()))
            .expect("legacy seamless switch handled");
        assert!(switch_engine.track_ids().is_empty());
        assert!(switch_out.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                SeamlessWindowEvent::AppLaunchFailed { reason, .. }
            )) if reason == SEAMLESS_APP_UNSUPPORTED_REASON
        )));

        // Sending a SeamlessCommand while rejected cannot revive display 0 capture or audio.
        let launch_out = switch_engine
            .handle_control_message(ControlMessage::SeamlessCommand(
                SeamlessClientCommand::LaunchApp {
                    app_id: "missing-app.exe".into(),
                    override_path: None,
                    args: Vec::new(),
                    initial_viewport: None,
                    use_virtual_display_sandbox: true,
                    isolate_process_audio: true,
                },
            ))
            .expect("launch command handled under rejected seamless mode");
        assert!(
            !launch_out.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
            )),
            "failed seamless launch must never announce a desktop fallback track"
        );
        assert!(switch_engine.track_ids().is_empty());
        let after_fail_tick = switch_engine
            .capture_and_encode()
            .expect("tick after capture failure");
        assert!(
            after_fail_tick.frames.is_empty() && after_fail_tick.audio_packets.is_empty(),
            "window capture failure under SeamlessApp must emit zero desktop frames and zero audio"
        );
    }

    #[tokio::test]
    async fn f06_encoder_init_failure_reaches_client_without_synthetic_media() {
        let session_id = 0xF06A;
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let client_socket = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_socket = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let client_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            client_socket.local_addr().unwrap().port(),
        );
        let client_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let client = Arc::new(HybridSessionTransport::new(
            client_socket,
            session_id,
            "f06-client",
            client_cipher,
            1,
        ));
        let host = Arc::new(HybridSessionTransport::new(
            host_socket,
            session_id,
            "f06-host",
            host_cipher,
            1,
        ));
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);

        // Use the real constructor with capture enumeration succeeding and a production device
        // marker. The checked encoder factory must reject the missing device instead of creating
        // its synthetic test encoder.
        let capture = Box::new(SyntheticTestCaptureBackend::new(
            640,
            360,
            "NVIDIA GeForce RTX 5070 Ti",
        ));
        let audio = Box::new(VirtualSilentAudioCapturer::new(
            AudioCaptureConfig::default(),
        ));
        let initialized = HostSessionEngine::new(
            HostConfig::default(),
            capture,
            audio,
            GpuCapabilityProfile::rtx_5070_ti(),
            Some(std::ptr::null_mut()),
        );
        let init_error = match initialized {
            Ok(engine) => panic!(
                "production initialization unexpectedly created tracks {:?} (hardware={})",
                engine.track_ids(),
                engine.all_tracks_hardware()
            ),
            Err(error) => error,
        };
        let expected_reason = init_error.to_string();
        assert!(
            expected_reason.contains("video track 0 hardware encoder unavailable"),
            "constructor must preserve the concrete track failure: {expected_reason}"
        );
        let prefixed_reason = format!("host capture/encode failed: {expected_reason}");

        let ((), event) = tokio::join!(
            deliver_engine_initialization_failure(&host, &init_error),
            async {
                tokio::time::timeout(Duration::from_secs(2), client.recv_event())
                    .await
                    .expect("client must receive the initialization rejection")
                    .expect("receive rejection")
            }
        );
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) => assert_eq!(reason, prefixed_reason),
            other => panic!("expected a concrete AuthResult rejection, got {other:?}"),
        }
        assert_eq!(
            host.pending_reliable_control_count(),
            0,
            "initialization rejection must be acknowledged before delivery returns"
        );

        // A retransmitted reliable rejection is valid, but no synthetic video or other media may
        // follow the failed constructor.
        loop {
            match tokio::time::timeout(Duration::from_millis(50), client.recv_event()).await {
                Err(_) => break,
                Ok(Ok(InboundMediaEvent::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }))) => {}
                Ok(Ok(other)) => panic!("unexpected event after initialization failure: {other:?}"),
                Ok(Err(error)) => panic!("receive after initialization failure failed: {error}"),
            }
        }
    }

    fn temp_identity_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-host-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp identity dir");
        dir
    }

    fn host_identity_config(device_id: &str) -> HostConfig {
        HostConfig {
            device_id: device_id.to_string(),
            ..HostConfig::default()
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[cfg(windows)]
    const PROTECTED_PREFIX: &str = "dpapi:v1:";
    #[cfg(not(windows))]
    const PROTECTED_PREFIX: &str = "file:v1:";

    fn assert_protected_record(
        dir: &std::path::Path,
        device_id: &str,
        secret: &[u8; 32],
    ) -> String {
        let path = identity_store::identity_path(dir, "host", device_id);
        let raw = std::fs::read_to_string(&path).expect("read identity record");
        assert!(
            !raw.contains(&hex(secret)),
            "identity record must not contain the plaintext secret"
        );
        assert!(
            raw.contains(PROTECTED_PREFIX),
            "identity record must use protected storage"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("identity metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "identity record must be owner-only");
        }
        raw
    }

    #[test]
    fn f02_host_identity_survives_restart_and_rejects_other_key() {
        let dir = temp_identity_dir("restart");
        let cfg = host_identity_config("test-unit");
        let first = HostRuntime::try_new_with_identity_dir(cfg.clone(), Some(&dir))
            .expect("first host identity");
        let first_public = first.identity().public_bytes();
        let first_secret = first.identity().secret_bytes();
        assert_protected_record(&dir, "test-unit", &first_secret);
        drop(first);

        // A reconstructed runtime (process restart) loads the same persisted key.
        let second = HostRuntime::try_new_with_identity_dir(cfg.clone(), Some(&dir))
            .expect("restarted host identity");
        assert_eq!(
            second.identity().public_bytes(),
            first_public,
            "restart must reuse the persisted host identity"
        );
        drop(second);

        let loaded = identity_store::load(&dir, "host", "test-unit")
            .expect("load stored identity")
            .expect("identity record exists");
        assert_eq!(loaded.public_bytes(), first_public);

        // Another identity using the same device id has a different key (server pin rejects it).
        let other = DeviceIdentity::generate();
        assert_ne!(other.public_bytes(), first_public);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f02_host_corrupt_identity_fails_closed_and_confirmed_rotation_recovers() {
        let dir = temp_identity_dir("corrupt");
        let cfg = host_identity_config("test-unit");
        let original_runtime = HostRuntime::try_new_with_identity_dir(cfg.clone(), Some(&dir))
            .expect("initial identity");
        let original_public = original_runtime.identity().public_bytes();
        let original_secret_hex = hex(&original_runtime.identity().secret_bytes());
        drop(original_runtime);
        let path = identity_store::identity_path(&dir, "host", "test-unit");
        std::fs::write(&path, "{not valid json").expect("corrupt record");

        // Corruption fails closed: no silent regeneration, nothing overwritten, no secret leaked.
        let err = HostRuntime::try_new_with_identity_dir(cfg.clone(), Some(&dir))
            .err()
            .expect("corrupt record must fail");
        assert!(matches!(err, HostError::Identity(_)));
        assert!(!err.to_string().contains(&original_secret_hex));
        assert_eq!(
            std::fs::read_to_string(&path).expect("record still present"),
            "{not valid json"
        );

        // Rotation without user confirmation is rejected and leaves the corrupt record untouched.
        let err = match identity_store::rotate(&dir, "host", "test-unit", false) {
            Ok(_) => panic!("unconfirmed rotation must be rejected"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            identity_store::IdentityStoreError::ConfirmationRequired
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("record untouched"),
            "{not valid json"
        );

        // Confirmed rotation replaces the corrupt record with a fresh protected identity.
        HostRuntime::rotate_persisted_identity(&cfg, Some(&dir)).expect("confirmed rotation");
        let rotated_runtime = HostRuntime::try_new_with_identity_dir(cfg.clone(), Some(&dir))
            .expect("rotated identity");
        let rotated_public = rotated_runtime.identity().public_bytes();
        assert_ne!(rotated_public, original_public);
        assert_protected_record(
            &dir,
            "test-unit",
            &rotated_runtime.identity().secret_bytes(),
        );
        drop(rotated_runtime);

        let restarted =
            HostRuntime::try_new_with_identity_dir(cfg, Some(&dir)).expect("rotated restart");
        assert_eq!(
            restarted.identity().public_bytes(),
            rotated_public,
            "rotated identity must persist across restarts"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f02_host_legacy_plaintext_identity_is_upgraded_and_reused() {
        let dir = temp_identity_dir("legacy");
        let cfg = host_identity_config("legacy-host");
        let secret = [0x11u8; 32];
        let expected_public = DeviceIdentity::from_secret_bytes(secret).public_bytes();
        let path = identity_store::identity_path(&dir, "host", "legacy-host");
        let legacy_hex = hex(&secret);
        let legacy_record = format!(
            "{{\"version\":1,\"kind\":\"host\",\"device_id\":\"legacy-host\",\"identity\":\"{legacy_hex}\"}}"
        );
        std::fs::write(&path, legacy_record).expect("write legacy record");

        // First start after the upgrade reads the legacy key and registers with the same identity.
        let runtime = HostRuntime::try_new_with_identity_dir(cfg.clone(), Some(&dir))
            .expect("legacy record loads");
        assert_eq!(runtime.identity().public_bytes(), expected_public);
        drop(runtime);

        let upgraded = std::fs::read_to_string(&path).expect("upgraded record");
        assert!(
            !upgraded.contains(&legacy_hex),
            "legacy plaintext secret must be replaced during upgrade"
        );
        assert!(upgraded.contains(PROTECTED_PREFIX));
        assert_eq!(
            identity_store::load(&dir, "host", "legacy-host")
                .expect("load upgraded")
                .expect("record exists")
                .public_bytes(),
            expected_public
        );
        let _ = std::fs::remove_dir_all(&dir);

        // A bare 64-hex secret file from an older writer is also upgraded in place.
        let raw_dir = temp_identity_dir("legacy-raw");
        let raw_cfg = host_identity_config("legacy-raw-host");
        let raw_path = identity_store::identity_path(&raw_dir, "host", "legacy-raw-host");
        std::fs::write(&raw_path, hex(&[0x22u8; 32])).expect("write bare hex record");
        let runtime = HostRuntime::try_new_with_identity_dir(raw_cfg, Some(&raw_dir))
            .expect("bare hex record loads");
        assert_eq!(
            runtime.identity().public_bytes(),
            DeviceIdentity::from_secret_bytes([0x22u8; 32]).public_bytes()
        );
        drop(runtime);
        let upgraded = std::fs::read_to_string(&raw_path).expect("upgraded bare record");
        assert!(!upgraded.contains(&hex(&[0x22u8; 32])));
        assert!(upgraded.contains(PROTECTED_PREFIX));
        let _ = std::fs::remove_dir_all(&raw_dir);
    }

    #[test]
    fn f02_host_identity_creation_is_concurrency_safe() {
        let dir = temp_identity_dir("concurrent");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let dir = dir.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                identity_store::load_or_create(&dir, "host", "concurrent-unit")
                    .expect("concurrent load_or_create")
                    .public_bytes()
            }));
        }
        let keys: Vec<[u8; 32]> = handles
            .into_iter()
            .map(|handle| handle.join().expect("join identity thread"))
            .collect();
        assert!(
            keys.iter().all(|key| *key == keys[0]),
            "concurrent creations must converge on one persisted identity"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dual-display synthetic capture backend with per-display failure injection and poll counts.
    struct FaultyDualDisplayCapture {
        inner: SyntheticTestCaptureBackend,
        failing_displays: Arc<Mutex<std::collections::BTreeSet<u32>>>,
        capture_attempts: Arc<Mutex<BTreeMap<u32, u64>>>,
    }

    impl FaultyDualDisplayCapture {
        fn new(
            failing_displays: Arc<Mutex<std::collections::BTreeSet<u32>>>,
            capture_attempts: Arc<Mutex<BTreeMap<u32, u64>>>,
        ) -> Self {
            Self {
                inner: SyntheticTestCaptureBackend::new_multi(
                    &[(96, 64), (96, 64)],
                    "NVIDIA GeForce RTX 5070 Ti",
                ),
                failing_displays,
                capture_attempts,
            }
        }
    }

    impl FrameCaptureBackend for FaultyDualDisplayCapture {
        fn enumerate_displays(&self) -> Result<prismadesk_proto::DisplayTopology, CaptureError> {
            self.inner.enumerate_displays()
        }

        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            if let CaptureTarget::DesktopDisplay { display_id } = target {
                *self.capture_attempts.lock().entry(display_id).or_insert(0) += 1;
                if self.failing_displays.lock().contains(&display_id) {
                    return Err(CaptureError::Platform(format!(
                        "simulated capture failure on display {display_id}"
                    )));
                }
            }
            self.inner.capture_next_frame(target, timeout_ms)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            self.inner.reconfigure_target(target)
        }
    }

    /// Synthetic encoder that always fails as if the hardware encoder timed out.
    struct TimedOutEncoder {
        config: NvencSessionConfig,
        attempts: Arc<AtomicU64>,
    }

    impl VideoEncoderBackend for TimedOutEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.config
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            self.config = config;
            Ok(())
        }

        fn encode_frame(
            &mut self,
            _frame: &CapturedFrame,
            _force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            Err(EncoderError::InvalidConfig(
                "simulated encoder timeout".into(),
            ))
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<crate::encode_nvenc::ReferenceInvalidationRecord> {
            None
        }
    }

    fn dual_display_engine(
        failing_displays: Arc<Mutex<std::collections::BTreeSet<u32>>>,
        capture_attempts: Arc<Mutex<BTreeMap<u32, u64>>>,
    ) -> HostSessionEngine {
        let capture = Box::new(FaultyDualDisplayCapture::new(
            failing_displays,
            capture_attempts,
        ));
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: Some("s04-pw".into()),
                dry_run_power: true,
                ..HostConfig::default()
            },
            capture,
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            GpuCapabilityProfile::rtx_5070_ti(),
            None,
        )
        .expect("dual-display synthetic engine");
        let session_id = 0x504;
        engine.set_session_id(session_id);
        let actions = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "s04-client".into(),
                password_proof_sha256: compute_salted_password_proof_sha256("s04-pw", session_id),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0, 1],
                },
            })
            .expect("authenticate dual-display session");
        assert!(
            actions.iter().any(|a| matches!(
                a,
                SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
            )),
            "dual-display authentication must be accepted"
        );
        let actions = settle_legacy_caps(&mut engine);
        assert_eq!(
            actions
                .iter()
                .filter(|action| matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
                ))
                .count(),
            2
        );
        assert_eq!(engine.track_ids(), vec![1, 2]);
        engine
    }

    fn capture_attempts_for(
        capture_attempts: &Arc<Mutex<BTreeMap<u32, u64>>>,
        display_id: u32,
    ) -> u64 {
        capture_attempts
            .lock()
            .get(&display_id)
            .copied()
            .unwrap_or(0)
    }

    fn input_batch_tick(surface_id: u64) -> ControlMessage {
        ControlMessage::InputBatch(vec![InputEvent::MouseMoveAbsolute {
            surface_id,
            norm_x: 0.5,
            norm_y: 0.5,
        }])
    }

    #[test]
    fn s04_faulty_track_encode_timeout_is_quarantined_while_healthy_track_and_input_continue() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));

        // Track 1 (display 0) times out on every encode; track 2 (display 1) stays healthy.
        let config = engine.track_encoder(1).expect("track 1").config().clone();
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TimedOutEncoder {
            config,
            attempts: Arc::clone(&encode_attempts),
        });

        for tick in 1..=u64::from(MAX_MEDIA_FAILURES) {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("faulty track must not abort the tick");
            if tick == u64::from(MAX_MEDIA_FAILURES) {
                assert!(
                    raw.frames
                        .iter()
                        .all(|frame| frame.track_id != 2 || frame.frame.is_keyframe),
                    "tick {tick}: isolation must not release a pre-fence predicted frame"
                );
            } else {
                assert!(
                    raw.frames.iter().any(|frame| frame.track_id == 2),
                    "tick {tick}: healthy track must keep emitting frames"
                );
            }
            assert!(
                raw.frames.iter().all(|frame| frame.track_id != 1),
                "tick {tick}: timed-out track must not emit frames"
            );
            assert_eq!(engine.track_ids(), vec![1, 2], "tracks stay configured");
            engine
                .handle_control_message(input_batch_tick(1))
                .expect("input batch accepted while one track fails");
            assert_eq!(
                engine.input_injector().injected_count(),
                tick,
                "input must be delivered on every tick"
            );
        }
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES),
            "timed-out track is attempted once per tick until quarantine"
        );
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            u64::from(MAX_MEDIA_FAILURES)
        );
        let clock = engine.build_media_sync_clock().expect("sync clock");
        assert!(
            matches!(
                clock,
                ControlMessage::MediaSyncClock {
                    track_id: 2,
                    video_frame_id,
                    ..
                } if video_frame_id > 0
            ),
            "sync clock must select the healthy track"
        );

        // After quarantine the faulty track is skipped without being removed; the healthy track
        // still produces frames and input keeps flowing.
        let after = engine
            .capture_and_encode_video_only()
            .expect("quarantined track must keep the session alive");
        assert!(!after.frames.is_empty());
        assert!(after.frames.iter().all(|frame| frame.track_id == 2));
        assert_eq!(engine.track_ids(), vec![1, 2]);
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES),
            "quarantined track must not be encoded again"
        );
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            u64::from(MAX_MEDIA_FAILURES),
            "quarantined track must not be captured again"
        );
        assert!(
            capture_attempts_for(&capture_attempts, 1) > u64::from(MAX_MEDIA_FAILURES),
            "healthy track keeps being captured"
        );
        engine
            .handle_control_message(input_batch_tick(0))
            .expect("input batch accepted after quarantine");
        assert_eq!(
            engine.input_injector().injected_count(),
            u64::from(MAX_MEDIA_FAILURES) + 1
        );
    }

    #[test]
    fn s04_faulty_track_capture_failure_is_quarantined_without_stopping_healthy_track() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));

        // Display 0 fails in capture; intermittent failures below the consecutive budget must not
        // quarantine the track: 59 failures, one successful capture, then 59 more failures.
        failing_displays.lock().insert(0);
        for tick in 1..MAX_MEDIA_FAILURES {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("capture failure below budget must not abort the tick");
            assert!(raw.frames.iter().all(|frame| frame.track_id == 2));
            assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
            assert_eq!(capture_attempts_for(&capture_attempts, 0), u64::from(tick));
        }
        failing_displays.lock().remove(&0);
        let recovered = engine
            .capture_and_encode_video_only()
            .expect("recovered capture tick");
        assert!(recovered.frames.iter().any(|frame| frame.track_id == 1));
        assert!(recovered.frames.iter().any(|frame| frame.track_id == 2));
        assert_eq!(engine.track_ids(), vec![1, 2]);

        failing_displays.lock().insert(0);
        let start = capture_attempts_for(&capture_attempts, 0);
        for tick in 1..MAX_MEDIA_FAILURES {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("capture failure below budget must not abort the tick");
            assert!(raw.frames.iter().all(|frame| frame.track_id == 2));
            assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
            assert_eq!(
                capture_attempts_for(&capture_attempts, 0),
                start + u64::from(tick)
            );
        }
        // The 60th consecutive failure exhausts display 0's track and quarantines only it.
        let raw = engine
            .capture_and_encode_video_only()
            .expect("quarantine tick keeps healthy track running");
        assert!(raw.frames.iter().all(|frame| frame.track_id == 2));
        assert!(
            raw.frames.iter().all(|frame| frame.frame.is_keyframe),
            "quarantine must not relabel the healthy track's predicted frame"
        );
        let quarantined_attempts = capture_attempts_for(&capture_attempts, 0);
        assert_eq!(quarantined_attempts, start + u64::from(MAX_MEDIA_FAILURES));

        let after = engine
            .capture_and_encode_video_only()
            .expect("healthy track continues after quarantine");
        assert!(!after.frames.is_empty());
        assert!(after.frames.iter().all(|frame| frame.frame.is_keyframe));
        assert!(after.frames.iter().all(|frame| frame.track_id == 2));
        assert_eq!(engine.track_ids(), vec![1, 2]);
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            quarantined_attempts,
            "quarantined track must no longer be captured"
        );
        assert!(
            capture_attempts_for(&capture_attempts, 1) > u64::from(MAX_MEDIA_FAILURES),
            "healthy display keeps being captured"
        );
    }

    #[test]
    fn s04_all_tracks_failing_returns_terminal_error_after_quarantine_budget() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::from([0u32])));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        // Track 1 fails in capture (display 0) while track 2 fails in encode (display 1).
        let config = engine.track_encoder(2).expect("track 2").config().clone();
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(TimedOutEncoder {
            config,
            attempts: Arc::clone(&encode_attempts),
        });

        for tick in 1..MAX_MEDIA_FAILURES {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("failures below the budget must not end the tick");
            assert!(
                raw.frames.is_empty(),
                "tick {tick}: no healthy track should remain"
            );
        }
        assert_eq!(engine.track_ids(), vec![1, 2]);

        let terminal = match engine.capture_and_encode_video_only() {
            Ok(_) => panic!("all tracks quarantined must return the terminal error"),
            Err(error) => error,
        };
        match terminal {
            HostError::AllVideoTracksFailed(reason) => {
                assert!(
                    reason.contains("track 1 (display 0)")
                        && reason.contains("simulated capture failure on display 0"),
                    "missing track 1 failure detail: {reason}"
                );
                assert!(
                    reason.contains("track 2 (display 1)")
                        && reason.contains("simulated encoder timeout"),
                    "missing track 2 failure detail: {reason}"
                );
            }
            other => panic!("expected AllVideoTracksFailed, got {other:?}"),
        }
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            u64::from(MAX_MEDIA_FAILURES)
        );
        assert_eq!(
            capture_attempts_for(&capture_attempts, 1),
            u64::from(MAX_MEDIA_FAILURES)
        );
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES)
        );

        // The terminal failure is sticky and quarantined tracks are never polled again.
        assert!(matches!(
            engine.capture_and_encode_video_only(),
            Err(HostError::AllVideoTracksFailed(_))
        ));
        assert!(matches!(
            engine.produce_media_tick(),
            Err(HostError::AllVideoTracksFailed(_))
        ));
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            u64::from(MAX_MEDIA_FAILURES)
        );
        assert_eq!(
            capture_attempts_for(&capture_attempts, 1),
            u64::from(MAX_MEDIA_FAILURES)
        );
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES)
        );
    }

    /// Fake encoder that fails its first frame once (non-terminal), then switches to the
    /// supplied fallback configuration and reports it through `take_fallback_config` once.
    struct FirstFrameFallbackEncoder {
        config: NvencSessionConfig,
        fallback: NvencSessionConfig,
        pending_fallback: Option<NvencSessionConfig>,
        first_failure_pending: bool,
        applied_fallback: bool,
        encode_attempts: Arc<AtomicU64>,
        frame_id: u32,
    }

    impl VideoEncoderBackend for FirstFrameFallbackEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.config
        }

        fn take_fallback_config(&mut self) -> Option<NvencSessionConfig> {
            self.pending_fallback.take()
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            self.config = config;
            Ok(())
        }

        fn encode_frame(
            &mut self,
            frame: &CapturedFrame,
            _force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            self.encode_attempts.fetch_add(1, Ordering::Relaxed);
            if self.first_failure_pending {
                self.first_failure_pending = false;
                return Err(EncoderError::InvalidConfig(
                    "simulated first frame failure".into(),
                ));
            }
            if !self.applied_fallback {
                self.config = self.fallback.clone();
                self.pending_fallback = Some(self.fallback.clone());
                self.applied_fallback = true;
            }
            self.frame_id = self.frame_id.saturating_add(1);
            Ok(vec![EncodedFrameOutput {
                substream_id: 0,
                frame_id: self.frame_id,
                is_keyframe: self.frame_id == 1,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag: self.config.format_tag(),
                capture_pts_us: frame.capture_timestamp_us,
                bitstream: vec![0x5A; 8].into(),
            }])
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<crate::encode_nvenc::ReferenceInvalidationRecord> {
            None
        }
    }

    /// Fake encoder that reports a terminal failure on encode or reconfigure and counts attempts.
    struct TerminalFailureEncoder {
        config: NvencSessionConfig,
        reason: String,
        terminal_on_reconfigure: bool,
        encode_attempts: Arc<AtomicU64>,
        reconfigure_attempts: Arc<AtomicU64>,
    }

    impl VideoEncoderBackend for TerminalFailureEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.config
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            self.reconfigure_attempts.fetch_add(1, Ordering::Relaxed);
            if self.terminal_on_reconfigure {
                return Err(EncoderError::TerminalEncoder {
                    reason: self.reason.clone(),
                });
            }
            self.config = config;
            Ok(())
        }

        fn encode_frame(
            &mut self,
            _frame: &CapturedFrame,
            _force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            self.encode_attempts.fetch_add(1, Ordering::Relaxed);
            Err(EncoderError::TerminalEncoder {
                reason: self.reason.clone(),
            })
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<crate::encode_nvenc::ReferenceInvalidationRecord> {
            None
        }
    }

    #[test]
    fn e10_first_frame_fallback_reannounces_actual_track_config_once() {
        use prismadesk_proto::{ChromaFormat, VideoCodec};

        let session_id = 0xE10A;
        let mut engine = local_auth_engine("", session_id);
        engine
            .handle_control_message(auth_message("e10-client", [0; 32]))
            .expect("authenticate synthetic engine");
        settle_legacy_caps(&mut engine);
        let track_id = engine.track_ids()[0];
        let initial_cfg = NvencSessionConfig::negotiate(
            &engine.gpu_profile,
            &ClientCodecCaps {
                supports_hevc_444_hw: true,
                supports_av1_444_hw: true,
                supports_dual_nv12_shader: true,
                supports_hdr10: false,
                max_refresh_hz: 120,
                supports_420: None,
            },
            EncodeQualityMode::VisualLossless444,
            640,
            360,
            120,
            150_000,
        );
        let fallback_cfg = initial_cfg
            .fallback_after_first_frame_failure()
            .expect("negotiated profile has one H.264 4:2:0 fallback");
        assert_eq!(fallback_cfg.codec, VideoCodec::H264);
        assert_eq!(fallback_cfg.chroma, ChromaFormat::Yuv420);
        assert_ne!(initial_cfg.codec, fallback_cfg.codec);
        let attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder =
            Box::new(FirstFrameFallbackEncoder {
                config: initial_cfg,
                fallback: fallback_cfg.clone(),
                pending_fallback: None,
                first_failure_pending: true,
                applied_fallback: false,
                encode_attempts: Arc::clone(&attempts),
                frame_id: 0,
            });

        // First encode fails non-terminally: one failure is recorded, no frame or announcement.
        let failed = engine
            .capture_and_encode_video_only()
            .expect("non-terminal failure keeps the tick alive");
        assert!(failed.frames.iter().all(|frame| frame.track_id != track_id));
        assert!(engine.take_pending_track_configs().is_empty());
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert!(!engine.tracks[&track_id].health.quarantined);

        // Second encode succeeds through the fallback and must announce the actual config once.
        let recovered = engine
            .capture_and_encode_video_only()
            .expect("fallback frame tick");
        let frame = recovered
            .frames
            .iter()
            .find(|frame| frame.track_id == track_id)
            .expect("fallback frame emitted on the same tick");
        assert_eq!(frame.frame.format_tag, fallback_cfg.format_tag());
        assert_eq!(frame.frame.format_tag, (2 << 4) | 2);
        let announcements = engine.take_pending_track_configs();
        assert_eq!(
            announcements.len(),
            1,
            "fallback must announce exactly one track config"
        );
        match &announcements[0] {
            ControlMessage::ConfigureVideoTrack(cfg) => {
                assert_eq!(cfg.track_id, track_id);
                assert_eq!(cfg.target_id, engine.tracks[&track_id].display_id as u64);
                assert_eq!(cfg.codec, fallback_cfg.codec);
                assert_eq!(cfg.chroma, fallback_cfg.chroma);
                assert_eq!(cfg.bit_depth, fallback_cfg.bit_depth);
                assert_eq!(cfg.quality_mode, fallback_cfg.quality_mode);
                assert_eq!(cfg.width, fallback_cfg.width);
                assert_eq!(cfg.height, fallback_cfg.height);
                assert_eq!(cfg.target_fps, fallback_cfg.target_fps);
                assert_eq!(cfg.max_bitrate_kbps, fallback_cfg.max_bitrate_kbps);
                assert_eq!(cfg.intra_refresh, fallback_cfg.intra_refresh);
            }
            other => panic!("expected ConfigureVideoTrack, got {other:?}"),
        }
        assert_eq!(
            engine
                .track_encoder(track_id)
                .expect("track")
                .config()
                .codec,
            fallback_cfg.codec
        );
        assert!(
            engine.take_pending_track_configs().is_empty(),
            "fallback announcement is drained exactly once"
        );

        // Later ticks stay on the fallback configuration without re-announcing it.
        let next = engine
            .capture_and_encode_video_only()
            .expect("subsequent tick");
        assert!(next.frames.iter().any(|frame| frame.track_id == track_id));
        assert!(engine.take_pending_track_configs().is_empty());
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn e10_terminal_encoder_error_quarantines_track_immediately() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        let attempts1 = Arc::new(AtomicU64::new(0));
        let reconfigure1 = Arc::new(AtomicU64::new(0));
        let reason1 = "simulated terminal encoder failure on track 1";
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: reason1.into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::clone(&attempts1),
            reconfigure_attempts: Arc::clone(&reconfigure1),
        });

        let first = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps tick alive");
        assert!(first.frames.iter().any(|frame| frame.track_id == 2));
        assert!(first.frames.iter().all(|frame| frame.track_id != 1));
        assert_eq!(
            attempts1.load(Ordering::Relaxed),
            1,
            "terminal failure must quarantine on the first attempt, not after 60"
        );
        {
            let health = &engine.tracks[&1].health;
            assert!(health.quarantined);
            assert!(health.terminal);
            assert!(health.consecutive_failures < MAX_MEDIA_FAILURES);
            assert!(
                health
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains(reason1)),
                "last_error must retain the terminal reason: {:?}",
                health.last_error
            );
        }
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            1,
            "terminal track is polled once"
        );

        for tick in 1..=5 {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("healthy track continues after terminal quarantine");
            assert!(
                raw.frames.iter().any(|frame| frame.track_id == 2),
                "tick {tick}: healthy track must keep emitting frames"
            );
            assert!(raw.frames.iter().all(|frame| frame.track_id != 1));
        }
        assert_eq!(attempts1.load(Ordering::Relaxed), 1);
        assert_eq!(
            capture_attempts_for(&capture_attempts, 0),
            1,
            "quarantined terminal track must not be captured again"
        );
        assert_eq!(engine.track_ids(), vec![1, 2]);

        // A codec renegotiation must not reconfigure or retry the terminal track either.
        let caps = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                },
            ))
            .expect("codec capability update handled");
        assert!(caps.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        assert_eq!(reconfigure1.load(Ordering::Relaxed), 0);
        assert_eq!(attempts1.load(Ordering::Relaxed), 1);
        let config2 = engine.track_encoder(2).expect("track 2").config().clone();

        // Now make the remaining track terminal as well: all tracks fail together.
        let attempts2 = Arc::new(AtomicU64::new(0));
        let reconfigure2 = Arc::new(AtomicU64::new(0));
        let reason2 = "simulated terminal encoder failure on track 2";
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(TerminalFailureEncoder {
            config: config2,
            reason: reason2.into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::clone(&attempts2),
            reconfigure_attempts: Arc::clone(&reconfigure2),
        });
        let capture2_before = capture_attempts_for(&capture_attempts, 1);
        let terminal = match engine.capture_and_encode_video_only() {
            Ok(_) => panic!("all terminal tracks must return AllVideoTracksFailed"),
            Err(error) => error,
        };
        match terminal {
            HostError::AllVideoTracksFailed(reason) => {
                assert!(
                    reason.contains("track 1 (display 0)") && reason.contains(reason1),
                    "missing track 1 terminal detail: {reason}"
                );
                assert!(
                    reason.contains("track 2 (display 1)") && reason.contains(reason2),
                    "missing track 2 terminal detail: {reason}"
                );
            }
            other => panic!("expected AllVideoTracksFailed, got {other:?}"),
        }
        assert_eq!(attempts2.load(Ordering::Relaxed), 1);
        assert_eq!(
            capture_attempts_for(&capture_attempts, 1),
            capture2_before + 1
        );

        // The terminal outcome is sticky and never retries quarantined tracks.
        assert!(matches!(
            engine.capture_and_encode_video_only(),
            Err(HostError::AllVideoTracksFailed(_))
        ));
        assert!(matches!(
            engine.produce_media_tick(),
            Err(HostError::AllVideoTracksFailed(_))
        ));
        assert_eq!(attempts1.load(Ordering::Relaxed), 1);
        assert_eq!(attempts2.load(Ordering::Relaxed), 1);
        assert_eq!(capture_attempts_for(&capture_attempts, 0), 1);
        assert_eq!(
            capture_attempts_for(&capture_attempts, 1),
            capture2_before + 1
        );
    }

    #[test]
    fn e10_terminal_reconfigure_failure_quarantines_track_without_rebuild() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        let attempts1 = Arc::new(AtomicU64::new(0));
        let reconfigure1 = Arc::new(AtomicU64::new(0));
        let reason1 = "simulated terminal reconfigure failure on track 1";
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: reason1.into(),
            terminal_on_reconfigure: true,
            encode_attempts: Arc::clone(&attempts1),
            reconfigure_attempts: Arc::clone(&reconfigure1),
        });
        let mut topology = engine.virtual_display.topology().clone();
        topology.displays[0].width = 800;
        topology.displays[0].height = 600;
        engine.virtual_display.commit_display_topology(topology);
        let actions = engine.ensure_tracks();
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult { .. })
                    | SessionOutboundAction::CloseSession
            )),
            "a terminal track failure must isolate only the track, got {actions:?}"
        );
        assert_eq!(reconfigure1.load(Ordering::Relaxed), 1);
        let health = &engine.tracks[&1].health;
        assert!(health.quarantined && health.terminal);
        assert!(
            health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(reason1))
        );
        // Another ensure_tracks pass must not retry or rebuild the terminal track.
        let _ = engine.ensure_tracks();
        assert_eq!(reconfigure1.load(Ordering::Relaxed), 1);
        let tick = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps streaming");
        assert!(tick.frames.iter().any(|frame| frame.track_id == 2));
        assert!(tick.frames.iter().all(|frame| frame.track_id != 1));
        assert_eq!(attempts1.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn e10_terminal_control_reconfigure_quarantines_track_without_failing_session() {
        let mut engine = local_auth_engine("", 0xE10C);
        engine
            .handle_control_message(auth_message("e10-client", [0; 32]))
            .expect("authenticate synthetic engine");
        settle_legacy_caps(&mut engine);
        let track_id = engine.track_ids()[0];
        let config = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let attempts = Arc::new(AtomicU64::new(0));
        let reconfigure = Arc::new(AtomicU64::new(0));
        let reason = "simulated terminal control reconfigure failure";
        engine.tracks.get_mut(&track_id).expect("track").encoder =
            Box::new(TerminalFailureEncoder {
                config: config.clone(),
                reason: reason.into(),
                terminal_on_reconfigure: true,
                encode_attempts: Arc::clone(&attempts),
                reconfigure_attempts: Arc::clone(&reconfigure),
            });
        let track_cfg = prismadesk_proto::VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: config.codec,
            chroma: config.chroma,
            bit_depth: config.bit_depth,
            quality_mode: config.quality_mode,
            width: config.width,
            height: config.height,
            target_fps: config.target_fps,
            max_bitrate_kbps: config.max_bitrate_kbps,
            intra_refresh: config.intra_refresh,
        };
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg.clone()))
            .expect("terminal reconfigure must not fail the whole session");
        assert!(
            matches!(
                actions.as_slice(),
                [SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: removed })] if *removed == track_id
            ),
            "terminal track failure must remove the track at the client, got {actions:?}"
        );
        assert_eq!(reconfigure.load(Ordering::Relaxed), 1);
        let health = &engine.tracks[&track_id].health;
        assert!(health.quarantined && health.terminal);
        assert!(
            health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains(reason))
        );
        // A second ConfigureVideoTrack for the terminal track is ignored, not retried.
        engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("terminal track control command ignored");
        assert_eq!(reconfigure.load(Ordering::Relaxed), 1);
        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                assert!(detail.contains(reason), "missing terminal detail: {detail}");
            }
            other => panic!("expected AllVideoTracksFailed, got {other:?}"),
        }
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn e10_v2_client_caps_negotiate_hevc_420_and_legacy_variant_resets_to_h264() {
        use prismadesk_proto::{Chroma420Caps, ChromaFormat, VideoCodec};

        let mut engine = local_auth_engine("", 0xE10C);
        engine
            .handle_control_message(auth_message("e10-hevc420", [0; 32]))
            .expect("authenticate synthetic engine");
        let track_id = engine.track_ids()[0];

        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: Chroma420Caps {
                        h264: false,
                        hevc: true,
                        av1: false,
                    },
                },
            ))
            .expect("V2 capabilities handled");
        assert_eq!(
            engine.client_caps.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            })
        );
        let hevc = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(hevc.codec, VideoCodec::Hevc);
        assert_eq!(hevc.chroma, ChromaFormat::Yuv420);
        assert!(!hevc.dual_nv12_mode);

        // The legacy variant carries no V2 capabilities and returns to the H.264 compatibility path.
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                },
            ))
            .expect("legacy capabilities handled");
        assert_eq!(engine.client_caps.supports_420, None);
        let h264 = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(h264.codec, VideoCodec::H264);
        assert_eq!(h264.chroma, ChromaFormat::Yuv420);
        assert!(!h264.dual_nv12_mode);
    }

    /// Fake encoder whose reconfigure fails with a non-terminal error.
    struct NonTerminalReconfigureFailureEncoder {
        config: NvencSessionConfig,
    }

    impl VideoEncoderBackend for NonTerminalReconfigureFailureEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.config
        }

        fn reconfigure(&mut self, _config: NvencSessionConfig) -> Result<(), EncoderError> {
            Err(EncoderError::InvalidConfig(
                "simulated reconfigure failure".into(),
            ))
        }

        fn encode_frame(
            &mut self,
            _frame: &CapturedFrame,
            _force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            Err(EncoderError::InvalidConfig(
                "simulated encoder unavailable".into(),
            ))
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<crate::encode_nvenc::ReferenceInvalidationRecord> {
            None
        }
    }

    /// Fake encoder that accepts reconfiguration, counts encode attempts and emits one frame.
    struct ConfigurableEncoder {
        config: NvencSessionConfig,
        encode_attempts: Arc<AtomicU64>,
        frame_id: u32,
    }

    impl VideoEncoderBackend for ConfigurableEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.config
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            self.config = config;
            Ok(())
        }

        fn encode_frame(
            &mut self,
            frame: &CapturedFrame,
            _force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            self.encode_attempts.fetch_add(1, Ordering::Relaxed);
            self.frame_id = self.frame_id.saturating_add(1);
            Ok(vec![EncodedFrameOutput {
                substream_id: 0,
                frame_id: self.frame_id,
                is_keyframe: self.frame_id == 1,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag: self.config.format_tag(),
                capture_pts_us: frame.capture_timestamp_us,
                bitstream: vec![0x5A; 8].into(),
            }])
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<crate::encode_nvenc::ReferenceInvalidationRecord> {
            None
        }
    }

    /// Bounded recovery regression mode: forced encodes keep returning an output that cannot
    /// complete recovery.
    #[derive(Clone, Copy)]
    enum StuckRecoveryMode {
        Empty,
        Predicted,
        SingleSubstream,
    }

    /// Scripted encoder that mirrors hardware keyframe-request consumption.
    ///
    /// `force_keyframe` arms a one-shot flag and `encode_frame` consumes it before it can fail.
    /// Successful batches are keyframes only while the current attempt was forced; the first
    /// frame is always a keyframe.
    struct ScriptedRecoveryEncoder {
        config: NvencSessionConfig,
        frame_id: u32,
        force_requested: bool,
        force_requests: Arc<AtomicU64>,
        encode_attempts: Arc<AtomicU64>,
        fail_next_forced: bool,
        ignore_next_forced: bool,
        partial_dual_keyframe_once: bool,
        stuck_recovery: Option<StuckRecoveryMode>,
    }

    impl ScriptedRecoveryEncoder {
        fn new(
            config: NvencSessionConfig,
            force_requests: Arc<AtomicU64>,
            encode_attempts: Arc<AtomicU64>,
        ) -> Self {
            Self {
                config,
                frame_id: 0,
                force_requested: false,
                force_requests,
                encode_attempts,
                fail_next_forced: false,
                ignore_next_forced: false,
                partial_dual_keyframe_once: false,
                stuck_recovery: None,
            }
        }

        fn with_last_frame_id(mut self, frame_id: u32) -> Self {
            self.frame_id = frame_id;
            self
        }

        fn with_fail_next_forced(mut self) -> Self {
            self.fail_next_forced = true;
            self
        }

        fn with_ignore_next_forced(mut self) -> Self {
            self.ignore_next_forced = true;
            self
        }

        fn with_partial_dual_keyframe_once(mut self) -> Self {
            self.partial_dual_keyframe_once = true;
            self
        }

        fn with_stuck_recovery(mut self, mode: StuckRecoveryMode) -> Self {
            self.stuck_recovery = Some(mode);
            self
        }
    }

    impl VideoEncoderBackend for ScriptedRecoveryEncoder {
        fn config(&self) -> &NvencSessionConfig {
            &self.config
        }

        fn force_keyframe(&mut self) {
            self.force_requested = true;
            self.force_requests.fetch_add(1, Ordering::Relaxed);
        }

        fn reconfigure(&mut self, config: NvencSessionConfig) -> Result<(), EncoderError> {
            self.config = config;
            Ok(())
        }

        fn encode_frame(
            &mut self,
            frame: &CapturedFrame,
            force_idr: bool,
        ) -> Result<Vec<EncodedFrameOutput>, EncoderError> {
            self.encode_attempts.fetch_add(1, Ordering::Relaxed);
            let forced = force_idr || std::mem::replace(&mut self.force_requested, false);
            if forced && self.fail_next_forced {
                self.fail_next_forced = false;
                return Err(EncoderError::InvalidConfig(
                    "scripted non-terminal recovery encode failure".into(),
                ));
            }
            if let Some(mode) = self.stuck_recovery {
                if forced {
                    self.frame_id = self.frame_id.saturating_add(1);
                    let frame_id = self.frame_id;
                    let format_tag = self.config.format_tag();
                    let outputs = match mode {
                        StuckRecoveryMode::Empty => Vec::new(),
                        StuckRecoveryMode::Predicted => vec![EncodedFrameOutput {
                            substream_id: 0,
                            frame_id,
                            is_keyframe: false,
                            is_intra_refresh: false,
                            host_encode_us: 1,
                            format_tag,
                            capture_pts_us: frame.capture_timestamp_us,
                            bitstream: vec![0x5C; 8].into(),
                        }],
                        StuckRecoveryMode::SingleSubstream => vec![EncodedFrameOutput {
                            substream_id: 0,
                            frame_id,
                            is_keyframe: true,
                            is_intra_refresh: false,
                            host_encode_us: 1,
                            format_tag,
                            capture_pts_us: frame.capture_timestamp_us,
                            bitstream: vec![0x5D; 8].into(),
                        }],
                    };
                    return Ok(outputs);
                }
            }
            self.frame_id = self.frame_id.saturating_add(1);
            let frame_id = self.frame_id;
            let mut primary_keyframe = forced || frame_id == 1;
            if forced && self.ignore_next_forced {
                self.ignore_next_forced = false;
                primary_keyframe = false;
            }
            let dual_nv12 = self.config.dual_nv12_mode;
            let mut substream1_keyframe = primary_keyframe;
            if dual_nv12 && forced && self.partial_dual_keyframe_once {
                self.partial_dual_keyframe_once = false;
                substream1_keyframe = false;
            }
            let format_tag = self.config.format_tag();
            let mut outputs = vec![EncodedFrameOutput {
                substream_id: 0,
                frame_id,
                is_keyframe: primary_keyframe,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag,
                capture_pts_us: frame.capture_timestamp_us,
                bitstream: vec![0x5A; 8].into(),
            }];
            if dual_nv12 {
                outputs.push(EncodedFrameOutput {
                    substream_id: 1,
                    frame_id,
                    is_keyframe: substream1_keyframe,
                    is_intra_refresh: false,
                    host_encode_us: 1,
                    format_tag,
                    capture_pts_us: frame.capture_timestamp_us,
                    bitstream: vec![0x5B; 8].into(),
                });
            }
            Ok(outputs)
        }

        fn invalidate_reference_frames(
            &mut self,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) -> Result<bool, EncoderError> {
            Ok(false)
        }

        fn last_invalidation(&self) -> Option<crate::encode_nvenc::ReferenceInvalidationRecord> {
            None
        }
    }

    struct TestTransportPair {
        host: Arc<HybridSessionTransport>,
        client: Arc<HybridSessionTransport>,
        client_addr: SocketAddr,
    }

    fn test_transport_pair(
        session_id: u64,
        host_device_id: &str,
        client_device_id: &str,
    ) -> TestTransportPair {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let client_socket = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let host_socket = Arc::new(HybridSessionTransport::bind_any_ipv4(0).unwrap());
        let client_addr = SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            client_socket.local_addr().unwrap().port(),
        );
        let client_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .unwrap(),
        );
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .unwrap(),
        );
        let client = Arc::new(HybridSessionTransport::new(
            client_socket,
            session_id,
            client_device_id,
            client_cipher,
            1,
        ));
        let host = Arc::new(HybridSessionTransport::new(
            host_socket,
            session_id,
            host_device_id,
            host_cipher,
            1,
        ));
        TestTransportPair {
            host,
            client,
            client_addr,
        }
    }

    fn spawn_test_egress_task(
        transport: &Arc<HybridSessionTransport>,
    ) -> (
        tokio::sync::mpsc::UnboundedSender<EgressItem>,
        tokio::sync::mpsc::Sender<EgressItem>,
        Arc<LatestMediaQueue>,
        tokio::task::JoinHandle<Option<String>>,
    ) {
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<EgressItem>();
        let (retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel::<EgressItem>(8);
        let media = Arc::new(MediaGate::default());
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));
        let task = spawn_egress_task(
            Arc::clone(transport),
            media,
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        (control_tx, retransmit_tx, media_queue, task)
    }

    fn undecodable_h264_420_config() -> NvencSessionConfig {
        use prismadesk_proto::{Chroma420Caps, ChromaFormat, VideoCodec};
        let caps = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: Some(Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            }),
        };
        let config = NvencSessionConfig::negotiate(
            &GpuCapabilityProfile::rtx_5070_ti(),
            &caps,
            EncodeQualityMode::VisualLossless444,
            640,
            360,
            120,
            150_000,
        );
        assert!(!config.allow_h264_fallback);
        assert_eq!(config.codec, VideoCodec::H264);
        assert_eq!(config.chroma, ChromaFormat::Yuv420);
        config
    }

    #[test]
    fn f06_client_codec_caps_reconfigure_failure_rejects_session_with_reason() {
        use prismadesk_proto::Chroma420Caps;
        let session_id = 0xF061;
        let mut engine = local_auth_engine("", session_id);
        engine
            .handle_control_message(auth_message("f06-cap-client", [0; 32]))
            .expect("authenticate synthetic engine");
        let track_id = engine.track_ids()[0];
        let cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        engine.tracks.get_mut(&track_id).expect("track").encoder =
            Box::new(NonTerminalReconfigureFailureEncoder { config: cfg });
        let actions = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: Chroma420Caps {
                        h264: true,
                        hevc: false,
                        av1: false,
                    },
                },
            ))
            .expect("non-terminal reconfigure failure must not return Err");
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }) if reason.starts_with("host capture/encode failed: ")
                    && reason.contains("simulated reconfigure failure")
            )),
            "client must receive the concrete reconfigure failure, got {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, SessionOutboundAction::CloseSession)),
            "reconfigure failure must close the session after the rejection, got {actions:?}"
        );
    }

    #[test]
    fn e10_multitrack_codec_capability_failure_fences_partial_reconfigure_once() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine = dual_display_engine(failing_displays, capture_attempts);
        assert_eq!(engine.track_ids(), vec![1, 2]);
        assert_eq!(
            engine.track_encoder(1).expect("track 1").config().codec,
            VideoCodec::H264
        );
        let second_config = engine.track_encoder(2).expect("track 2").config().clone();
        engine.tracks.get_mut(&2).expect("track 2").encoder =
            Box::new(NonTerminalReconfigureFailureEncoder {
                config: second_config,
            });
        let before_epoch = engine.media.current();
        let old_cache = engine.retransmit_cache();

        let actions = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: true,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: prismadesk_proto::Chroma420Caps {
                        h264: false,
                        hevc: true,
                        av1: false,
                    },
                },
            ))
            .expect("a later track's non-terminal failure is reported as actions");

        assert_eq!(
            engine.track_encoder(1).expect("track 1").config().codec,
            VideoCodec::Hevc,
            "the first track must reconfigure before the second track fails"
        );
        assert_eq!(
            engine.media.current(),
            before_epoch + 1,
            "partial reconfigure failure must still fence media exactly once"
        );
        assert!(!Arc::ptr_eq(&old_cache, &engine.retransmit_cache()));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) if reason.contains("video track 2 reconfigure failed")
                && reason.contains("simulated reconfigure failure")
        )));
    }

    #[test]
    fn f06_control_configure_video_track_reconfigure_failure_rejects_session_with_reason() {
        let session_id = 0xF062;
        let mut engine = local_auth_engine("", session_id);
        engine
            .handle_control_message(auth_message("f06-control-client", [0; 32]))
            .expect("authenticate synthetic engine");
        settle_legacy_caps(&mut engine);
        let track_id = engine.track_ids()[0];
        let cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let track_cfg = prismadesk_proto::VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: cfg.codec,
            chroma: cfg.chroma,
            bit_depth: cfg.bit_depth,
            quality_mode: cfg.quality_mode,
            width: cfg.width,
            height: cfg.height,
            target_fps: cfg.target_fps,
            max_bitrate_kbps: cfg.max_bitrate_kbps,
            intra_refresh: cfg.intra_refresh,
        };
        engine.tracks.get_mut(&track_id).expect("track").encoder =
            Box::new(NonTerminalReconfigureFailureEncoder { config: cfg });
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("non-terminal reconfigure failure must not return Err");
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }) if reason.starts_with("host capture/encode failed: ")
                    && reason.contains("simulated reconfigure failure")
            )),
            "client must receive the concrete reconfigure failure, got {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, SessionOutboundAction::CloseSession)),
            "reconfigure failure must close the session after the rejection, got {actions:?}"
        );
    }

    #[tokio::test]
    async fn f06_initialization_failure_retransmits_after_path_wait_and_waits_for_ack() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xF063, "f06-host", "f06-client");
        let init_error = HostError::Encoder(EncoderError::InvalidConfig(
            "simulated initialization detail".into(),
        ));
        let expected_reason = format!("host capture/encode failed: {init_error}");
        let started = Instant::now();
        let host_for_join = Arc::clone(&host);
        let ((), event) = tokio::join!(
            deliver_engine_initialization_failure(&host_for_join, &init_error),
            async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
                tokio::time::timeout(Duration::from_secs(2), client.recv_event())
                    .await
                    .expect("client must receive the initialization rejection after retry")
                    .expect("receive rejection")
            }
        );
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) => {
                assert_eq!(reason, expected_reason);
                assert!(reason.starts_with("host capture/encode failed: "));
                assert!(reason.contains("simulated initialization detail"));
            }
            other => panic!("expected a concrete AuthResult rejection, got {other:?}"),
        }
        assert_eq!(
            host_for_join.pending_reliable_control_count(),
            0,
            "the rejection must be acknowledged before delivery returns"
        );
        assert!(
            started.elapsed() < INIT_FAILURE_DELIVERY_TIMEOUT,
            "delivery should return as soon as acknowledged, elapsed {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn f06_initialization_failure_without_path_is_bounded_by_path_wait() {
        let TestTransportPair { host, .. } = test_transport_pair(0xF064, "f06-host", "f06-client");
        let init_error = HostError::Encoder(EncoderError::InvalidConfig("no path detail".into()));
        let started = Instant::now();
        deliver_engine_initialization_failure(&host, &init_error).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= INIT_FAILURE_PATH_WAIT - Duration::from_millis(50),
            "delivery must wait briefly for a transport path, elapsed {elapsed:?}"
        );
        assert!(
            elapsed < INIT_FAILURE_DELIVERY_TIMEOUT + Duration::from_millis(200),
            "path wait must stay bounded, elapsed {elapsed:?}"
        );
        assert_eq!(
            host.pending_reliable_control_count(),
            1,
            "an unacknowledged rejection stays queued for a future path"
        );
    }

    #[test]
    fn s04_single_terminal_track_is_removed_and_not_reannounced() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let reason = "simulated terminal encoder failure on track 1";
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: reason.into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });
        let raw = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps the tick alive");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert!(raw.frames.iter().all(|frame| frame.track_id != 1));
        let pending = engine.take_pending_track_configs();
        assert!(
            matches!(
                pending.as_slice(),
                [ControlMessage::RemoveVideoTrack { track_id: 1 }]
            ),
            "single terminal track failure must remove the track, got {pending:?}"
        );
        let next = engine
            .capture_and_encode_video_only()
            .expect("healthy track continues after terminal failure");
        assert!(next.frames.iter().any(|frame| frame.track_id == 2));
        assert!(
            engine.take_pending_track_configs().is_empty(),
            "the removal must be announced exactly once"
        );
        let actions = engine.ensure_tracks();
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.track_id == 1
            )),
            "terminal track must not be re-announced: {actions:?}"
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == 2
        )));
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
            )),
            "ensure_tracks must not repeat the removal: {actions:?}"
        );
    }

    #[test]
    fn s04_quarantined_track_is_removed_and_not_reannounced_or_retried() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TimedOutEncoder {
            config: config1,
            attempts: Arc::clone(&encode_attempts),
        });
        for tick in 1..=u64::from(MAX_MEDIA_FAILURES) {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("healthy track keeps the tick alive");
            if tick == u64::from(MAX_MEDIA_FAILURES) {
                assert!(
                    raw.frames
                        .iter()
                        .all(|frame| frame.track_id != 2 || frame.frame.is_keyframe),
                    "tick {tick}: isolation must not release a pre-fence predicted frame"
                );
            } else {
                assert!(
                    raw.frames.iter().any(|frame| frame.track_id == 2),
                    "tick {tick}: healthy track must keep emitting frames"
                );
            }
        }
        let pending = engine.take_pending_track_configs();
        assert!(
            matches!(
                pending.as_slice(),
                [ControlMessage::RemoveVideoTrack { track_id: 1 }]
            ),
            "quarantined track must remove the track once, got {pending:?}"
        );
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES)
        );
        let after = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps streaming after quarantine");
        assert!(after.frames.iter().all(|frame| frame.track_id == 2));
        assert!(engine.take_pending_track_configs().is_empty());
        let actions = engine.ensure_tracks();
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.track_id == 1
            )),
            "quarantined track must not be re-announced: {actions:?}"
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == 2
        )));
        assert!(
            engine.tracks[&1].health.quarantined && !engine.tracks[&1].health.terminal,
            "ensure_tracks must not revive a quarantined track without a reconfiguration"
        );
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES)
        );
    }

    #[test]
    fn e10_client_without_h264_420_decoder_gets_terminal_track_reason_and_no_frames() {
        use prismadesk_proto::Chroma420Caps;
        let session_id = 0xE104;
        let mut engine = local_auth_engine("", session_id);
        engine
            .handle_control_message(auth_message("e10-h264-client", [0; 32]))
            .expect("authenticate synthetic engine");
        let track_id = engine.track_ids()[0];
        let cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(ConfigurableEncoder {
            config: cfg,
            encode_attempts: Arc::clone(&encode_attempts),
            frame_id: 0,
        });
        let actions = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: Chroma420Caps {
                        h264: false,
                        hevc: false,
                        av1: false,
                    },
                },
            ))
            .expect("codec capability update handled without error");
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: removed })
                    if *removed == track_id
            )),
            "undecodable track must be removed at the client, got {actions:?}"
        );
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == track_id
        )));
        let health = &engine.tracks[&track_id].health;
        assert!(health.terminal && health.quarantined);
        assert!(
            health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("H.264 4:2:0"))
        );
        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                assert!(
                    detail.contains("H.264 4:2:0"),
                    "missing undecodable H.264 4:2:0 reason: {detail}"
                );
            }
            other => panic!("expected AllVideoTracksFailed for undecodable track, got {other:?}"),
        }
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            0,
            "an undecodable H.264 4:2:0 track must not encode any frame"
        );
    }

    #[test]
    fn e10_undecodable_h264_420_track_is_isolated_while_healthy_track_continues() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let cfg1 = undecodable_h264_420_config();
        let encode_attempts1 = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(ConfigurableEncoder {
            config: cfg1,
            encode_attempts: Arc::clone(&encode_attempts1),
            frame_id: 0,
        });
        let raw = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps the tick alive");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert!(raw.frames.iter().all(|frame| frame.track_id != 1));
        assert_eq!(encode_attempts1.load(Ordering::Relaxed), 0);
        let health = &engine.tracks[&1].health;
        assert!(health.terminal && health.quarantined);
        assert!(
            health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("H.264 4:2:0"))
        );
        let pending = engine.take_pending_track_configs();
        assert!(
            matches!(
                pending.as_slice(),
                [ControlMessage::RemoveVideoTrack { track_id: 1 }]
            ),
            "undecodable track must be removed, got {pending:?}"
        );
        let actions = engine.ensure_tracks();
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == 1
        )));
    }

    #[tokio::test]
    async fn session_close_flush_pumps_inbound_ack_before_teardown() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE105, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        let (control_tx, _retransmit_tx, _media_tx, egress_task) = spawn_test_egress_task(&host);
        let reason = "host capture/encode failed: simulated terminal failure";
        control_tx
            .send(EgressItem::Control(ControlMessage::AuthResult {
                accepted: false,
                reason: reason.into(),
                host_gpu_name: String::new(),
                topology: None,
            }))
            .expect("queue rejection");
        let client_recv = async {
            tokio::time::timeout(Duration::from_secs(2), client.recv_event())
                .await
                .expect("client must receive the rejection")
                .expect("receive rejection")
        };
        let (outcome, event) = tokio::join!(
            flush_egress_pumping_inbound(
                &host,
                &control_tx,
                EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE
            ),
            client_recv
        );
        let outcome = outcome.expect("flush must report an outcome");
        assert!(
            outcome.acknowledged,
            "flush must wait for the reliable ACK before tearing down: {outcome:?}"
        );
        assert_eq!(outcome.pending_control, 0);
        assert!(outcome.send_error.is_none());
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted: false,
                reason: received,
                ..
            }) => assert_eq!(received, reason),
            other => panic!("expected rejection, got {other:?}"),
        }
        assert_eq!(host.pending_reliable_control_count(), 0);
        egress_task.abort();
        let _ = egress_task.await;
    }

    #[tokio::test]
    async fn terminal_rejection_flush_waits_for_ack_pumped_by_control_loop() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE106, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        let (control_tx, _retransmit_tx, _media_tx, egress_task) = spawn_test_egress_task(&host);
        let pump_host = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                loop {
                    let _ = host.recv_event().await;
                }
            })
        };
        let rejection = ControlMessage::AuthResult {
            accepted: false,
            reason: "host capture/encode failed: simulated terminal failure".into(),
            host_gpu_name: String::new(),
            topology: None,
        };
        let (delivered, event) = tokio::join!(
            send_terminal_rejection_and_flush(&control_tx, rejection),
            async {
                tokio::time::timeout(Duration::from_secs(2), client.recv_event())
                    .await
                    .expect("client must receive the rejection")
                    .expect("receive rejection")
            }
        );
        assert!(
            delivered,
            "flush must confirm the rejection was acknowledged, got {event:?}"
        );
        assert_eq!(host.pending_reliable_control_count(), 0);
        pump_host.abort();
        let _ = pump_host.await;
        egress_task.abort();
        let _ = egress_task.await;
    }

    #[tokio::test]
    async fn egress_flush_reports_unacknowledged_control_and_send_error_after_bounded_timeout() {
        let TestTransportPair {
            host,
            client: _client,
            client_addr,
        } = test_transport_pair(0xE107, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        // Fill the reliable control queue without pumping client ACKs, so the next reliable
        // admission fails before queueing.
        for track_id in 0..prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            host.send_control(&ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe {
                    track_id: track_id as u16,
                },
            ))
            .await
            .expect("fill reliable control queue");
        }
        let (control_tx, _retransmit_tx, _media_tx, egress_task) = spawn_test_egress_task(&host);
        let non_critical = ControlMessage::PrivacyModeStatus {
            active: false,
            curtain_monitors: 0,
            physical_input_blocked: false,
            local_speakers_muted: false,
        };
        assert!(!is_critical_control_message(&non_critical));
        assert!(!uses_unreliable_control_path(&non_critical));
        control_tx
            .send(EgressItem::Control(non_critical))
            .expect("queue non-critical reliable control");
        let started = Instant::now();
        let outcome = await_egress_flush(&control_tx, EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE)
            .await
            .expect("egress flush must report an outcome after the bounded wait");
        assert!(!outcome.acknowledged);
        assert_eq!(
            outcome.pending_control,
            prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES
        );
        assert!(
            outcome
                .send_error
                .as_deref()
                .is_some_and(|error| error.contains("reliable control queue full")),
            "outer reliable admission error must be propagated upward: {outcome:?}"
        );
        assert!(
            started.elapsed() >= EGRESS_FLUSH_TIMEOUT - Duration::from_millis(100),
            "flush must wait for acknowledgement, elapsed {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < EGRESS_FLUSH_TIMEOUT + Duration::from_secs(1),
            "flush must stay bounded, elapsed {:?}",
            started.elapsed()
        );
        egress_task.abort();
        let _ = egress_task.await;
    }

    fn non_critical_reliable_control() -> ControlMessage {
        ControlMessage::PrivacyModeStatus {
            active: false,
            curtain_monitors: 0,
            physical_input_blocked: false,
            local_speakers_muted: false,
        }
    }

    fn track_7_config() -> VideoTrackConfig {
        VideoTrackConfig {
            track_id: 7,
            target_id: 0,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::AdaptiveWan,
            width: 640,
            height: 360,
            target_fps: 60,
            max_bitrate_kbps: 1_000,
            intra_refresh: false,
        }
    }

    fn track_7_shards() -> Vec<EncodedVideoShard> {
        packetize_media_tick(&RawMediaTick {
            frames: vec![TrackFrame {
                track_id: 7,
                frame: EncodedFrameOutput {
                    substream_id: 0,
                    frame_id: 1,
                    is_keyframe: true,
                    is_intra_refresh: false,
                    host_encode_us: 1,
                    format_tag: 0,
                    capture_pts_us: 1,
                    bitstream: vec![1; 32].into(),
                },
            }],
            ..RawMediaTick::default()
        })
        .expect("packetize track 7")
    }

    async fn fill_reliable_control_queue(host: &HybridSessionTransport) {
        for track_id in 0..prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            host.send_control(&ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe {
                    track_id: track_id as u16,
                },
            ))
            .await
            .expect("fill reliable control queue");
        }
    }

    #[tokio::test]
    async fn egress_reliable_non_critical_initial_send_failure_is_not_reported_to_flush() {
        let TestTransportPair { host, .. } =
            test_transport_pair(0xE108, "flush-host", "flush-client");
        assert!(host.active_path().is_none());
        let (control_tx, _retransmit_tx, _media_tx, egress_task) = spawn_test_egress_task(&host);
        let message = non_critical_reliable_control();
        assert!(!is_critical_control_message(&message));
        assert!(!uses_unreliable_control_path(&message));
        control_tx
            .send(EgressItem::Control(message))
            .expect("queue non-critical reliable control");
        let deadline = Instant::now() + Duration::from_secs(2);
        while host.pending_reliable_control_count() == 0 {
            assert!(
                Instant::now() < deadline,
                "the reliable queue must own the message even when its initial send fails"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(host.pending_reliable_control_count(), 1);
        let outcome = await_egress_flush(&control_tx, EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE)
            .await
            .expect("flush outcome");
        assert!(!outcome.acknowledged);
        assert_eq!(outcome.pending_control, 1);
        assert!(
            outcome.send_error.is_none(),
            "a queue-owned initial send failure must not be reported to Flush: {:?}",
            outcome.send_error
        );
        assert!(
            !egress_task.is_finished(),
            "a queue-owned non-critical control must not end egress"
        );
        egress_task.abort();
        let _ = egress_task.await;
    }

    #[tokio::test]
    async fn egress_unreliable_pong_fallback_does_not_feed_flush_send_error() {
        let TestTransportPair { host, .. } =
            test_transport_pair(0xE109, "flush-host", "flush-client");
        assert!(host.active_path().is_none());
        let (control_tx, _retransmit_tx, _media_tx, egress_task) = spawn_test_egress_task(&host);
        let pong = ControlMessage::Pong {
            client_send_us: 1,
            host_recv_us: 2,
        };
        assert!(uses_unreliable_control_path(&pong));
        assert!(!is_critical_control_message(&pong));
        control_tx
            .send(EgressItem::Control(pong))
            .expect("queue unreliable Pong");
        let outcome = await_egress_flush(&control_tx, Duration::from_secs(2))
            .await
            .expect("flush outcome");
        assert!(outcome.acknowledged);
        assert_eq!(outcome.pending_control, 0);
        assert!(
            outcome.send_error.is_none(),
            "an unreliable Pong send failure must not feed Flush send_error: {:?}",
            outcome.send_error
        );
        assert!(!egress_task.is_finished());
        egress_task.abort();
        let _ = egress_task.await;
    }

    #[tokio::test]
    async fn egress_critical_control_retries_in_order_until_queue_drains() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE10B, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        fill_reliable_control_queue(&host).await;
        let media = Arc::new(MediaGate::default());
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel(1);
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));
        let egress = spawn_egress_task(
            Arc::clone(&host),
            Arc::clone(&media),
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
        let client_task = tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            loop {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(100), client.recv_event()).await {
                    Ok(Ok(InboundMediaEvent::Control(ControlMessage::RemoveVideoTrack {
                        track_id: 7,
                    }))) => {
                        let _ = seen_tx.send(());
                        break;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(1)).await,
                    Err(_) => {}
                }
            }
        });
        let host_pump = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                loop {
                    let _ = host.recv_event().await;
                }
            })
        };
        control_tx
            .send(EgressItem::Control(ControlMessage::RemoveVideoTrack {
                track_id: 7,
            }))
            .expect("queue critical RemoveVideoTrack");
        tokio::time::timeout(Duration::from_secs(4), seen_rx)
            .await
            .expect("critical control must be admitted after retrying until the queue drains")
            .expect("client must receive the retried critical message");
        assert!(
            media.egress_termination_reason().is_none(),
            "retry success must not terminate the host session"
        );
        assert!(!egress.is_finished());
        host_pump.abort();
        let _ = host_pump.await;
        client_task.abort();
        let _ = client_task.await;
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn egress_critical_control_exhaustion_returns_reason_and_records_termination() {
        let TestTransportPair {
            host,
            client: _client,
            client_addr,
        } = test_transport_pair(0xE10C, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        fill_reliable_control_queue(&host).await;
        let media = Arc::new(MediaGate::default());
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel(1);
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));
        let egress = spawn_egress_task(
            Arc::clone(&host),
            Arc::clone(&media),
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        control_tx
            .send(EgressItem::Control(ControlMessage::RemoveVideoTrack {
                track_id: 7,
            }))
            .expect("queue critical RemoveVideoTrack");
        let reason = tokio::time::timeout(Duration::from_secs(4), egress)
            .await
            .expect("critical admission must be bounded")
            .expect("egress join")
            .expect("exhausted critical admission must return an explicit reason");
        assert!(
            reason.contains("RemoveVideoTrack")
                && reason.contains("10 attempts")
                && reason.contains("reliable control queue full"),
            "unexpected critical admission reason: {reason:?}"
        );
        assert_eq!(
            media.egress_termination_reason().as_deref(),
            Some(reason.as_str()),
            "the shared termination reason must let the control loop end the host session"
        );
    }

    #[tokio::test]
    async fn egress_track_config_admission_failure_isolates_track_and_removes_it() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE10E, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        fill_reliable_control_queue(&host).await;
        let media = Arc::new(MediaGate::default());
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel(1);
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));
        let egress = spawn_egress_task(
            Arc::clone(&host),
            Arc::clone(&media),
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        control_tx
            .send(EgressItem::Control(ControlMessage::ConfigureVideoTrack(
                track_7_config(),
            )))
            .expect("queue track configuration");
        media_queue.push(EgressItem::Shards(0, track_7_shards(), Instant::now()));
        // Let all three track-config admission attempts fail while the queue stays full and the
        // critical removal enters its in-place retry sleep before ACKs are pumped.
        tokio::time::sleep(Duration::from_millis(60)).await;
        let (remove_tx, remove_rx) = tokio::sync::oneshot::channel();
        let client_task = tokio::spawn(async move {
            let mut saw_video = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            loop {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(100), client.recv_event()).await {
                    Ok(Ok(InboundMediaEvent::Control(ControlMessage::RemoveVideoTrack {
                        track_id: 7,
                    }))) => {
                        let _ = remove_tx.send(saw_video);
                        break;
                    }
                    Ok(Ok(InboundMediaEvent::VideoShard { shard_header, .. }))
                        if shard_header.track_id == 7 =>
                    {
                        saw_video = true;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(1)).await,
                    Err(_) => {}
                }
            }
        });
        let host_pump = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                loop {
                    let _ = host.recv_event().await;
                }
            })
        };
        let saw_video = tokio::time::timeout(Duration::from_secs(4), remove_rx)
            .await
            .expect("rejected track config must send RemoveVideoTrack over the critical path")
            .expect("client must receive RemoveVideoTrack");
        assert!(
            !saw_video,
            "video from a track whose configuration was never admitted must not escape"
        );
        assert!(media.egress_termination_reason().is_none());
        assert!(!egress.is_finished());
        host_pump.abort();
        let _ = host_pump.await;
        client_task.abort();
        let _ = client_task.await;
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn egress_track_config_initial_send_failure_after_admission_still_ready() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE10F, "flush-host", "flush-client");
        assert!(host.active_path().is_none());
        let media = Arc::new(MediaGate::default());
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel(1);
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));
        let egress = spawn_egress_task(
            Arc::clone(&host),
            Arc::clone(&media),
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        control_tx
            .send(EgressItem::Control(ControlMessage::ConfigureVideoTrack(
                track_7_config(),
            )))
            .expect("queue track configuration");
        let deadline = Instant::now() + Duration::from_secs(2);
        while host.pending_reliable_control_count() == 0 {
            assert!(
                Instant::now() < deadline,
                "reliable queue must own the track configuration after admission"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(
            host.pending_reliable_control_count(),
            1,
            "initial send failure must not duplicate or drop the admitted configuration"
        );
        // The initial send failed only because no path was active; the admitted configuration
        // still marks the track ready and retransmission delivers it once a path exists.
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        media_queue.push(EgressItem::Shards(0, track_7_shards(), Instant::now()));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let client_task = tokio::spawn(async move {
            let mut saw_config = false;
            let mut saw_video = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
            while !(saw_config && saw_video) && tokio::time::Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(100), client.recv_event()).await {
                    Ok(Ok(InboundMediaEvent::Control(ControlMessage::ConfigureVideoTrack(
                        config,
                    )))) if config.track_id == 7 => saw_config = true,
                    Ok(Ok(InboundMediaEvent::VideoShard { shard_header, .. }))
                        if shard_header.track_id == 7 =>
                    {
                        saw_video = true;
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(1)).await,
                    Err(_) => {}
                }
            }
            let _ = done_tx.send((saw_config, saw_video));
        });
        let host_pump = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                loop {
                    let _ = host.recv_event().await;
                }
            })
        };
        let (saw_config, saw_video) = tokio::time::timeout(Duration::from_secs(4), done_rx)
            .await
            .expect("track config delivery must complete")
            .expect("client task result");
        assert!(
            saw_config,
            "reliable retransmission must deliver the admitted configuration once a path exists"
        );
        assert!(
            saw_video,
            "a configuration whose initial send failed after admission must still mark the track ready"
        );
        assert!(media.egress_termination_reason().is_none());
        assert!(!egress.is_finished());
        host_pump.abort();
        let _ = host_pump.await;
        client_task.abort();
        let _ = client_task.await;
        egress.abort();
        let _ = egress.await;
    }

    #[test]
    fn f06_host_failure_prefix_on_ensure_tracks_errors() {
        // The shared helper enforces the host-failure prefix without double-prefixing.
        let actions = HostSessionEngine::track_backend_failure("simulated detail".into());
        match actions.as_slice() {
            [
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }),
                SessionOutboundAction::CloseSession,
            ] => assert_eq!(reason, "host capture/encode failed: simulated detail"),
            other => panic!("expected rejection and close, got {other:?}"),
        }
        let already = HostSessionEngine::track_backend_failure(
            "host capture/encode failed: already prefixed".into(),
        );
        match already.as_slice() {
            [
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }),
                ..,
            ] => assert_eq!(reason, "host capture/encode failed: already prefixed"),
            other => panic!("expected prefixed rejection, got {other:?}"),
        }

        // Hardware check after resize.
        let mut engine =
            HostSessionEngine::new_synthetic_rtx5070ti(HostConfig::default(), 640, 360)
                .expect("synthetic engine");
        engine.d3d11_device = Some(std::ptr::null_mut());
        let mut topology = engine.virtual_display.topology().clone();
        topology.displays[0].width = 800;
        topology.displays[0].height = 600;
        engine.virtual_display.commit_display_topology(topology);
        let actions = engine.ensure_tracks();
        match actions.as_slice() {
            [
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }),
                SessionOutboundAction::CloseSession,
            ] => {
                assert!(
                    reason.starts_with("host capture/encode failed: "),
                    "{reason}"
                );
                assert!(
                    reason.contains("not hardware-encoded after reconfigure"),
                    "{reason}"
                );
            }
            other => panic!("expected hardware-encoded failure, got {other:?}"),
        }

        // Hardware encoder unavailable on creation.
        let mut engine =
            HostSessionEngine::new_synthetic_rtx5070ti(HostConfig::default(), 640, 360)
                .expect("synthetic engine");
        engine.tracks.clear();
        engine.d3d11_device = Some(std::ptr::null_mut());
        let actions = engine.ensure_tracks();
        match actions.as_slice() {
            [
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }),
                SessionOutboundAction::CloseSession,
            ] => {
                assert!(
                    reason.starts_with("host capture/encode failed: "),
                    "{reason}"
                );
                assert!(reason.contains("hardware encoder unavailable"), "{reason}");
            }
            other => panic!("expected hardware failure, got {other:?}"),
        }

        // Initialization failures keep exactly one prefix when delivered to the client.
        let capture = Box::new(SyntheticTestCaptureBackend::new(
            640,
            360,
            "NVIDIA GeForce RTX 5070 Ti",
        ));
        let audio = Box::new(VirtualSilentAudioCapturer::new(
            AudioCaptureConfig::default(),
        ));
        let init_error = HostSessionEngine::new(
            HostConfig::default(),
            capture,
            audio,
            GpuCapabilityProfile::rtx_5070_ti(),
            Some(std::ptr::null_mut()),
        )
        .err()
        .expect("missing encoder device must fail initialization");
        let rendered = init_error.to_string();
        assert!(
            rendered.contains("video track 0 hardware encoder unavailable"),
            "{rendered}"
        );
        assert!(
            !rendered.contains("host capture/encode failed: "),
            "{rendered}"
        );
    }

    #[test]
    fn e10_configure_video_track_h264_420_is_isolated_for_client_without_h264_decoder() {
        use prismadesk_proto::{Chroma420Caps, ChromaFormat, VideoCodec};

        let session_id = 0xE109;
        let mut engine = local_auth_engine("", session_id);
        engine
            .handle_control_message(auth_message("e10-configure-h264", [0; 32]))
            .expect("authenticate synthetic engine");
        let track_id = engine.track_ids()[0];
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: Chroma420Caps {
                        h264: false,
                        hevc: true,
                        av1: false,
                    },
                },
            ))
            .expect("capability update with HEVC 4:2:0 fallback");
        let current = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(current.codec, VideoCodec::Hevc);
        assert_eq!(current.chroma, ChromaFormat::Yuv420);
        assert!(!current.allow_h264_fallback);
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(ConfigurableEncoder {
            config: current.clone(),
            encode_attempts: Arc::clone(&encode_attempts),
            frame_id: 0,
        });
        let track_cfg = prismadesk_proto::VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            bit_depth: current.bit_depth,
            quality_mode: EncodeQualityMode::AdaptiveWan,
            width: current.width,
            height: current.height,
            target_fps: current.target_fps,
            max_bitrate_kbps: current.max_bitrate_kbps,
            intra_refresh: current.intra_refresh,
        };
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("undecodable explicit configuration stays a per-track failure");
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: removed })
                    if *removed == track_id
            )),
            "undecodable track must be removed, got {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
                    | SessionOutboundAction::Control(ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    })
                    | SessionOutboundAction::CloseSession
            )),
            "undecodable configuration must not announce or terminate the session: {actions:?}"
        );
        let health = &engine.tracks[&track_id].health;
        assert!(health.terminal && health.quarantined);
        assert!(
            health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("H.264 4:2:0"))
        );
        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                assert!(detail.contains("H.264 4:2:0"), "missing reason: {detail}");
            }
            other => panic!("expected AllVideoTracksFailed, got {other:?}"),
        }
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            0,
            "an undecodable explicit H.264 4:2:0 track must not encode any frame"
        );
    }

    #[test]
    fn s04_stale_cleanup_does_not_repeat_removal_for_terminal_and_quarantined_tracks() {
        // Terminal stale track.
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: "simulated terminal failure".into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });
        let raw = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps the tick alive");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: 1 }]
        ));
        engine.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        let actions = engine.ensure_tracks();
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
            )),
            "terminal stale track must not be removed twice: {actions:?}"
        );
        assert!(
            !engine.tracks.contains_key(&1),
            "stale terminal track must be dropped from the track table to release its encoder"
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == 2
        )));
        // Only the remaining active track participates in the all-tracks-failed summary.
        let config2 = engine.track_encoder(2).expect("track 2").config().clone();
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(TerminalFailureEncoder {
            config: config2,
            reason: "simulated terminal failure on track 2".into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });
        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(reason)) => {
                assert!(
                    reason.contains("track 2 (display 1)"),
                    "remaining active track must be summarized: {reason}"
                );
                assert!(
                    !reason.contains("track 1"),
                    "dropped stale track must not appear in the summary: {reason}"
                );
            }
            other => panic!("expected AllVideoTracksFailed, got {other:?}"),
        }

        // Budget-quarantined stale track.
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TimedOutEncoder {
            config: config1,
            attempts: Arc::new(AtomicU64::new(0)),
        });
        for tick in 1..=u64::from(MAX_MEDIA_FAILURES) {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("healthy track keeps the tick alive");
            if tick == u64::from(MAX_MEDIA_FAILURES) {
                assert!(
                    raw.frames
                        .iter()
                        .all(|frame| frame.track_id != 2 || frame.frame.is_keyframe),
                    "tick {tick}: isolation must not release a pre-fence predicted frame"
                );
            } else {
                assert!(
                    raw.frames.iter().any(|frame| frame.track_id == 2),
                    "tick {tick}: healthy track must keep emitting frames"
                );
            }
        }
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: 1 }]
        ));
        assert!(
            engine.tracks[&1].health.quarantined && !engine.tracks[&1].health.terminal,
            "track 1 must be budget-quarantined"
        );
        engine.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        let actions = engine.ensure_tracks();
        let actions: Vec<_> = actions
            .into_iter()
            .filter(|action| {
                !matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                        if cfg.track_id == 2
                )
            })
            .collect();
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
            )),
            "quarantined stale track must not be removed twice: {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.track_id == 1
            )),
            "quarantined stale track must not be re-announced: {actions:?}"
        );
        assert!(
            !engine.tracks.contains_key(&1),
            "stale quarantined track must be dropped from the track table to release its encoder"
        );
    }

    #[test]
    fn s04_reenabling_isolated_display_rebuilds_track_and_retries_on_same_resolution() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: "simulated terminal failure".into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });
        let raw = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps the tick alive");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: 1 }]
        ));

        // Display 0 leaves the view: its terminal track is dropped without another removal.
        engine.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        let actions = engine.ensure_tracks();
        assert!(!engine.tracks.contains_key(&1));
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
            )),
            "isolated stale track must not be removed again: {actions:?}"
        );

        // Re-enabling display 0 at the same resolution builds a fresh track and encoder.
        engine.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        let actions = engine.ensure_tracks();
        assert_eq!(engine.track_ids(), vec![2, 3]);
        assert_eq!(engine.tracks[&3].display_id, 0);
        assert!(
            !engine.tracks[&3].health.terminal && !engine.tracks[&3].health.quarantined,
            "rebuilt track must start with a fresh failure budget"
        );
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.track_id == 3 && cfg.target_id == 0
            )),
            "rebuilt track must be announced: {actions:?}"
        );
        let raw = engine
            .capture_and_encode_video_only()
            .expect("rebuilt track retries capture");
        assert!(
            raw.frames.iter().any(|frame| frame.track_id == 3),
            "re-enabled display must stream again on the rebuilt track"
        );

        // The same reset applies to a budget-quarantined track.
        let config3 = engine.track_encoder(3).expect("track 3").config().clone();
        let attempts3 = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&3).expect("track 3").encoder = Box::new(TimedOutEncoder {
            config: config3,
            attempts: Arc::clone(&attempts3),
        });
        for tick in 1..=u64::from(MAX_MEDIA_FAILURES) {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("healthy track keeps the tick alive");
            if tick == u64::from(MAX_MEDIA_FAILURES) {
                assert!(
                    raw.frames
                        .iter()
                        .all(|frame| frame.track_id != 2 || frame.frame.is_keyframe),
                    "tick {tick}: isolation must not release a pre-fence predicted frame"
                );
            } else {
                assert!(
                    raw.frames.iter().any(|frame| frame.track_id == 2),
                    "tick {tick}: healthy track must keep emitting frames"
                );
            }
        }
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: 3 }]
        ));
        assert!(
            engine.tracks[&3].health.quarantined && !engine.tracks[&3].health.terminal,
            "track 3 must be budget-quarantined"
        );
        engine.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        let actions = engine.ensure_tracks();
        assert!(!engine.tracks.contains_key(&3));
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 3 })
            )),
            "quarantined stale track must not be removed again: {actions:?}"
        );
        engine.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        let actions = engine.ensure_tracks();
        assert_eq!(
            engine.track_ids(),
            vec![2, 4],
            "a rebuilt display must get a fresh track ID without reusing the removed track 3"
        );
        assert_eq!(engine.tracks[&4].display_id, 0);
        assert!(
            !engine.tracks[&4].health.quarantined && !engine.tracks[&4].health.terminal,
            "rebuilt track must lose the old quarantine state"
        );
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.track_id == 4 && cfg.target_id == 0
            )),
            "rebuilt track must be announced: {actions:?}"
        );
        let raw = engine
            .capture_and_encode_video_only()
            .expect("rebuilt track retries capture");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 4));
        assert_eq!(
            attempts3.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES)
        );
    }

    #[test]
    fn s04_codec_capability_update_skips_quarantined_track_without_terminating_session() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TimedOutEncoder {
            config: config1.clone(),
            attempts: Arc::new(AtomicU64::new(0)),
        });
        for _ in 0..MAX_MEDIA_FAILURES {
            engine
                .capture_and_encode_video_only()
                .expect("healthy track keeps the tick alive");
        }
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: 1 }]
        ));
        engine.tracks.get_mut(&1).expect("track 1").encoder =
            Box::new(NonTerminalReconfigureFailureEncoder { config: config1 });
        let actions = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: prismadesk_proto::Chroma420Caps {
                        h264: true,
                        hevc: false,
                        av1: false,
                    },
                },
            ))
            .expect("capability update must not fail the session");
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }) | SessionOutboundAction::CloseSession
                    | SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack {
                        track_id: 1
                    })
            )),
            "quarantined track must not terminate or re-notify the session: {actions:?}"
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == 2
        )));
        assert!(
            engine.tracks[&1].health.quarantined && !engine.tracks[&1].health.terminal,
            "quarantined track must stay isolated"
        );
        let raw = engine
            .capture_and_encode_video_only()
            .expect("healthy track continues after capability update");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert!(raw.frames.iter().all(|frame| frame.track_id != 1));
    }

    #[test]
    fn s04_control_configure_video_track_on_quarantined_track_retries_or_stays_isolated() {
        // A successful explicit reconfigure lifts the quarantine and re-announces the track.
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TimedOutEncoder {
            config: config1.clone(),
            attempts: Arc::new(AtomicU64::new(0)),
        });
        for _ in 0..MAX_MEDIA_FAILURES {
            engine
                .capture_and_encode_video_only()
                .expect("healthy track keeps the tick alive");
        }
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: 1 }]
        ));
        assert!(
            engine.tracks[&1].health.quarantined && !engine.tracks[&1].health.terminal,
            "track 1 must be budget-quarantined"
        );
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(ConfigurableEncoder {
            config: config1.clone(),
            encode_attempts: Arc::clone(&encode_attempts),
            frame_id: 0,
        });
        let track_cfg = prismadesk_proto::VideoTrackConfig {
            track_id: 1,
            target_id: engine.tracks[&1].display_id as u64,
            codec: config1.codec,
            chroma: config1.chroma,
            bit_depth: config1.bit_depth,
            quality_mode: config1.quality_mode,
            width: config1.width,
            height: config1.height,
            target_fps: config1.target_fps,
            max_bitrate_kbps: config1.max_bitrate_kbps,
            intra_refresh: config1.intra_refresh,
        };
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg.clone()))
            .expect("explicit reconfigure of a quarantined track must not fail the session");
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.track_id == 1
            )),
            "successful explicit reconfigure must re-announce the track: {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }) | SessionOutboundAction::CloseSession
                    | SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
            )),
            "successful retry must not terminate or remove tracks: {actions:?}"
        );
        let health = &engine.tracks[&1].health;
        assert!(health.consecutive_failures == 0 && health.last_error.is_none());
        assert!(!health.quarantined && !health.terminal);
        let raw = engine
            .capture_and_encode_video_only()
            .expect("recovered track and healthy track keep streaming");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 1));
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 1);

        // A failed explicit reconfigure keeps the track isolated and leaves the session alive.
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TimedOutEncoder {
            config: config1.clone(),
            attempts: Arc::new(AtomicU64::new(0)),
        });
        for _ in 0..MAX_MEDIA_FAILURES {
            engine
                .capture_and_encode_video_only()
                .expect("healthy track keeps the tick alive");
        }
        let _ = engine.take_pending_track_configs();
        let previous_error = engine.tracks[&1].health.last_error.clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder =
            Box::new(NonTerminalReconfigureFailureEncoder {
                config: config1.clone(),
            });
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("failed retry of a quarantined track must not fail the session");
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }) | SessionOutboundAction::CloseSession
                    | SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
            )),
            "failed retry must keep the track isolated without terminating: {actions:?}"
        );
        assert!(
            actions.is_empty(),
            "failed retry must not announce or re-notify the isolated track: {actions:?}"
        );
        let health = &engine.tracks[&1].health;
        assert!(health.quarantined && !health.terminal);
        assert_eq!(health.last_error, previous_error);
        let raw = engine
            .capture_and_encode_video_only()
            .expect("healthy track keeps streaming after failed retry");
        assert!(raw.frames.iter().any(|frame| frame.track_id == 2));
        assert!(raw.frames.iter().all(|frame| frame.track_id != 1));
    }

    #[tokio::test]
    async fn f06_flush_egress_pumping_inbound_backs_off_after_recv_errors() {
        assert!(FLUSH_RECV_ERROR_BACKOFF >= Duration::from_millis(5));
        assert!(FLUSH_RECV_ERROR_BACKOFF <= Duration::from_millis(20));

        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE108, "flush-host", "flush-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        let (control_tx, _retransmit_tx, _media_tx, egress_task) = spawn_test_egress_task(&host);
        // Queue malformed encrypted control datagrams so recv_event() returns errors while pumping.
        let malformed = {
            let header = prismadesk_proto::WireHeader::new(
                prismadesk_proto::ChannelKind::Control,
                prismadesk_proto::WireHeader::FLAG_ENCRYPTED,
                0xE108,
                77,
                0,
            );
            let mut bytes = header.to_bytes().to_vec();
            bytes.extend_from_slice(&[0xA5; 48]);
            bytes
        };
        let host_addr = host.socket().local_addr().expect("host socket addr");
        let host_addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), host_addr.port());
        let raw = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("raw udp socket");
        for _ in 0..4 {
            raw.send_to(&malformed, host_addr)
                .await
                .expect("send malformed datagram");
        }
        let reason = "host capture/encode failed: simulated flush recv error";
        control_tx
            .send(EgressItem::Control(ControlMessage::AuthResult {
                accepted: false,
                reason: reason.into(),
                host_gpu_name: String::new(),
                topology: None,
            }))
            .expect("queue rejection");
        let client_recv = async {
            tokio::time::timeout(Duration::from_secs(2), client.recv_event())
                .await
                .expect("client must receive the rejection despite recv errors")
                .expect("receive rejection")
        };
        let (outcome, event) = tokio::join!(
            flush_egress_pumping_inbound(
                &host,
                &control_tx,
                EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE
            ),
            client_recv
        );
        let outcome = outcome.expect("flush must report an outcome");
        assert!(
            outcome.acknowledged,
            "flush must still wait for the reliable ACK: {outcome:?}"
        );
        assert_eq!(outcome.pending_control, 0);
        assert!(outcome.send_error.is_none());
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted: false,
                reason: received,
                ..
            }) => assert_eq!(received, reason),
            other => panic!("expected rejection, got {other:?}"),
        }
        egress_task.abort();
        let _ = egress_task.await;
    }

    /// Capture backend that scripts the result of every `capture_next_frame` call.
    struct ScriptedCaptureBackend {
        inner: SyntheticTestCaptureBackend,
        result: ScriptedCaptureResult,
        calls: Arc<AtomicU64>,
        deferred_ticks_remaining: u32,
    }

    enum ScriptedCaptureResult {
        PlatformError(String),
        BindFailureWithBackoff { reason: String, deferred_ticks: u32 },
        NoFrame,
        /// Odd calls return a synthetic frame; even calls report an empty poll.
        AlternatingFrameAndNoFrame,
        /// Every call returns a fresh synthetic frame.
        AlwaysFrame,
    }

    impl FrameCaptureBackend for ScriptedCaptureBackend {
        fn enumerate_displays(&self) -> Result<prismadesk_proto::DisplayTopology, CaptureError> {
            self.inner.enumerate_displays()
        }

        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
            match &self.result {
                ScriptedCaptureResult::PlatformError(reason) => {
                    Err(CaptureError::Platform(reason.clone()))
                }
                ScriptedCaptureResult::BindFailureWithBackoff {
                    reason,
                    deferred_ticks,
                } => {
                    if self.deferred_ticks_remaining > 0 {
                        self.deferred_ticks_remaining -= 1;
                        Err(CaptureError::RetryDeferred {
                            reason: format!("bind retry deferred after: {reason}"),
                        })
                    } else {
                        self.deferred_ticks_remaining = *deferred_ticks;
                        Err(CaptureError::Platform(reason.clone()))
                    }
                }
                ScriptedCaptureResult::NoFrame => Ok(None),
                ScriptedCaptureResult::AlwaysFrame => self.inner.capture_next_frame(target, timeout_ms),
                ScriptedCaptureResult::AlternatingFrameAndNoFrame => {
                    if call % 2 == 1 {
                        self.inner.capture_next_frame(target, timeout_ms)
                    } else {
                        Ok(None)
                    }
                }
            }
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            self.inner.reconfigure_target(target)
        }
    }

    fn scripted_single_track_engine(
        result: ScriptedCaptureResult,
    ) -> (HostSessionEngine, u16, Arc<AtomicU64>) {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let calls = Arc::new(AtomicU64::new(0));
        let capture = Box::new(ScriptedCaptureBackend {
            inner: SyntheticTestCaptureBackend::new(640, 360, gpu.adapter_name.clone()),
            result,
            calls: Arc::clone(&calls),
            deferred_ticks_remaining: 0,
        });
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            capture,
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("scripted synthetic engine");
        engine.set_session_id(0xE201);
        engine
            .handle_control_message(auth_message("e10-scripted", [0; 32]))
            .expect("authenticate scripted engine");
        settle_legacy_caps(&mut engine);
        let track_id = engine.track_ids()[0];
        (engine, track_id, calls)
    }

    fn client_caps_v2(
        supports_hevc_444_hw: bool,
        supports_av1_444_hw: bool,
        supports_dual_nv12_shader: bool,
        supports_hdr10: bool,
        h264: bool,
        hevc: bool,
        av1: bool,
    ) -> ClientCodecCaps {
        ClientCodecCaps {
            supports_hevc_444_hw,
            supports_av1_444_hw,
            supports_dual_nv12_shader,
            supports_hdr10,
            max_refresh_hz: 120,
            supports_420: Some(prismadesk_proto::Chroma420Caps { h264, hevc, av1 }),
        }
    }

    fn single_track_engine_with_caps(
        gpu: GpuCapabilityProfile,
        client_caps: ClientCodecCaps,
    ) -> (HostSessionEngine, u16, Arc<AtomicU64>) {
        let capture = Box::new(SyntheticTestCaptureBackend::new(
            640,
            360,
            gpu.adapter_name.clone(),
        ));
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            capture,
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("synthetic single-track engine");
        engine.set_session_id(0xE10F);
        engine
            .handle_control_message(auth_message("e10-client", [0; 32]))
            .expect("authenticate synthetic single-track engine");
        let now = Instant::now();
        engine
            .handle_control_message_at(legacy_caps_message_for(&client_caps), now)
            .expect("apply legacy capabilities before V2");
        let actions = if client_caps.supports_420.is_some() {
            engine
                .handle_control_message_at(
                    client_caps_message(&client_caps),
                    now + Duration::from_millis(1),
                )
                .expect("settle V2 capabilities inside the grace")
        } else {
            engine.poll_client_codec_caps_wait_at(now + CAPS_V2_GRACE)
        };
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        let track_id = engine.track_ids()[0];
        let current = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(ConfigurableEncoder {
            config: current,
            encode_attempts: Arc::clone(&encode_attempts),
            frame_id: 0,
        });
        (engine, track_id, encode_attempts)
    }

    fn explicit_config_for(
        engine: &HostSessionEngine,
        track_id: u16,
        codec: VideoCodec,
        chroma: ChromaFormat,
        bit_depth: ColorBitDepth,
        quality_mode: EncodeQualityMode,
    ) -> VideoTrackConfig {
        let current = engine.track_encoder(track_id).expect("track").config();
        VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec,
            chroma,
            bit_depth,
            quality_mode,
            width: current.width,
            height: current.height,
            target_fps: current.target_fps,
            max_bitrate_kbps: current.max_bitrate_kbps,
            intra_refresh: current.intra_refresh,
        }
    }

    fn assert_explicit_config_rejected(
        mut engine: HostSessionEngine,
        track_id: u16,
        encode_attempts: &Arc<AtomicU64>,
        track_cfg: VideoTrackConfig,
        expected_substrings: &[&str],
    ) {
        let before_epoch = engine.media.current();
        let old_cache = engine.retransmit_cache();
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("explicit configuration rejection must stay a per-track failure");
        assert!(
            matches!(
                actions.as_slice(),
                [SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: removed })]
                    if *removed == track_id
            ),
            "rejected config must only remove the track, got {actions:?}"
        );
        let health = &engine.tracks[&track_id].health;
        assert!(health.terminal && health.quarantined);
        let reason = health
            .last_error
            .as_deref()
            .expect("rejection reason recorded");
        for expected in expected_substrings {
            assert!(
                reason.contains(expected),
                "reason {reason:?} missing {expected:?}"
            );
        }
        assert_eq!(
            engine.media.current(),
            before_epoch + 1,
            "rejected explicit config changes media state and must fence once"
        );
        assert!(!Arc::ptr_eq(&old_cache, &engine.retransmit_cache()));
        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                for expected in expected_substrings {
                    assert!(
                        detail.contains(expected),
                        "terminal detail {detail:?} missing {expected:?}"
                    );
                }
            }
            other => panic!("expected AllVideoTracksFailed for rejected track, got {other:?}"),
        }
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            0,
            "rejected explicit config must not encode any frame"
        );
        assert!(engine.take_pending_track_configs().is_empty());
    }

    #[test]
    fn e10_capture_backend_bind_failure_budget_quarantines_track_with_concrete_reason() {
        let bind_reason =
            "DuplicateOutput(display 0, \\\\.\\DISPLAY1): DXGI_ERROR_NOT_CURRENTLY_AVAILABLE";
        let (mut engine, track_id, calls) =
            scripted_single_track_engine(ScriptedCaptureResult::PlatformError(bind_reason.into()));
        assert_eq!(track_id, 1);
        for tick in 1..MAX_MEDIA_FAILURES {
            let raw = engine
                .capture_and_encode_video_only()
                .unwrap_or_else(|err| panic!("tick {tick} must stay below budget: {err}"));
            assert!(raw.frames.is_empty());
            let health = &engine.tracks[&track_id].health;
            assert_eq!(health.consecutive_failures, tick);
            assert!(!health.quarantined && !health.terminal);
        }
        assert!(engine.take_pending_track_configs().is_empty());
        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                assert!(detail.contains("DuplicateOutput(display 0"), "{detail}");
                assert!(
                    detail.contains("DXGI_ERROR_NOT_CURRENTLY_AVAILABLE"),
                    "{detail}"
                );
            }
            other => panic!("expected AllVideoTracksFailed at budget exhaustion, got {other:?}"),
        }
        let health = &engine.tracks[&track_id].health;
        assert_eq!(health.consecutive_failures, MAX_MEDIA_FAILURES);
        assert!(health.quarantined && !health.terminal);
        assert!(
            health
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("DXGI_ERROR_NOT_CURRENTLY_AVAILABLE"))
        );
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: removed }] if *removed == track_id
        ));
        assert_eq!(calls.load(Ordering::Relaxed), u64::from(MAX_MEDIA_FAILURES));
        assert!(matches!(
            engine.capture_and_encode_video_only(),
            Err(HostError::AllVideoTracksFailed(_))
        ));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES),
            "a quarantined track must not be polled again"
        );
    }

    #[test]
    fn e10_capture_backend_bind_retry_deferrals_do_not_spend_failure_budget() {
        const DEFERRED_TICKS: u32 = 31;
        let bind_reason = "DuplicateOutput(display 0): DXGI_ERROR_NOT_CURRENTLY_AVAILABLE";
        let (mut engine, track_id, calls) =
            scripted_single_track_engine(ScriptedCaptureResult::BindFailureWithBackoff {
                reason: bind_reason.into(),
                deferred_ticks: DEFERRED_TICKS,
            });

        for real_attempt in 1..MAX_MEDIA_FAILURES {
            let raw = engine
                .capture_and_encode_video_only()
                .unwrap_or_else(|err| {
                    panic!("real attempt {real_attempt} must stay below budget: {err}")
                });
            assert!(raw.frames.is_empty());
            let health = &engine.tracks[&track_id].health;
            assert_eq!(health.consecutive_failures, real_attempt);
            assert_eq!(health.failures, u64::from(real_attempt));
            assert_eq!(health.attempts, u64::from(real_attempt));
            assert!(!health.quarantined && !health.terminal);

            for _ in 0..DEFERRED_TICKS {
                let raw = engine
                    .capture_and_encode_video_only()
                    .expect("retry deferral is not another failed bind attempt");
                assert!(raw.frames.is_empty());
                let health = &engine.tracks[&track_id].health;
                assert_eq!(health.consecutive_failures, real_attempt);
                assert_eq!(health.failures, u64::from(real_attempt));
                assert_eq!(health.attempts, u64::from(real_attempt));
                assert!(!health.quarantined && !health.terminal);
            }
        }

        let calls_before_final = u64::from(MAX_MEDIA_FAILURES - 1) * u64::from(DEFERRED_TICKS + 1);
        assert!(calls_before_final > u64::from(MAX_MEDIA_FAILURES));
        assert_eq!(calls.load(Ordering::Relaxed), calls_before_final);
        assert!(engine.take_pending_track_configs().is_empty());
        assert!(!engine.tracks[&track_id].health.quarantined);

        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                assert!(detail.contains("DuplicateOutput(display 0"), "{detail}");
                assert!(
                    detail.contains("DXGI_ERROR_NOT_CURRENTLY_AVAILABLE"),
                    "{detail}"
                );
            }
            other => panic!("the 60th real bind failure must exhaust the budget, got {other:?}"),
        }
        let health = &engine.tracks[&track_id].health;
        assert_eq!(health.consecutive_failures, MAX_MEDIA_FAILURES);
        assert_eq!(health.failures, u64::from(MAX_MEDIA_FAILURES));
        assert!(health.quarantined && !health.terminal);
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: removed }] if *removed == track_id
        ));
        assert_eq!(calls.load(Ordering::Relaxed), calls_before_final + 1);
    }

    #[test]
    fn e10_capture_backend_no_new_frame_does_not_spend_failure_budget() {
        let (mut engine, track_id, calls) =
            scripted_single_track_engine(ScriptedCaptureResult::NoFrame);
        let total = MAX_MEDIA_FAILURES + 10;
        for tick in 1..=total {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("only empty polls never spend the failure budget");
            assert!(raw.frames.is_empty());
            let health = &engine.tracks[&track_id].health;
            assert!(!health.quarantined && !health.terminal);
            assert_eq!(health.consecutive_failures, 0);
            assert_eq!(health.failures, 0);
            assert!(health.last_error.is_none());
            assert_eq!(health.attempts, u64::from(tick));
        }
        assert!(engine.take_pending_track_configs().is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), u64::from(total));
    }

    #[test]
    fn e06_capture_failure_notification_precedes_new_layout_in_control_fifo() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: "simulated terminal failure".into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });

        let media = Arc::clone(&engine.media);
        let old_cache = engine.retransmit_cache();
        let before_epoch = media.current();
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel::<EgressItem>();
        let (epoch, cache, raw, close_session) = engine
            .capture_and_enqueue_video_only(&media, &control_tx)
            .expect("healthy track keeps the tick alive");
        assert!(!close_session);
        assert_eq!(epoch, media.current());
        assert_eq!(epoch, before_epoch + 1, "isolation must fence media once");
        assert!(!Arc::ptr_eq(&cache, &old_cache));
        assert!(raw.frames.iter().all(|frame| frame.track_id != 1));
        assert!(
            raw.frames.iter().all(|frame| frame.frame.is_keyframe),
            "a pre-fence predicted frame must not enter the new epoch"
        );
        let recovery = engine
            .capture_and_encode_video_only()
            .expect("forced survivor recovery frame");
        assert!(
            recovery
                .frames
                .iter()
                .any(|frame| { frame.track_id == 2 && frame.frame.is_keyframe })
        );
        assert!(
            engine.take_pending_track_configs().is_empty(),
            "locked capture wrapper must drain notifications into the control FIFO"
        );

        let mut items = Vec::new();
        while let Ok(item) = control_rx.try_recv() {
            items.push(item);
        }
        assert_eq!(
            items.len(),
            2,
            "a media barrier and the terminal removal are queued"
        );
        assert!(matches!(&items[0], EgressItem::MediaBarrier));
        assert!(matches!(
            &items[1],
            EgressItem::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
        ));

        let apply_control = |engine: &mut HostSessionEngine,
                             control_tx: &tokio::sync::mpsc::UnboundedSender<EgressItem>,
                             msg: ControlMessage| {
            let before = media.current();
            let actions = engine.handle_control_message(msg).expect("control message");
            if before != media.current() {
                control_tx
                    .send(EgressItem::MediaBarrier)
                    .expect("queue media barrier");
            }
            let (retransmit, close_session) = enqueue_control_actions(actions, control_tx);
            assert!(retransmit.is_empty());
            assert!(!close_session);
        };
        apply_control(
            &mut engine,
            &control_tx,
            ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                active_display_ids: vec![1],
            }),
        );
        assert!(engine.tracks.get(&1).is_none());
        assert_eq!(engine.track_ids(), vec![2]);
        apply_control(
            &mut engine,
            &control_tx,
            ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                active_display_ids: vec![0, 1],
            }),
        );
        assert_eq!(engine.track_ids(), vec![2, 3]);
        assert_eq!(engine.tracks[&3].display_id, 0);
        assert!(media.current() > epoch);
        assert!(!Arc::ptr_eq(&old_cache, &engine.retransmit_cache()));

        while let Ok(item) = control_rx.try_recv() {
            items.push(item);
        }
        let mut remove_count = 0usize;
        let mut removed_before_new_announcement = false;
        let mut barrier_before_new_announcement = false;
        let mut saw_barrier = false;
        let mut new_display_zero_tracks = Vec::new();
        for item in &items {
            match item {
                EgressItem::Control(ControlMessage::RemoveVideoTrack { track_id }) => {
                    if *track_id == 1 {
                        remove_count += 1;
                    }
                }
                EgressItem::MediaBarrier => saw_barrier = true,
                EgressItem::Control(ControlMessage::ConfigureVideoTrack(cfg))
                    if cfg.target_id == 0 =>
                {
                    if remove_count > 0 && saw_barrier {
                        removed_before_new_announcement = true;
                        barrier_before_new_announcement = true;
                        new_display_zero_tracks.push(cfg.track_id);
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            remove_count, 1,
            "isolated track must be removed exactly once"
        );
        assert!(
            removed_before_new_announcement,
            "new display 0 track must be announced after the earlier removal"
        );
        assert!(barrier_before_new_announcement);
        assert_eq!(new_display_zero_tracks, vec![3]);
        assert_ne!(
            new_display_zero_tracks[0], 1,
            "removed track ID 1 must not be reused"
        );
    }

    #[test]
    fn logical_frame_grouping_keeps_dual_nv12_substreams_atomic() {
        let frames = (0..2)
            .map(|substream_id| TrackFrame {
                track_id: 7,
                frame: EncodedFrameOutput {
                    substream_id,
                    frame_id: 42,
                    is_keyframe: false,
                    is_intra_refresh: false,
                    host_encode_us: 1,
                    format_tag: 0,
                    capture_pts_us: 100,
                    bitstream: vec![substream_id; 32].into(),
                },
            })
            .collect();
        let shards = packetize_media_tick(&RawMediaTick {
            frames,
            ..RawMediaTick::default()
        })
        .expect("packetize dual-substream logical frame");
        let grouped = group_logical_video_frames(shards);
        assert_eq!(grouped.len(), 1);
        let batch = grouped.get(&(7, 42)).expect("one logical frame");
        assert_eq!(
            batch
                .iter()
                .map(|shard| shard.header.substream_id)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([0, 1])
        );
    }

    #[tokio::test]
    async fn reliable_config_queue_failure_blocks_all_track_media() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE110, "full-config-host", "full-config-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        for track_id in 0..prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            host.send_control(&ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe {
                    track_id: track_id as u16,
                },
            ))
            .await
            .expect("fill reliable control queue");
        }

        let media = Arc::new(MediaGate::default());
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel(1);
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));
        let egress = spawn_egress_task(
            Arc::clone(&host),
            Arc::clone(&media),
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        control_tx
            .send(EgressItem::Control(ControlMessage::ConfigureVideoTrack(
                VideoTrackConfig {
                    track_id: 7,
                    target_id: 0,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    bit_depth: ColorBitDepth::Bit8Sdr,
                    quality_mode: EncodeQualityMode::AdaptiveWan,
                    width: 640,
                    height: 360,
                    target_fps: 60,
                    max_bitrate_kbps: 1_000,
                    intra_refresh: false,
                },
            )))
            .expect("queue blocked track configuration");
        let shards = packetize_media_tick(&RawMediaTick {
            frames: vec![TrackFrame {
                track_id: 7,
                frame: EncodedFrameOutput {
                    substream_id: 0,
                    frame_id: 1,
                    is_keyframe: true,
                    is_intra_refresh: false,
                    host_encode_us: 1,
                    format_tag: 0,
                    capture_pts_us: 1,
                    bitstream: vec![1; 32].into(),
                },
            }],
            ..RawMediaTick::default()
        })
        .expect("packetize blocked track");
        media_queue.push(EgressItem::Shards(0, shards, Instant::now()));

        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut saw_video = false;
        loop {
            match tokio::time::timeout(Duration::from_millis(10), client.recv_event()).await {
                Ok(Ok(InboundMediaEvent::VideoShard { .. })) => saw_video = true,
                Ok(Ok(_)) | Ok(Err(_)) => {}
                Err(_) => break,
            }
        }
        assert!(
            !saw_video,
            "media must not escape after reliable configuration enqueue fails"
        );
        drop(control_tx);
        drop(retransmit_tx);
        let send_error = egress.await.expect("egress task join");
        assert!(
            send_error
                .as_deref()
                .is_some_and(|error| error.contains("reliable control queue full")),
            "the configuration failure must be observed by egress: {send_error:?}"
        );
    }

    #[tokio::test]
    async fn e10_track_isolation_fences_queued_shards_before_remove() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine = dual_display_engine(failing_displays, capture_attempts);
        let media = Arc::clone(&engine.media);
        let (control_tx, control_rx) = tokio::sync::mpsc::unbounded_channel::<EgressItem>();
        let (_retransmit_tx, retransmit_rx) = tokio::sync::mpsc::channel::<EgressItem>(8);
        let media_queue = LatestMediaQueue::new(Arc::clone(&media));

        let (old_epoch, old_cache, initial, close_session) = engine
            .capture_and_enqueue_video_only(&media, &control_tx)
            .expect("initial healthy tick");
        assert!(!close_session);
        let old_shards = packetize_media_tick(&initial)
            .expect("packetize old frame")
            .into_iter()
            .filter(|shard| shard.header.track_id == 1)
            .collect::<Vec<_>>();
        assert!(!old_shards.is_empty());
        let old_track = old_shards[0].header.track_id;
        let old_frame = old_shards[0].header.frame_id;
        let old_shard = old_shards[0].header.shard_index;
        old_cache.lock().record_all(old_shards.clone());
        control_tx
            .send(EgressItem::Control(
                HostSessionEngine::video_track_config_message(
                    old_track,
                    engine.tracks[&old_track].display_id,
                    engine.track_encoder(old_track).expect("old track").config(),
                ),
            ))
            .expect("queue old track reliable configuration");
        media_queue.push(EgressItem::Shards(old_epoch, old_shards, Instant::now()));
        let stale_nack = || {
            ControlMessage::VideoFeedback(VideoFeedback::SelectiveNack {
                track_id: old_track,
                frame_id: old_frame,
                missing_shards: vec![old_shard],
            })
        };
        assert!(matches!(
            engine
                .handle_control_message(stale_nack())
                .expect("old cache is initially live")
                .as_slice(),
            [SessionOutboundAction::RetransmitShard(_)]
        ));

        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: "simulated terminal isolation with queued media".into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });
        let (isolated_epoch, isolated_cache, isolated, close_session) = engine
            .capture_and_enqueue_video_only(&media, &control_tx)
            .expect("healthy track survives isolation");
        assert!(!close_session);
        assert_eq!(isolated_epoch, old_epoch + 1);
        assert!(!Arc::ptr_eq(&old_cache, &isolated_cache));
        assert!(
            isolated.frames.iter().all(|frame| frame.frame.is_keyframe),
            "the isolation tick must not relabel a pre-fence predicted frame"
        );
        let recovery = engine
            .capture_and_encode_video_only()
            .expect("encode forced survivor recovery frame");
        let recovery_frame = recovery
            .frames
            .iter()
            .find(|frame| frame.track_id == 2)
            .expect("surviving track recovery frame");
        assert!(
            recovery_frame.frame.is_keyframe,
            "the first survivor frame after the fence must be independently decodable"
        );
        let fresh_shards = packetize_media_tick(&recovery)
            .expect("packetize healthy survivor keyframe")
            .into_iter()
            .filter(|shard| shard.header.track_id == 2)
            .collect::<Vec<_>>();
        assert!(!fresh_shards.is_empty());
        assert!(fresh_shards.iter().all(|shard| shard.header.is_keyframe()));
        isolated_cache.lock().record_all(fresh_shards.clone());
        control_tx
            .send(EgressItem::Control(
                HostSessionEngine::video_track_config_message(
                    2,
                    engine.tracks[&2].display_id,
                    engine.track_encoder(2).expect("survivor").config(),
                ),
            ))
            .expect("queue survivor reliable configuration");
        media_queue.push(EgressItem::Shards(
            isolated_epoch,
            fresh_shards,
            Instant::now(),
        ));

        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE10F, "isolation-host", "isolation-client");
        host.set_direct_peer(client_addr, prismadesk_proto::TransportTier::LanDirect);
        let egress_task = spawn_egress_task(
            Arc::clone(&host),
            Arc::clone(&media),
            control_rx,
            retransmit_rx,
            Arc::clone(&media_queue),
        );
        let mut client_tracks = std::collections::BTreeSet::from([1_u16, 2_u16]);
        let mut saw_remove = false;
        let mut saw_fresh_survivor = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.recv_event().await.expect("receive host event") {
                    InboundMediaEvent::Control(ControlMessage::ConfigureVideoTrack(_)) => {}
                    InboundMediaEvent::Control(ControlMessage::RemoveVideoTrack {
                        track_id: 1,
                    }) => {
                        saw_remove = true;
                        client_tracks.remove(&1);
                    }
                    InboundMediaEvent::VideoShard { shard_header, .. } => {
                        let track_id = shard_header.track_id;
                        if track_id == 2 {
                            assert!(
                                shard_header.is_keyframe(),
                                "the first post-fence survivor shard must be a keyframe"
                            );
                        }
                        if !client_tracks.contains(&track_id) {
                            client_tracks.insert(track_id);
                        }
                        assert!(
                            !(saw_remove && track_id == 1),
                            "a stale shard recreated the removed client track"
                        );
                        if track_id == 2 {
                            assert!(
                                saw_remove,
                                "Remove must precede the fresh survivor sentinel"
                            );
                            saw_fresh_survivor = true;
                            break;
                        }
                    }
                    other => panic!("unexpected event during isolation egress: {other:?}"),
                }
            }
        })
        .await
        .expect("Remove and the fresh survivor sentinel must arrive");
        assert!(saw_remove && saw_fresh_survivor);
        assert!(
            !client_tracks.contains(&1),
            "the removed track must stay absent after all queued media is drained"
        );
        assert!(
            engine
                .handle_control_message(stale_nack())
                .expect("stale NACK after isolation")
                .is_empty(),
            "the old retransmit cache must be fenced too"
        );
        egress_task.abort();
        let _ = egress_task.await;
    }

    #[tokio::test]
    async fn e06_view_switch_advances_epoch_and_drops_cached_shards() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let media = Arc::clone(&engine.media);
        let old_cache = engine.retransmit_cache();
        let before_epoch = media.current();
        let raw = engine
            .capture_and_encode_video_only()
            .expect("initial tick");
        let shards = packetize_media_tick(&raw).expect("packetize initial tick");
        let target = shards
            .iter()
            .find(|shard| shard.header.track_id == 1)
            .expect("track 1 shard");
        let target_track = target.header.track_id;
        let target_substream = target.header.substream_id;
        let target_frame = target.header.frame_id;
        let target_shard = target.header.shard_index;
        old_cache.lock().record_all(shards.clone());
        let nack = || {
            ControlMessage::VideoFeedback(VideoFeedback::SelectiveNackSubstream {
                track_id: target_track,
                substream_id: target_substream,
                frame_id: target_frame,
                missing_shards: vec![target_shard],
            })
        };
        assert!(matches!(
            engine
                .handle_control_message(nack())
                .expect("initial nack")
                .as_slice(),
            [SessionOutboundAction::RetransmitShard(_)]
        ));

        let actions = engine
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![1],
                },
            ))
            .expect("switch view");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
        )));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == 2 && cfg.target_id == 1
        )));
        assert_eq!(
            media.current(),
            before_epoch + 1,
            "one view switch must advance the media epoch exactly once"
        );
        let new_cache = engine.retransmit_cache();
        assert!(!Arc::ptr_eq(&old_cache, &new_cache));
        let recovery = engine
            .capture_and_encode_video_only()
            .expect("post-switch recovery frame");
        assert!(
            recovery
                .frames
                .iter()
                .any(|frame| { frame.track_id == 2 && frame.frame.is_keyframe })
        );
        assert!(
            engine
                .handle_control_message(nack())
                .expect("stale nack after switch")
                .is_empty()
        );
        // A late FEC job still holding the old cache handle cannot leak old shards.
        old_cache.lock().record_all(shards.clone());
        assert!(
            engine
                .handle_control_message(nack())
                .expect("late old cache nack")
                .is_empty()
        );
        assert!(
            media
                .send_if_current(before_epoch, async { "stale" })
                .await
                .is_none()
        );
        assert_eq!(
            media
                .send_if_current(media.current(), async { "fresh" })
                .await,
            Some("fresh")
        );
    }

    #[test]
    fn e10_late_v2_after_legacy_grace_renegotiates_and_fences_old_media() {
        let mut engine = local_auth_engine("", 0xE10D);
        let legacy_at = Instant::now();
        engine
            .handle_control_message_at(
                auth_message("e10-client", [0; 32]),
                legacy_at - Duration::from_millis(1),
            )
            .expect("authenticate synthetic engine");
        let waiting = engine
            .handle_control_message_at(legacy_caps_message(), legacy_at)
            .expect("legacy capabilities start V2 grace");
        assert!(waiting.is_empty());
        let started = engine.poll_client_codec_caps_wait_at(legacy_at + CAPS_V2_GRACE);
        assert!(started.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(_))
        )));
        let track_id = engine.track_ids()[0];
        let before_cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(before_cfg.codec, VideoCodec::H264);
        let before_epoch = engine.media.current();
        let old_cache = engine.retransmit_cache();
        let raw = engine
            .capture_and_encode_video_only()
            .expect("initial tick");
        let shards = packetize_media_tick(&raw).expect("packetize initial tick");
        let target = shards
            .iter()
            .find(|shard| shard.header.track_id == track_id)
            .expect("track shard");
        let target_track = target.header.track_id;
        let target_frame = target.header.frame_id;
        let target_shard = target.header.shard_index;
        old_cache.lock().record_all(shards.clone());
        let nack = || {
            ControlMessage::VideoFeedback(VideoFeedback::SelectiveNack {
                track_id: target_track,
                frame_id: target_frame,
                missing_shards: vec![target_shard],
            })
        };
        assert!(matches!(
            engine
                .handle_control_message(nack())
                .expect("initial nack")
                .as_slice(),
            [SessionOutboundAction::RetransmitShard(_)]
        ));

        let actions = engine
            .handle_control_message_at(
                ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: true,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: prismadesk_proto::Chroma420Caps {
                        h264: false,
                        hevc: true,
                        av1: false,
                    },
                }),
                legacy_at + CAPS_V2_GRACE + Duration::from_millis(100),
            )
            .expect("late V2 renegotiates after legacy streaming started");
        let after_cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(after_cfg.codec, VideoCodec::Hevc);
        assert_eq!(after_cfg.chroma, ChromaFormat::Yuv444Native);
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg))
                if cfg.track_id == track_id && cfg.codec == VideoCodec::Hevc
        )));
        assert_eq!(
            engine.media.current(),
            before_epoch + 1,
            "codec renegotiation must advance the media epoch exactly once"
        );
        let new_cache = engine.retransmit_cache();
        assert!(!Arc::ptr_eq(&old_cache, &new_cache));
        assert!(
            engine
                .handle_control_message(nack())
                .expect("stale nack after codec change")
                .is_empty()
        );
        old_cache.lock().record_all(shards.clone());
        assert!(
            engine
                .handle_control_message(nack())
                .expect("late old cache nack")
                .is_empty()
        );
        let recovery = engine
            .capture_and_encode_video_only()
            .expect("late V2 recovery frame");
        assert!(
            recovery
                .frames
                .iter()
                .any(|frame| { frame.track_id == track_id && frame.frame.is_keyframe })
        );
    }

    #[test]
    fn e10_track_reconfigure_advances_epoch_and_replaces_retransmit_cache() {
        let mut engine = local_auth_engine("", 0xE10E);
        engine
            .handle_control_message(auth_message("e10-client", [0; 32]))
            .expect("authenticate synthetic engine");
        settle_legacy_caps(&mut engine);
        let track_id = engine.track_ids()[0];
        let current = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let before_epoch = engine.media.current();
        let old_cache = engine.retransmit_cache();
        let raw = engine
            .capture_and_encode_video_only()
            .expect("initial tick");
        let shards = packetize_media_tick(&raw).expect("packetize initial tick");
        let target = shards
            .iter()
            .find(|shard| shard.header.track_id == track_id)
            .expect("track shard");
        let target_track = target.header.track_id;
        let target_frame = target.header.frame_id;
        let target_shard = target.header.shard_index;
        old_cache.lock().record_all(shards.clone());
        let nack = || {
            ControlMessage::VideoFeedback(VideoFeedback::SelectiveNack {
                track_id: target_track,
                frame_id: target_frame,
                missing_shards: vec![target_shard],
            })
        };
        assert!(matches!(
            engine
                .handle_control_message(nack())
                .expect("initial nack")
                .as_slice(),
            [SessionOutboundAction::RetransmitShard(_)]
        ));

        let track_cfg = VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: current.codec,
            chroma: current.chroma,
            bit_depth: current.bit_depth,
            quality_mode: current.quality_mode,
            width: current.width,
            height: current.height,
            target_fps: 60,
            max_bitrate_kbps: current.max_bitrate_kbps,
            intra_refresh: current.intra_refresh,
        };
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("valid explicit reconfigure");
        assert!(
            matches!(
                actions.as_slice(),
                [SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))]
                    if config.track_id == track_id && config.target_fps == 60
            ),
            "the changed target FPS must be announced without removal or rejection: {actions:?}"
        );
        assert_eq!(
            engine
                .track_encoder(track_id)
                .expect("track")
                .config()
                .target_fps,
            60
        );
        assert_eq!(
            engine.media.current(),
            before_epoch + 1,
            "track reconfigure must advance the media epoch exactly once"
        );
        let new_cache = engine.retransmit_cache();
        assert!(!Arc::ptr_eq(&old_cache, &new_cache));
        assert!(
            engine
                .handle_control_message(nack())
                .expect("stale nack after reconfigure")
                .is_empty()
        );
        old_cache.lock().record_all(shards.clone());
        assert!(
            engine
                .handle_control_message(nack())
                .expect("late old cache nack")
                .is_empty()
        );
        let recovery = engine
            .capture_and_encode_video_only()
            .expect("explicit reconfigure recovery frame");
        assert!(
            recovery
                .frames
                .iter()
                .any(|frame| { frame.track_id == track_id && frame.frame.is_keyframe })
        );
    }

    #[test]
    fn e10_explicit_hevc_420_requires_host_capability_bit() {
        let client = client_caps_v2(true, false, true, false, true, true, false);

        // Host GPU without the driver-confirmed HEVC 4:2:0 bit rejects Dual-NV12.
        let mut gpu = GpuCapabilityProfile::rtx_5070_ti();
        gpu.supports_hevc_420 = false;
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(gpu, client.clone());
        let dual = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            dual,
            &["HEVC Dual-NV12", "host GPU does not support HEVC 4:2:0 encoding"],
        );

        // Host GPU without the bit rejects single-stream HEVC 4:2:0 as well.
        let mut gpu = GpuCapabilityProfile::rtx_5070_ti();
        gpu.supports_hevc_420 = false;
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(gpu, client.clone());
        let single_stream = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv420,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            single_stream,
            &["HEVC 4:2:0", "host GPU does not support HEVC 4:2:0 encoding"],
        );

        // With the host bit present, the same explicit HEVC 4:2:0 configuration still succeeds.
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        assert!(gpu.supports_hevc_420);
        let (mut engine, track_id, _encode_attempts) =
            single_track_engine_with_caps(gpu, client);
        let accepted = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv420,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(accepted))
            .expect("explicit HEVC 4:2:0 with host capability must reconfigure");
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { .. })
            )),
            "supported host bit must not isolate the track: {actions:?}"
        );
        assert!(!engine.tracks[&track_id].health.terminal);
        assert!(!engine.tracks[&track_id].health.quarantined);
        let configured = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(configured.codec, VideoCodec::Hevc);
        assert_eq!(configured.chroma, ChromaFormat::Yuv420);
    }

    #[test]
    fn e10_explicit_h264_dual_nv12_is_rejected_without_h264_420_decode_capability() {
        let caps = client_caps_v2(false, false, true, false, false, true, false);
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::H264,
            ChromaFormat::Yuv444DualNv12,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["H.264 Dual-NV12", "H.264 4:2:0"],
        );
    }

    #[test]
    fn e10_explicit_dual_nv12_validates_shader_and_codec_intersection() {
        // Dual-NV12 requires the client reconstruction shader.
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(
            GpuCapabilityProfile::rtx_5070_ti(),
            ClientCodecCaps::default(),
        );
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::H264,
            ChromaFormat::Yuv444DualNv12,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["H.264 Dual-NV12", "dual-NV12 reconstruction shader"],
        );

        // HEVC Dual-NV12 requires declared HEVC 4:2:0 decode even on V2 clients.
        let caps = client_caps_v2(false, false, true, false, true, false, false);
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["HEVC Dual-NV12", "HEVC 4:2:0"],
        );

        // Legacy shader-only clients never advertise HEVC 4:2:0.
        let legacy_dual = ClientCodecCaps {
            supports_dual_nv12_shader: true,
            ..ClientCodecCaps::default()
        };
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), legacy_dual);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444DualNv12,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["HEVC Dual-NV12", "HEVC 4:2:0"],
        );

        // Hosts without AV1 4:2:0 (Ampere) must reject AV1 Dual-NV12 even when the client
        // declares AV1 4:2:0 and the shader.
        let ampere = GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce RTX 3070");
        let caps = client_caps_v2(false, false, true, false, true, true, true);
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(ampere, caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Av1,
            ChromaFormat::Yuv444DualNv12,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["AV1 Dual-NV12", "host GPU", "AV1 4:2:0"],
        );

        // AV1 4:2:0 requires explicit client AV1 4:2:0 decode on V2 clients.
        let caps = client_caps_v2(false, false, false, false, true, true, false);
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Av1,
            ChromaFormat::Yuv420,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["AV1 4:2:0", "client"],
        );
    }

    #[test]
    fn e10_explicit_native_444_hdr_and_dirty_tile_require_capability_intersection() {
        // HEVC native 4:4:4 requires client HEVC 4:4:4 hardware decode.
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(
            GpuCapabilityProfile::rtx_5070_ti(),
            ClientCodecCaps::default(),
        );
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["HEVC native 4:4:4", "client"],
        );

        // 10-bit HDR requires client HDR10 support.
        let caps = client_caps_v2(true, false, false, false, true, true, true);
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit10Hdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["10-bit HDR", "client supports_hdr10=false"],
        );

        // 10-bit HDR requires host 10-bit support.
        let mut gpu = GpuCapabilityProfile::rtx_5070_ti();
        gpu.supports_10bit_hdr = false;
        let caps = client_caps_v2(true, false, false, true, true, true, true);
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(gpu, caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit10Hdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["10-bit HDR", "host supports_10bit_hdr=false"],
        );

        // 10-bit HDR is only valid on native 4:4:4.
        let caps = client_caps_v2(true, true, true, true, true, true, true);
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps.clone());
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Av1,
            ChromaFormat::Yuv420,
            ColorBitDepth::Bit10Hdr,
            EncodeQualityMode::AdaptiveWan,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["10-bit HDR", "requires native 4:4:4"],
        );

        // AV1 native 4:4:4 requires client AV1 4:4:4 hardware decode.
        let caps = client_caps_v2(true, false, true, false, true, true, true);
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Av1,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["AV1 native 4:4:4", "client"],
        );

        // AV1 native 4:4:4 also requires host AV1 4:4:4 encoding support (Ada lacks it).
        let ada = GpuCapabilityProfile::detect_from_adapter_name("NVIDIA GeForce RTX 4090");
        let caps = client_caps_v2(false, true, false, true, true, true, true);
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(ada, caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Av1,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit10Hdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["AV1 native 4:4:4", "host GPU"],
        );

        // HEVC native 4:4:4 requires the host 4:4:4 profile (AMD/AMF lacks it).
        let amd = GpuCapabilityProfile::detect_from_adapter_name("AMD Radeon RX 7900 XTX");
        let caps = client_caps_v2(true, false, false, false, true, true, true);
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(amd, caps.clone());
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["HEVC native 4:4:4", "host GPU"],
        );

        // HEVC HardwareLossless requires the dedicated host lossless profile.
        let mut gpu = GpuCapabilityProfile::rtx_5070_ti();
        gpu.supports_hevc_lossless = false;
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(gpu, caps.clone());
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::HardwareLossless,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["HEVC native 4:4:4", "host GPU"],
        );

        // Hardware lossless requires both the lossless profile and native HEVC 4:4:4 support.
        let mut gpu = GpuCapabilityProfile::rtx_5070_ti();
        gpu.supports_hevc_444 = false;
        assert!(gpu.supports_hevc_lossless);
        let (engine, track_id, encode_attempts) = single_track_engine_with_caps(gpu, caps.clone());
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::HardwareLossless,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["HEVC native 4:4:4", "host GPU"],
        );

        // H.264 has no supported native 4:4:4 encode path.
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps.clone());
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::H264,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["H.264 native 4:4:4"],
        );

        // LosslessDirtyTile is not part of the negotiated capability intersection.
        let (engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Hevc,
            ChromaFormat::LosslessDirtyTile,
            ColorBitDepth::Bit8Sdr,
            EncodeQualityMode::VisualLossless444,
        );
        assert_explicit_config_rejected(
            engine,
            track_id,
            &encode_attempts,
            track_cfg,
            &["LosslessDirtyTile"],
        );
    }

    #[test]
    fn e10_explicit_av1_hdr_downgrade_announces_actual_config_and_fences() {
        let caps = client_caps_v2(true, true, true, true, true, true, true);
        let (mut engine, track_id, encode_attempts) =
            single_track_engine_with_caps(GpuCapabilityProfile::rtx_5070_ti(), caps);
        let track_cfg = explicit_config_for(
            &engine,
            track_id,
            VideoCodec::Av1,
            ChromaFormat::Yuv444Native,
            ColorBitDepth::Bit10Hdr,
            EncodeQualityMode::VisualLossless444,
        );
        let before_epoch = engine.media.current();
        let old_cache = engine.retransmit_cache();
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("valid explicit AV1 native HDR config");
        assert!(
            matches!(
                actions.as_slice(),
                [SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))]
                    if config.track_id == track_id
                        && config.codec == VideoCodec::Av1
                        && config.chroma == ChromaFormat::Yuv444Native
                        && config.bit_depth == ColorBitDepth::Bit8Sdr
            ),
            "the actual degraded configuration must be announced exactly once: {actions:?}"
        );
        let after_cfg = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        assert_eq!(after_cfg.codec, VideoCodec::Av1);
        assert_eq!(after_cfg.chroma, ChromaFormat::Yuv444Native);
        // The encoder path is 8-bit only, so an explicit HDR request is accepted and downgraded.
        assert_eq!(after_cfg.bit_depth, ColorBitDepth::Bit8Sdr);
        assert!(
            after_cfg
                .degradation_reason
                .is_some_and(|reason| reason.contains("HDR10") && reason.contains("8-bit SDR")),
            "an explicit HDR request must report the 8-bit downgrade: {:?}",
            after_cfg.degradation_reason
        );
        assert_eq!(
            engine.media.current(),
            before_epoch + 1,
            "valid track reconfigure must advance the media epoch exactly once"
        );
        assert!(!Arc::ptr_eq(&old_cache, &engine.retransmit_cache()));
        let raw = engine
            .capture_and_encode_video_only()
            .expect("valid reconfigured track encodes");
        let frame = raw
            .frames
            .iter()
            .find(|frame| frame.track_id == track_id)
            .expect("valid configured track emitted a frame");
        assert_eq!(frame.frame.format_tag, (1 << 4) | 0);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 1);
        assert!(engine.take_pending_track_configs().is_empty());
    }

    #[test]
    fn e10_auth_result_advertises_codec_caps_v2_suffix() {
        let mut engine = local_auth_engine("caps-pw", 0xE10A);
        let proof = compute_salted_password_proof_sha256("caps-pw", 0xE10A);
        let actions = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "caps-client".into(),
                password_proof_sha256: proof,
                requested_mode: session_mode(),
            })
            .expect("authenticate with password");
        let host_gpu_name = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: true,
                    host_gpu_name,
                    ..
                }) => Some(host_gpu_name.clone()),
                _ => None,
            })
            .expect("accepted AuthResult");
        let expected =
            prismadesk_proto::with_host_capabilities(&engine.gpu_profile.adapter_name, true);
        assert_eq!(host_gpu_name, expected);
        assert!(prismadesk_proto::host_supports_client_codec_caps_v2(
            &host_gpu_name
        ));
        assert!(prismadesk_proto::host_supports_display_reconciliation(
            &host_gpu_name
        ));
        assert!(
            host_gpu_name.ends_with(prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX),
            "DisplayReconcileV1 must remain the final suffix for existing clients"
        );
    }

    #[test]
    fn recovery_keyframe_request_survives_non_terminal_failure_after_track_isolation() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let priming = engine
            .capture_and_encode_video_only()
            .expect("prime initial tracks before installing the scripted encoder");
        assert!(
            priming
                .frames
                .iter()
                .any(|frame| frame.track_id == 2 && frame.frame.is_keyframe)
        );
        assert!(!engine.tracks[&2].recovery_pending);

        let config1 = engine.track_encoder(1).expect("track 1").config().clone();
        engine.tracks.get_mut(&1).expect("track 1").encoder = Box::new(TerminalFailureEncoder {
            config: config1,
            reason: "simulated terminal isolation for recovery test".into(),
            terminal_on_reconfigure: false,
            encode_attempts: Arc::new(AtomicU64::new(0)),
            reconfigure_attempts: Arc::new(AtomicU64::new(0)),
        });
        let config2 = engine.track_encoder(2).expect("track 2").config().clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config2,
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            )
            .with_last_frame_id(1)
            .with_fail_next_forced(),
        );

        let before_isolation_epoch = engine.media.current();
        let isolation = engine
            .capture_and_encode_video_only()
            .expect("surviving track keeps the isolation tick alive");
        assert_eq!(engine.media.current(), before_isolation_epoch + 1);
        assert!(isolation.frames.iter().all(|frame| frame.track_id != 1));
        assert!(
            isolation.frames.iter().all(|frame| frame.frame.is_keyframe),
            "isolation tick must only retain already-encoded keyframes"
        );
        assert!(engine.tracks[&2].recovery_pending);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 1);
        let forces_after_fence = force_requests.load(Ordering::Relaxed);
        assert!(forces_after_fence >= 1);

        let recovery_epoch = engine.media.current();
        let failed_attempt = engine
            .capture_and_encode_video_only()
            .expect("non-terminal encoder failure is not a session failure");
        assert!(
            failed_attempt.frames.is_empty(),
            "failed force attempt must not emit a frame"
        );
        assert!(
            engine.tracks[&2].recovery_pending,
            "errors keep recovery pending"
        );
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 2);
        assert!(
            force_requests.load(Ordering::Relaxed) > forces_after_fence,
            "each encode attempt must re-request a keyframe"
        );
        assert_eq!(engine.media.current(), recovery_epoch);

        let forces_before_retry = force_requests.load(Ordering::Relaxed);
        let recovered = engine
            .capture_and_encode_video_only()
            .expect("retry emits the recovery keyframe");
        assert_eq!(engine.media.current(), recovery_epoch);
        assert!(
            force_requests.load(Ordering::Relaxed) > forces_before_retry,
            "the retry attempt must request a keyframe again"
        );
        let recovery_frame = recovered
            .frames
            .iter()
            .find(|frame| frame.track_id == 2)
            .expect("surviving track recovery frame");
        assert!(
            recovery_frame.frame.is_keyframe,
            "a predicted frame must not start the new epoch after retry"
        );
        assert!(!engine.tracks[&2].recovery_pending);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 3);

        let predicted = engine
            .capture_and_encode_video_only()
            .expect("post-recovery tick");
        let predicted_frame = predicted
            .frames
            .iter()
            .find(|frame| frame.track_id == 2)
            .expect("post-recovery frame");
        assert!(
            !predicted_frame.frame.is_keyframe,
            "predicted frames resume only after recovery completes"
        );
    }

    #[test]
    fn recovery_keyframe_request_survives_non_terminal_failure_after_view_switch() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let initial = engine
            .capture_and_encode_video_only()
            .expect("prime track 2 before the view switch");
        assert!(
            initial
                .frames
                .iter()
                .any(|frame| frame.track_id == 2 && frame.frame.is_keyframe)
        );
        assert!(!engine.tracks[&2].recovery_pending);
        let config2 = engine.track_encoder(2).expect("track 2").config().clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config2,
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            )
            .with_last_frame_id(1)
            .with_fail_next_forced(),
        );

        let old_cache = engine.retransmit_cache();
        let before_switch_epoch = engine.media.current();
        let actions = engine
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![1],
                },
            ))
            .expect("switch view");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::RemoveVideoTrack { track_id: 1 })
        )));
        assert_eq!(engine.track_ids(), vec![2]);
        assert_eq!(engine.media.current(), before_switch_epoch + 1);
        assert!(!Arc::ptr_eq(&old_cache, &engine.retransmit_cache()));
        assert!(engine.tracks[&2].recovery_pending);
        let forces_after_fence = force_requests.load(Ordering::Relaxed);
        assert!(forces_after_fence >= 1);

        let recovery_epoch = engine.media.current();
        let failed_attempt = engine
            .capture_and_encode_video_only()
            .expect("non-terminal failure after switch");
        assert!(failed_attempt.frames.is_empty());
        assert!(engine.tracks[&2].recovery_pending);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 1);
        assert!(
            force_requests.load(Ordering::Relaxed) > forces_after_fence,
            "the first post-switch attempt must re-request a keyframe"
        );
        assert_eq!(engine.media.current(), recovery_epoch);

        let forces_before_retry = force_requests.load(Ordering::Relaxed);
        let recovered = engine
            .capture_and_encode_video_only()
            .expect("retry after switch");
        assert_eq!(engine.media.current(), recovery_epoch);
        assert!(
            force_requests.load(Ordering::Relaxed) > forces_before_retry,
            "the retry attempt must request a keyframe again"
        );
        let recovery_frame = recovered
            .frames
            .iter()
            .find(|frame| frame.track_id == 2)
            .expect("surviving track recovery frame");
        assert!(
            recovery_frame.frame.is_keyframe,
            "a predicted frame must not be emitted as the new epoch start"
        );
        assert!(!engine.tracks[&2].recovery_pending);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn recovery_discards_predicted_output_until_a_keyframe_arrives() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        engine
            .capture_and_encode_video_only()
            .expect("prime track 2 before the view switch");
        assert!(!engine.tracks[&2].recovery_pending);
        let config2 = engine.track_encoder(2).expect("track 2").config().clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config2,
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            )
            .with_last_frame_id(1)
            .with_ignore_next_forced(),
        );
        engine
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![1],
                },
            ))
            .expect("switch view");
        assert!(engine.tracks[&2].recovery_pending);
        let recovery_epoch = engine.media.current();

        let predicted_attempt = engine
            .capture_and_encode_video_only()
            .expect("predicted output during recovery is discarded, not fatal");
        assert!(
            predicted_attempt.frames.is_empty(),
            "a predicted frame must not escape as the new epoch start"
        );
        assert!(
            engine.tracks[&2].recovery_pending,
            "a non-keyframe batch must keep recovery pending"
        );
        assert_eq!(engine.media.current(), recovery_epoch);

        let recovered = engine
            .capture_and_encode_video_only()
            .expect("next forced attempt produces the keyframe");
        let recovery_frame = recovered
            .frames
            .iter()
            .find(|frame| frame.track_id == 2)
            .expect("recovery frame");
        assert!(recovery_frame.frame.is_keyframe);
        assert!(!engine.tracks[&2].recovery_pending);
        assert_eq!(engine.media.current(), recovery_epoch);
    }

    #[test]
    fn recovery_requires_both_dual_nv12_substreams_to_be_keyframes() {
        let failing_displays = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let capture_attempts = Arc::new(Mutex::new(BTreeMap::new()));
        let mut engine =
            dual_display_engine(Arc::clone(&failing_displays), Arc::clone(&capture_attempts));
        let priming = engine
            .capture_and_encode_video_only()
            .expect("prime track 2 before the view switch");
        assert!(
            priming
                .frames
                .iter()
                .any(|frame| frame.track_id == 2 && frame.frame.is_keyframe)
        );
        assert!(!engine.tracks[&2].recovery_pending);
        let mut config2 = engine.track_encoder(2).expect("track 2").config().clone();
        config2.chroma = ChromaFormat::Yuv444DualNv12;
        config2.dual_nv12_mode = true;
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&2).expect("track 2").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config2,
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            )
            .with_last_frame_id(1)
            .with_partial_dual_keyframe_once(),
        );

        engine
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![1],
                },
            ))
            .expect("switch view");
        assert!(engine.tracks[&2].recovery_pending);

        let partial_attempt = engine
            .capture_and_encode_video_only()
            .expect("partial dual-NV12 keyframe batch is discarded, not fatal");
        assert!(
            partial_attempt.frames.is_empty(),
            "a partially keyed dual-NV12 batch must not be emitted as the new epoch start"
        );
        assert!(
            engine.tracks[&2].recovery_pending,
            "both Dual-NV12 substreams must be keyframes before recovery clears"
        );

        let recovered = engine
            .capture_and_encode_video_only()
            .expect("next forced attempt keys both substreams");
        let track_frames = recovered
            .frames
            .iter()
            .filter(|frame| frame.track_id == 2)
            .collect::<Vec<_>>();
        assert_eq!(track_frames.len(), 2);
        assert!(track_frames.iter().all(|frame| frame.frame.is_keyframe));
        assert!(
            track_frames
                .iter()
                .any(|frame| frame.frame.substream_id == 0)
        );
        assert!(
            track_frames
                .iter()
                .any(|frame| frame.frame.substream_id == 1)
        );
        assert!(!engine.tracks[&2].recovery_pending);
    }

    #[test]
    fn recovery_incomplete_keyframe_outputs_are_bounded_per_mode() {
        for mode in [
            StuckRecoveryMode::Empty,
            StuckRecoveryMode::Predicted,
            StuckRecoveryMode::SingleSubstream,
        ] {
            let (mut engine, track_id, capture_calls) =
                scripted_single_track_engine(ScriptedCaptureResult::AlwaysFrame);
            let mut config = engine
                .track_encoder(track_id)
                .expect("track")
                .config()
                .clone();
            if matches!(mode, StuckRecoveryMode::SingleSubstream) {
                config.chroma = ChromaFormat::Yuv444DualNv12;
                config.dual_nv12_mode = true;
            }
            let force_requests = Arc::new(AtomicU64::new(0));
            let encode_attempts = Arc::new(AtomicU64::new(0));
            engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(
                ScriptedRecoveryEncoder::new(
                    config,
                    Arc::clone(&force_requests),
                    Arc::clone(&encode_attempts),
                )
                .with_last_frame_id(1)
                .with_stuck_recovery(mode),
            );
            let epoch_before_request = engine.media.current();
            engine
                .handle_control_message(ControlMessage::VideoFeedback(
                    VideoFeedback::RequestKeyframe { track_id },
                ))
                .expect("request keyframe");
            assert!(engine.tracks[&track_id].recovery_pending);
            assert!(engine.tracks[&track_id].keyframe_requested);

            for tick in 1..MAX_INCOMPLETE_RECOVERY_ATTEMPTS {
                let raw = engine
                    .capture_and_encode_video_only()
                    .unwrap_or_else(|err| {
                        panic!("tick {tick}: incomplete recovery output must stay non-fatal below the bound: {err}")
                    });
                assert!(
                    raw.frames.is_empty(),
                    "tick {tick}: incomplete recovery output must not escape"
                );
                let track = &engine.tracks[&track_id];
                assert!(
                    track.recovery_pending && track.keyframe_requested,
                    "tick {tick}: recovery must stay pending"
                );
                assert_eq!(track.incomplete_recovery_attempts, tick);
                assert_eq!(track.health.failures, 0);
                assert_eq!(track.health.consecutive_failures, 0);
                assert!(track.health.last_error.is_none());
                assert_eq!(track.health.attempts, u64::from(tick));
                assert!(!track.health.quarantined && !track.health.terminal);
                assert_eq!(encode_attempts.load(Ordering::Relaxed), u64::from(tick));
                assert_eq!(capture_calls.load(Ordering::Relaxed), u64::from(tick));
                assert_eq!(engine.media.current(), epoch_before_request);
                assert!(force_requests.load(Ordering::Relaxed) >= u64::from(tick));
            }
            assert!(engine.take_pending_track_configs().is_empty());

            let terminal = match engine.capture_and_encode_video_only() {
                Ok(_) => panic!("the bounded recovery attempt must terminate the track"),
                Err(err) => err,
            };
            let HostError::AllVideoTracksFailed(detail) = terminal else {
                panic!("expected AllVideoTracksFailed, got {terminal:?}");
            };
            assert!(
                detail.contains(
                    "forced keyframe recovery produced incomplete or empty output 8 consecutive times while awaiting fence recovery"
                ),
                "terminal detail must name the recovery bound: {detail}"
            );
            let track = &engine.tracks[&track_id];
            assert!(track.health.terminal && track.health.quarantined);
            assert_eq!(track.health.failures, 1);
            assert_eq!(
                track.health.attempts,
                u64::from(MAX_INCOMPLETE_RECOVERY_ATTEMPTS)
            );
            assert_eq!(
                encode_attempts.load(Ordering::Relaxed),
                u64::from(MAX_INCOMPLETE_RECOVERY_ATTEMPTS)
            );
            assert_eq!(
                capture_calls.load(Ordering::Relaxed),
                u64::from(MAX_INCOMPLETE_RECOVERY_ATTEMPTS)
            );
            let pending = engine.take_pending_track_configs();
            assert!(
                pending
                    .iter()
                    .any(|message| matches!(message, ControlMessage::RemoveVideoTrack { track_id: removed } if *removed == track_id)),
                "terminal recovery must announce RemoveVideoTrack: {pending:?}"
            );

            let repeated = match engine.capture_and_encode_video_only() {
                Ok(_) => panic!("a terminal track must fail closed on later ticks"),
                Err(err) => err,
            };
            assert!(matches!(repeated, HostError::AllVideoTracksFailed(_)));
            assert_eq!(
                encode_attempts.load(Ordering::Relaxed),
                u64::from(MAX_INCOMPLETE_RECOVERY_ATTEMPTS)
            );
            assert_eq!(
                capture_calls.load(Ordering::Relaxed),
                u64::from(MAX_INCOMPLETE_RECOVERY_ATTEMPTS)
            );
            assert!(engine.take_pending_track_configs().is_empty());
        }
    }

    /// Capture backend that enters one empty poll while the test drives a competing lock waiter.
    struct EmptyFrameContentionCapture {
        topology: DisplayTopology,
        entered: Option<std::sync::mpsc::Sender<()>>,
        proceed: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl FrameCaptureBackend for EmptyFrameContentionCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.topology.clone())
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
                if let Some(proceed) = self.proceed.take() {
                    let _ = proceed.recv_timeout(Duration::from_secs(2));
                }
            }
            Ok(None)
        }

        fn reconfigure_target(&mut self, _target: CaptureTarget) -> Result<(), CaptureError> {
            Ok(())
        }
    }

    /// Copy-once synthetic backend whose later polls are empty and whose last image replays.
    struct StaticAfterFirstFrameCapture {
        inner: SyntheticTestCaptureBackend,
        has_frame: bool,
        last_frame_lookups: Arc<AtomicU64>,
    }

    impl FrameCaptureBackend for StaticAfterFirstFrameCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            self.inner.enumerate_displays()
        }

        fn capture_next_frame(
            &mut self,
            target: CaptureTarget,
            timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            if self.has_frame {
                return Ok(None);
            }
            let frame = self.inner.capture_next_frame(target, timeout_ms)?;
            if frame.is_some() {
                self.has_frame = true;
            }
            Ok(frame)
        }

        fn last_captured_frame(&self, target: CaptureTarget) -> Option<CapturedFrame> {
            self.last_frame_lookups.fetch_add(1, Ordering::Relaxed);
            self.inner.last_captured_frame(target)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            self.inner.reconfigure_target(target)
        }
    }

    #[tokio::test]
    async fn e06_empty_poll_does_not_wait_for_enumeration_that_takes_capture() {
        let topology = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (proceed_tx, proceed_rx) = std::sync::mpsc::channel();
        let capture = EmptyFrameContentionCapture {
            topology,
            entered: Some(entered_tx),
            proceed: Some(proceed_rx),
        };
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(capture),
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("engine with controlled empty capture");
        authenticate_passwordless_engine(&mut engine, 0xE061, vec![0]);
        let capture_handle = engine.capture_handle();
        let engine = Arc::new(Mutex::new(engine));

        let media_engine = Arc::clone(&engine);
        let media_task = tokio::task::spawn_blocking(move || {
            let mut guard = media_engine.lock();
            guard.capture_and_encode_video_only()
        });
        tokio::task::spawn_blocking(move || entered_rx.recv_timeout(Duration::from_secs(2)))
            .await
            .expect("entered wait join")
            .expect("capture call entered");

        let (helper_started_tx, helper_started_rx) = std::sync::mpsc::channel();
        let (helper_acquired_tx, helper_acquired_rx) = std::sync::mpsc::channel();
        let (helper_release_tx, helper_release_rx) = std::sync::mpsc::channel::<()>();
        let helper_capture = Arc::clone(&capture_handle);
        let helper = std::thread::spawn(move || {
            let _ = helper_started_tx.send(());
            let guard = helper_capture.lock();
            let _ = helper_acquired_tx.send(());
            let _ = helper_release_rx.recv();
            drop(guard);
        });
        helper_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("helper started");
        // Let the competing waiter queue on the capture mutex while capture_next_frame still
        // holds it, so only a second media-side lock acquisition could block the media thread.
        std::thread::sleep(Duration::from_millis(20));
        proceed_tx.send(()).expect("finish empty capture call");

        let raw = tokio::time::timeout(Duration::from_millis(500), media_task)
            .await
            .expect("empty poll must reuse its single capture guard instead of re-locking")
            .expect("media task join")
            .expect("media tick");
        assert!(raw.frames.is_empty());
        assert!(
            engine.try_lock().is_some(),
            "engine lock must be released after the empty poll"
        );
        helper_acquired_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("competing waiter acquires capture only after the media tick");
        helper_release_tx.send(()).expect("release helper");
        helper.join().expect("helper join");
    }

    #[tokio::test]
    async fn e06_idd_command_defers_without_blocking_while_enumeration_holds_capture() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 360)],
            privacy_blank_screen: false,
        };
        let (mut engine, os_topology) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE062, vec![0]);
        // Route IDD commands through the real-capture validation branch with a test-only null
        // device pointer; the deferred command must never touch it.
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let engine = Arc::new(Mutex::new(engine));

        let held_capture = capture_handle.lock();
        let control_engine = Arc::clone(&engine);
        let control_task = tokio::task::spawn_blocking(move || {
            let mut guard = control_engine.lock();
            guard.handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: false,
                },
            ))
        });
        let actions = tokio::time::timeout(Duration::from_millis(250), control_task)
            .await
            .expect("IDD command must not wait for the capture lock while the engine is locked")
            .expect("control task join")
            .expect("deferred IDD command returns Ok");
        assert!(actions.is_empty());
        {
            let mut guard = engine.lock();
            assert_eq!(guard.deferred_control.len(), 1);
            assert!(
                guard
                    .retry_deferred_idd_command()
                    .expect("busy retry returns Ok")
                    .is_empty(),
                "retrying while capture is still busy must re-defer"
            );
            assert_eq!(
                guard.deferred_control.len(),
                1,
                "a deferred command must keep its FIFO position"
            );
        }
        assert!(
            engine.try_lock().is_some(),
            "control must release the engine lock while capture stays busy"
        );

        let media_engine = Arc::clone(&engine);
        let media_task = tokio::task::spawn_blocking(move || {
            let mut guard = media_engine.lock();
            guard.capture_and_encode_video_only()
        });
        let raw = tokio::time::timeout(Duration::from_millis(250), media_task)
            .await
            .expect("media thread must not block while enumeration owns capture")
            .expect("media task join")
            .expect("media tick");
        assert!(raw.frames.is_empty());
        drop(held_capture);

        {
            let mut guard = engine.lock();
            // Leave the test-only real-capture branch so retry cannot try to create an encoder
            // from the null D3D device.
            guard.d3d11_device = None;
            let actions = guard
                .retry_deferred_idd_command()
                .expect("deferred IDD command executes once capture is free");
            assert!(guard.deferred_control.is_empty());
            assert!(guard.virtual_display.find_display(100).is_some());
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                    if topology
                        .displays
                        .iter()
                        .any(|display| display.display_id == 100)
            )));
        }
        let _ = os_topology;
    }

    #[test]
    fn recovery_config_change_encodes_last_frame_after_static_empty_polls() {
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let lookups = Arc::new(AtomicU64::new(0));
        let capture = StaticAfterFirstFrameCapture {
            inner: SyntheticTestCaptureBackend::new(640, 360, gpu.adapter_name.clone()),
            has_frame: false,
            last_frame_lookups: Arc::clone(&lookups),
        };
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(capture),
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("static-after-first-frame engine");
        authenticate_passwordless_engine(&mut engine, 0xE063, vec![0]);
        let track_id = engine.track_ids()[0];
        let config = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config.clone(),
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            ),
        );

        let first = engine
            .capture_and_encode_video_only()
            .expect("first captured frame");
        let first_frame = first
            .frames
            .iter()
            .find(|frame| frame.track_id == track_id)
            .expect("first track frame");
        assert!(first_frame.frame.is_keyframe);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 1);
        assert!(!engine.tracks[&track_id].recovery_pending);
        assert!(!engine.tracks[&track_id].keyframe_requested);
        assert_eq!(lookups.load(Ordering::Relaxed), 0);

        // No pending request: an empty poll neither reads the last image nor encodes.
        let idle = engine
            .capture_and_encode_video_only()
            .expect("idle empty poll");
        assert!(idle.frames.is_empty());
        assert_eq!(encode_attempts.load(Ordering::Relaxed), 1);
        assert_eq!(lookups.load(Ordering::Relaxed), 0);

        // A real configuration change fences the track while every poll now returns Ok(None).
        let track_cfg = VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: config.codec,
            chroma: config.chroma,
            bit_depth: config.bit_depth,
            quality_mode: config.quality_mode,
            width: config.width,
            height: config.height,
            target_fps: 60,
            max_bitrate_kbps: config.max_bitrate_kbps,
            intra_refresh: config.intra_refresh,
        };
        let actions = engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("valid explicit reconfigure");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                if config.track_id == track_id
        )));
        assert!(engine.tracks[&track_id].recovery_pending);
        assert!(!engine.tracks[&track_id].keyframe_requested);
        let epoch_after_reconfigure = engine.media.current();
        let encoded_before = encode_attempts.load(Ordering::Relaxed);
        let forces_before = force_requests.load(Ordering::Relaxed);

        let recovered = engine
            .capture_and_encode_video_only()
            .expect("static recovery tick");
        let recovered_frame = recovered
            .frames
            .iter()
            .find(|frame| frame.track_id == track_id)
            .expect("forced keyframe from the last captured frame");
        assert!(
            recovered_frame.frame.is_keyframe,
            "static recovery must emit a real keyframe, not a predicted frame"
        );
        assert!(recovered_frame.frame.frame_id > 1);
        assert!(recovered_frame.frame.capture_pts_us > 0);
        assert_eq!(encode_attempts.load(Ordering::Relaxed), encoded_before + 1);
        assert!(force_requests.load(Ordering::Relaxed) > forces_before);
        assert_eq!(lookups.load(Ordering::Relaxed), 1);
        assert!(!engine.tracks[&track_id].recovery_pending);
        assert!(!engine.tracks[&track_id].keyframe_requested);
        assert_eq!(engine.media.current(), epoch_after_reconfigure);

        let idle_after = engine
            .capture_and_encode_video_only()
            .expect("idle poll after recovery");
        assert!(idle_after.frames.is_empty());
        assert_eq!(encode_attempts.load(Ordering::Relaxed), encoded_before + 1);
        assert_eq!(lookups.load(Ordering::Relaxed), 1);

        // Explicit RequestKeyframe is also answered from the last captured image.
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id },
            ))
            .expect("request keyframe");
        assert!(engine.tracks[&track_id].recovery_pending);
        assert!(engine.tracks[&track_id].keyframe_requested);
        let forced = engine
            .capture_and_encode_video_only()
            .expect("explicit request recovery tick");
        let forced_frame = forced
            .frames
            .iter()
            .find(|frame| frame.track_id == track_id)
            .expect("explicitly requested keyframe");
        assert!(forced_frame.frame.is_keyframe);
        assert_eq!(lookups.load(Ordering::Relaxed), 2);
        assert!(!engine.tracks[&track_id].recovery_pending);
        assert!(!engine.tracks[&track_id].keyframe_requested);
    }

    #[test]
    fn recovery_request_without_any_captured_image_stays_pending_without_failure() {
        let (mut engine, track_id, calls) =
            scripted_single_track_engine(ScriptedCaptureResult::NoFrame);
        let config = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config,
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            ),
        );
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id },
            ))
            .expect("request keyframe");
        assert!(engine.tracks[&track_id].recovery_pending);
        assert!(engine.tracks[&track_id].keyframe_requested);
        let forces_after_request = force_requests.load(Ordering::Relaxed);
        for tick in 1..=5_u64 {
            let raw = engine
                .capture_and_encode_video_only()
                .expect("missing last image is not an error");
            assert!(
                raw.frames.is_empty(),
                "tick {tick}: no frame may be fabricated without an image"
            );
            let track = &engine.tracks[&track_id];
            assert!(
                track.recovery_pending && track.keyframe_requested,
                "tick {tick}: the keyframe request must stay pending"
            );
            assert_eq!(track.health.consecutive_failures, 0);
            assert_eq!(track.health.failures, 0);
            assert!(track.health.last_error.is_none());
            assert_eq!(track.health.attempts, tick);
            assert_eq!(
                encode_attempts.load(Ordering::Relaxed),
                0,
                "tick {tick}: no encoder call without an image"
            );
        }
        assert_eq!(
            force_requests.load(Ordering::Relaxed),
            forces_after_request,
            "no repeated force call without an encode attempt"
        );
        assert!(engine.take_pending_track_configs().is_empty());
        assert_eq!(calls.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn e06_reconcile_preserves_preexisting_non_session_virtual_output() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 480),
                hotplug_virtual_descriptor(5, 640, 0, 640, 480),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE064, vec![0, 5]);
        assert!(engine.tracks.values().any(|track| track.display_id == 5));

        let actions = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id: 77,
                    displays: vec![prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: true,
                    }],
                    restore_on_disconnect: true,
                },
            ))
            .expect("reconcile client displays");
        let report = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("mapping report");
        assert_eq!(report.request_id, 77);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.entries[0]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(0),
            "status {:?}, detail {}",
            report.entries[0].status,
            report.entries[0].detail
        );
        assert!(!report.entries.iter().any(|entry| {
            entry
                .applied
                .as_ref()
                .is_some_and(|display| display.display_id == 5)
        }));
        assert!(
            !engine.excluded_display_ids.contains(&5),
            "a pre-existing IDD output must not be tombstoned by a mapping request"
        );
        assert!(engine.owned_virtual_display_ids.is_empty());
        assert!(engine.virtual_display.find_display(5).is_some());
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology.clone()),
                _ => None,
            })
            .expect("topology changed");
        assert!(
            topology
                .displays
                .iter()
                .any(|display| display.display_id == 5)
        );
    }

    #[test]
    fn e06_owned_removed_idd_ghost_is_filtered_and_legal_recreation_is_allowed() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE065, Vec::new());
        let create_command = || {
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
        };

        let actions = engine
            .handle_control_message(create_command())
            .expect("create owned monitor");
        let created_id = engine
            .virtual_display
            .topology()
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .expect("created virtual output")
            .display_id;
        assert_eq!(created_id, 100);
        assert!(engine.owned_virtual_display_ids.contains(&100));
        assert!(!engine.excluded_display_ids.contains(&100));
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .any(|display| display.display_id == 100)
        )));
        assert!(engine.tracks.values().any(|track| track.display_id == 100));

        let removed = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
            ))
            .expect("remove owned monitor");
        assert!(engine.excluded_display_ids.contains(&100));
        assert!(engine.virtual_display.find_display(100).is_none());
        assert!(!engine.tracks.values().any(|track| track.display_id == 100));
        assert!(removed.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));

        // Simulate the OS still enumerating the removed owned output as a ghost while a complete
        // reconcile maps client displays onto the current host topology.
        let mut ghost_topology = engine.virtual_display.topology().clone();
        ghost_topology
            .displays
            .push(hotplug_virtual_descriptor(100, 640, 0, 1280, 720));
        engine.virtual_display.commit_display_topology(ghost_topology);
        assert!(engine.virtual_display.find_display(100).is_some());

        let actions = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id: 88,
                    displays: vec![
                        prismadesk_proto::ClientMonitorSpec {
                            display_index: 0,
                            desktop_x: 0,
                            desktop_y: 0,
                            width: 640,
                            height: 480,
                            refresh_hz: 120,
                            dpi_scale_percent: 150,
                            is_primary: true,
                        },
                        prismadesk_proto::ClientMonitorSpec {
                            display_index: 1,
                            desktop_x: 640,
                            desktop_y: 0,
                            width: 1280,
                            height: 720,
                            refresh_hz: 120,
                            dpi_scale_percent: 150,
                            is_primary: false,
                        },
                    ],
                    restore_on_disconnect: true,
                },
            ))
            .expect("reconcile with ghost output present");
        let report = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("mapping report");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[0]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(0)
        );
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(
            report.entries[1]
                .detail
                .contains("excluded removed host output"),
            "ghost entry must be marked failed: {}",
            report.entries[1].detail
        );
        assert!(!report.entries.iter().any(|entry| {
            entry
                .applied
                .as_ref()
                .is_some_and(|display| display.display_id == 100)
        }));
        assert_eq!(engine.mapped_display_ids, Some(vec![0]));
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology.clone()),
                _ => None,
            })
            .expect("topology changed");
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        assert!(!engine.tracks.values().any(|track| track.display_id == 100));

        // A legal recreation gets a fresh controller ID that is not tombstoned, while the old
        // ghost ID stays filtered.
        let actions = engine
            .handle_control_message(create_command())
            .expect("recreate monitor");
        let recreated_id = engine
            .virtual_display
            .topology()
            .displays
            .iter()
            .find(|display| display.is_virtual_idd && display.display_id != 100)
            .expect("recreated virtual output")
            .display_id;
        assert_eq!(recreated_id, 101);
        assert!(engine.owned_virtual_display_ids.contains(&101));
        assert!(!engine.excluded_display_ids.contains(&101));
        assert!(engine.excluded_display_ids.contains(&100));
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology.clone()),
                _ => None,
            })
            .expect("recreation topology");
        assert!(
            topology
                .displays
                .iter()
                .any(|display| display.display_id == 101)
        );
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        engine
            .handle_control_message(ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            }))
            .expect("clear mapping selection");
        assert!(engine.tracks.values().any(|track| track.display_id == 101));
        assert!(!engine.tracks.values().any(|track| track.display_id == 100));
    }

    #[test]
    fn auth_result_filters_tombstoned_ghost_outputs_after_reauthentication() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06A, vec![0]);
        engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: false,
                },
            ))
            .expect("create owned monitor");
        engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
            ))
            .expect("remove owned monitor");
        assert!(engine.excluded_display_ids.contains(&100));
        let mut ghost_topology = engine.virtual_display.topology().clone();
        ghost_topology
            .displays
            .push(hotplug_virtual_descriptor(100, 640, 0, 1280, 720));
        engine.virtual_display.commit_display_topology(ghost_topology);
        assert!(
            engine.virtual_display.find_display(100).is_some(),
            "the ghost output must still be present in the controller topology before filtering"
        );

        engine.set_session_id(0xE06B);
        let actions = engine
            .handle_control_message(auth_message("auth-filter-ghost", [0; 32]))
            .expect("reauthenticate");
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: true,
                    topology: Some(topology),
                    ..
                }) => Some(topology),
                _ => None,
            })
            .expect("accepted AuthResult topology");
        assert!(topology.displays.iter().any(|d| d.display_id == 0));
        assert!(
            topology.displays.iter().all(|d| d.display_id != 100),
            "AuthResult.topology must filter tombstoned outputs: {topology:?}"
        );
    }

    #[test]
    fn e06_seamless_sandbox_idd_joins_ownership_tombstones_and_filters_replayed_ghost() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06C, vec![0]);
        let launch_actions = engine
            .handle_control_message(ControlMessage::SeamlessCommand(
                SeamlessClientCommand::LaunchApp {
                    app_id: "sandbox-ownership-test".into(),
                    override_path: Some("C:/prismadesk-nonexistent/missing-app.exe".into()),
                    args: Vec::new(),
                    initial_viewport: None,
                    use_virtual_display_sandbox: true,
                    isolate_process_audio: false,
                },
            ))
            .expect("seamless sandbox launch");
        assert_eq!(engine.seamless.sandbox_display_id(), Some(100));
        assert!(
            engine.owned_virtual_display_ids.contains(&100),
            "a seamless sandbox IDD must enter the session ownership set"
        );
        assert!(!engine.excluded_display_ids.contains(&100));
        assert!(engine.virtual_display.find_display(100).is_some());
        assert!(
            !launch_actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(_))
            )),
            "seamless sandbox launch keeps its existing wire behavior"
        );

        let removed = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
            ))
            .expect("remove seamless sandbox");
        assert!(
            engine.excluded_display_ids.contains(&100),
            "removing an owned seamless sandbox must tombstone it"
        );
        assert!(engine.owned_virtual_display_ids.contains(&100));
        assert!(engine.virtual_display.find_display(100).is_none());
        assert!(removed.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology.displays.iter().all(|display| display.display_id != 100)
        )));

        let mut ghost_topology = engine.virtual_display.topology().clone();
        ghost_topology
            .displays
            .push(hotplug_virtual_descriptor(100, 640, 0, 1280, 720));
        engine.virtual_display.commit_display_topology(ghost_topology);
        let actions = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id: 90,
                    displays: vec![
                        prismadesk_proto::ClientMonitorSpec {
                            display_index: 0,
                            desktop_x: 0,
                            desktop_y: 0,
                            width: 640,
                            height: 480,
                            refresh_hz: 120,
                            dpi_scale_percent: 150,
                            is_primary: true,
                        },
                        prismadesk_proto::ClientMonitorSpec {
                            display_index: 1,
                            desktop_x: 640,
                            desktop_y: 0,
                            width: 1280,
                            height: 720,
                            refresh_hz: 120,
                            dpi_scale_percent: 150,
                            is_primary: false,
                        },
                    ],
                    restore_on_disconnect: true,
                },
            ))
            .expect("reconcile with replayed sandbox ghost");
        let report = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("mapping report");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[0]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(0)
        );
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(
            report.entries[1]
                .detail
                .contains("excluded removed host output"),
            "{}",
            report.entries[1].detail
        );
        assert!(!report.entries.iter().any(|entry| entry
            .applied
            .as_ref()
            .is_some_and(|display| display.display_id == 100)));
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology),
                _ => None,
            })
            .expect("filtered topology");
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        assert_eq!(engine.mapped_display_ids, Some(vec![0]));
    }

    #[test]
    fn e06_deferred_idd_commands_keep_arrival_order_ahead_of_new_commands() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06D, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let held = capture_handle.lock();
        let create = || {
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
        };
        let resize = || {
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            })
        };

        let defer_a = engine
            .handle_control_message(create())
            .expect("defer create while capture is held");
        assert!(defer_a.is_empty());
        let defer_b = engine
            .handle_control_message(resize())
            .expect("defer later resize behind the held create");
        assert!(defer_b.is_empty());
        {
            let deferred: Vec<_> = engine
                .deferred_control
                .iter()
                .map(|deferred| deferred.message.clone())
                .collect();
            assert_eq!(deferred.len(), 2);
            assert!(matches!(
                deferred[0],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    ..
                })
            ));
            assert!(matches!(
                deferred[1],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                    display_id: 100,
                    width: 800,
                    height: 600,
                    ..
                })
            ));
            assert!(
                engine.virtual_display.find_display(100).is_none(),
                "neither deferred command may execute while capture stays busy"
            );
        }

        let ping_actions = engine
            .handle_control_message(ControlMessage::Ping { client_send_us: 55 })
            .expect("ping while IDD commands are deferred");
        assert!(ping_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 55,
                ..
            })
        )));
        {
            let deferred: Vec<_> = engine
                .deferred_control
                .iter()
                .map(|deferred| deferred.message.clone())
                .collect();
            assert_eq!(deferred.len(), 2);
            assert!(matches!(
                deferred[0],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor { .. })
            ));
            assert!(matches!(
                deferred[1],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                    display_id: 100,
                    ..
                })
            ));
        }

        drop(held);
        // Leave the test-only real-capture branch so the FIFO drains synchronously in order.
        engine.d3d11_device = None;
        let actions = engine
            .handle_control_message(ControlMessage::Ping { client_send_us: 66 })
            .expect("drain deferred IDD commands in arrival order");
        let topologies: Vec<DisplayTopology> = actions
            .iter()
            .filter_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                    if topology
                        .displays
                        .iter()
                        .any(|display| display.display_id == 100) =>
                {
                    Some(topology.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            topologies.len(),
            2,
            "the create and resize must each execute once: {actions:?}"
        );
        let dims = |topology: &DisplayTopology| {
            topology
                .displays
                .iter()
                .find(|display| display.display_id == 100)
                .map(|display| (display.width, display.height))
        };
        assert_eq!(
            dims(&topologies[0]),
            Some((1280, 720)),
            "the earlier deferred create must execute before the later resize"
        );
        assert_eq!(dims(&topologies[1]), Some((800, 600)));
        let pong_index = actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::Pong {
                        client_send_us: 66,
                        ..
                    })
                )
            })
            .expect("pong follows deferred commands");
        assert_eq!(
            pong_index,
            actions.len() - 1,
            "new order-sensitive traffic must not overtake deferred commands"
        );
        assert!(engine.deferred_control.is_empty());
        assert!(engine.owned_virtual_display_ids.contains(&100));
        let display = engine
            .virtual_display
            .find_display(100)
            .expect("created display exists");
        assert_eq!((display.width, display.height), (800, 600));
    }

    #[tokio::test]
    async fn e06_deferred_idd_commands_keep_arrival_order_through_async_control_path() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let state = Arc::new(Mutex::new(SequencedRefreshState {
            topology: initial.clone(),
            queued: VecDeque::new(),
            refresh_calls: 0,
        }));
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(SequencedRefreshCapture {
                state: Arc::clone(&state),
            }),
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("sequenced refresh synthetic engine");
        authenticate_passwordless_engine(&mut engine, 0xE06E, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let held = capture_handle.lock();

        let create = ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
            width: 1280,
            height: 720,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr: false,
            for_seamless_sandbox: false,
        });
        let resize = ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
            display_id: 100,
            width: 800,
            height: 600,
            refresh_hz: 60,
            dpi_scale_percent: 100,
        });
        let actions_a = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            create,
        )
        .await
        .expect("defer create");
        assert!(actions_a.is_empty());
        let actions_b = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            resize,
        )
        .await
        .expect("defer resize behind create");
        assert!(actions_b.is_empty());
        {
            let deferred: Vec<_> = engine
                .lock()
                .deferred_control
                .iter()
                .map(|deferred| deferred.message.clone())
                .collect();
            assert_eq!(deferred.len(), 2);
            assert!(matches!(
                deferred[0],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    ..
                })
            ));
            assert!(matches!(
                deferred[1],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                    display_id: 100,
                    width: 800,
                    height: 600,
                    ..
                })
            ));
            assert!(engine.lock().virtual_display.find_display(100).is_none());
        }
        let ping_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::Ping { client_send_us: 55 },
        )
        .await
        .expect("ping while deferred");
        assert!(ping_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 55,
                ..
            })
        )));
        {
            let guard = engine.lock();
            assert_eq!(guard.deferred_control.len(), 2);
            assert!(matches!(
                guard.deferred_control.front().map(|deferred| &deferred.message),
                Some(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::CreateMonitor { .. }
                ))
            ));
            assert!(matches!(
                guard.deferred_control.back().map(|deferred| &deferred.message),
                Some(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::ResizeMonitor {
                        display_id: 100,
                        ..
                    }
                ))
            ));
        }

        let virtual_100 = |width, height| {
            let mut descriptor = hotplug_virtual_descriptor(100, 640, 0, width, height);
            descriptor.refresh_hz = 60;
            descriptor.dpi_scale_percent = 100;
            descriptor
        };
        let with_created = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 480),
                virtual_100(1280, 720),
            ],
            privacy_blank_screen: false,
        };
        let with_resized = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 480),
                virtual_100(800, 600),
            ],
            privacy_blank_screen: false,
        };
        // Each successful command consumes one refresh snapshot and one final read-back
        // verification snapshot of the same generation.
        state
            .lock()
            .queued
            .extend([with_created.clone(), with_created, with_resized.clone(), with_resized]);
        drop(held);
        let drain_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::Ping { client_send_us: 66 },
        )
        .await
        .expect("drain deferred IDD commands");
        let topologies: Vec<DisplayTopology> = drain_actions
            .iter()
            .filter_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                    if topology
                        .displays
                        .iter()
                        .any(|display| display.display_id == 100) =>
                {
                    Some(topology.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            topologies.len(),
            2,
            "both deferred commands must complete in arrival order: {drain_actions:?}"
        );
        let dims = |topology: &DisplayTopology| {
            topology
                .displays
                .iter()
                .find(|display| display.display_id == 100)
                .map(|display| (display.width, display.height))
        };
        assert_eq!(
            dims(&topologies[0]),
            Some((1280, 720)),
            "the earlier create must run before the later resize"
        );
        assert_eq!(dims(&topologies[1]), Some((800, 600)));
        let pong_index = drain_actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::Pong {
                        client_send_us: 66,
                        ..
                    })
                )
            })
            .expect("pong follows deferred commands");
        assert_eq!(
            pong_index,
            drain_actions.len() - 1,
            "new traffic must not overtake deferred IDD commands"
        );
        {
            let guard = engine.lock();
            assert!(guard.deferred_control.is_empty());
            assert!(guard.owned_virtual_display_ids.contains(&100));
            let display = guard
                .virtual_display
                .find_display(100)
                .expect("created display exists");
            assert_eq!((display.width, display.height), (800, 600));
        }
        assert_eq!(
            state.lock().refresh_calls,
            4,
            "each deferred command must refresh once plus one final read-back in order"
        );
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_idd_refresh_failure_keeps_engine_free_tombstones_and_filters_replayed_ghost() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, entered_rx, release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06F, vec![0]);
        let created = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: false,
                },
            ))
            .expect("create owned monitor");
        assert!(engine.owned_virtual_display_ids.contains(&100));
        assert!(created.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .any(|display| display.display_id == 100)
        )));

        engine.d3d11_device = Some(std::ptr::null_mut());
        {
            let mut state = refresh_state.lock();
            state.fail = true;
            state.block_first = true;
        }
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let remove_engine = Arc::clone(&engine);
        let remove_capture = Arc::clone(&capture_handle);
        let remove_lifecycle = lifecycle.clone();
        let remove_task = tokio::spawn(async move {
            process_inbound_control_off_lock(
                &remove_engine,
                &remove_capture,
                &remove_lifecycle,
                peer,
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::RemoveMonitor {
                    display_id: 100,
                }),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), entered_rx)
            .await
            .expect("first refresh must start")
            .expect("refresh entered");
        assert!(
            engine.try_lock().is_some(),
            "a blocked OS topology refresh must not hold the engine lock"
        );
        assert!(
            capture_handle.try_lock().is_none(),
            "the blocked refresh owns the capture backend while the engine lock stays free"
        );
        release_tx.send(()).expect("release first refresh");
        let _remove_actions = tokio::time::timeout(Duration::from_secs(3), remove_task)
            .await
            .expect("remove must finish after bounded refresh retries")
            .expect("remove task join")
            .expect("remove command");
        assert_eq!(
            refresh_state.lock().refresh_calls,
            IDD_REFRESH_MAX_ATTEMPTS as usize,
            "remove must retry the OS refresh exactly the bounded maximum"
        );
        {
            let guard = engine.lock();
            assert!(
                guard.excluded_display_ids.contains(&100),
                "controller-confirmed removal must tombstone even when refresh fails"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_none());
            assert!(!guard.tracks.values().any(|track| track.display_id == 100));
        }

        // Simulate the OS later enumerating the removed output as a ghost, then reconcile.
        {
            let mut state = refresh_state.lock();
            state.fail = false;
            state.topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    hotplug_virtual_descriptor(100, 640, 0, 1280, 720),
                ],
                privacy_blank_screen: false,
            };
        }
        {
            let mut guard = engine.lock();
            let mut ghost_topology = guard.virtual_display.topology().clone();
            ghost_topology
                .displays
                .push(hotplug_virtual_descriptor(100, 640, 0, 1280, 720));
            guard.virtual_display.commit_display_topology(ghost_topology);
        }
        let reconcile_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 89,
                displays: vec![
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: true,
                    },
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: 640,
                        desktop_y: 0,
                        width: 1280,
                        height: 720,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: false,
                    },
                ],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("reconcile with replayed ghost");
        let report = reconcile_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("mapping report");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[0]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(0)
        );
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(
            report.entries[1]
                .detail
                .contains("excluded removed host output"),
            "{}",
            report.entries[1].detail
        );
        assert!(!report.entries.iter().any(|entry| entry
            .applied
            .as_ref()
            .is_some_and(|display| display.display_id == 100)));
        let topology = reconcile_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology),
                _ => None,
            })
            .expect("filtered topology");
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        assert_eq!(engine.lock().mapped_display_ids, Some(vec![0]));
        assert!(engine.lock().excluded_display_ids.contains(&100));
        assert_eq!(
            refresh_state.lock().refresh_calls,
            IDD_REFRESH_MAX_ATTEMPTS as usize + 2,
            "reconcile must refresh once plus one final read-back verification after the tombstone is established"
        );
        lifecycle.abort();
    }

    #[test]
    fn idd_ownership_transitions_tombstone_only_owned_removed_outputs_and_clear_on_create() {
        // Evidence 3: present before, owned, absent from the controller topology after the
        // command, and confirmed absent by a complete OS observation snapshot.
        let mut owned = BTreeSet::from([100_u32]);
        let mut excluded = BTreeSet::new();
        apply_idd_ownership_transitions(
            &BTreeSet::from([5, 100, 101]),
            &IddRemovalEvidence {
                controller_virtual_ids_after: BTreeSet::from([5]),
                controller_owned_ids_after: BTreeSet::from([100]),
                complete_observed_display_ids: Some(BTreeSet::from([0, 5])),
            },
            &[],
            None,
            &mut owned,
            &mut excluded,
        );
        assert_eq!(excluded, BTreeSet::from([100]));
        assert_eq!(owned, BTreeSet::from([100]));

        // Evidence 3 needs a complete OS snapshot, and an output still visible in that snapshot
        // is not tombstoned.
        for complete in [None, Some(BTreeSet::from([0, 5, 100]))] {
            let mut owned = BTreeSet::from([100_u32]);
            let mut excluded = BTreeSet::new();
            apply_idd_ownership_transitions(
                &BTreeSet::from([5, 100]),
                &IddRemovalEvidence {
                    controller_virtual_ids_after: BTreeSet::from([5]),
                    controller_owned_ids_after: BTreeSet::from([100]),
                    complete_observed_display_ids: complete,
                },
                &[],
                None,
                &mut owned,
                &mut excluded,
            );
            assert!(
                excluded.is_empty(),
                "incomplete or still-present OS observation must not tombstone: {excluded:?}"
            );
            assert_eq!(owned, BTreeSet::from([100]));
        }

        // Evidence 1: explicit removal of an owned output absent from the controller topology.
        let mut owned = BTreeSet::from([100_u32]);
        let mut excluded = BTreeSet::new();
        apply_idd_ownership_transitions(
            &BTreeSet::from([100]),
            &IddRemovalEvidence {
                controller_virtual_ids_after: BTreeSet::new(),
                controller_owned_ids_after: BTreeSet::new(),
                complete_observed_display_ids: None,
            },
            &[],
            Some(100),
            &mut owned,
            &mut excluded,
        );
        assert_eq!(excluded, BTreeSet::from([100]));

        // Explicit removal never tombstones a non-owned pre-existing output.
        let mut owned = BTreeSet::new();
        let mut excluded = BTreeSet::new();
        apply_idd_ownership_transitions(
            &BTreeSet::from([5]),
            &IddRemovalEvidence {
                controller_virtual_ids_after: BTreeSet::new(),
                controller_owned_ids_after: BTreeSet::new(),
                complete_observed_display_ids: None,
            },
            &[],
            Some(5),
            &mut owned,
            &mut excluded,
        );
        assert!(
            excluded.is_empty(),
            "an explicitly removed non-owned output must not be tombstoned"
        );

        // Evidence 2: controller-confirmed create reclaimed by revalidation (absent from the
        // controller topology after the command).
        let mut owned = BTreeSet::new();
        let mut excluded = BTreeSet::new();
        apply_idd_ownership_transitions(
            &BTreeSet::from([0]),
            &IddRemovalEvidence {
                controller_virtual_ids_after: BTreeSet::new(),
                controller_owned_ids_after: BTreeSet::from([100]),
                complete_observed_display_ids: Some(BTreeSet::from([0])),
            },
            &[100],
            None,
            &mut owned,
            &mut excluded,
        );
        assert_eq!(owned, BTreeSet::from([100]));
        assert_eq!(excluded, BTreeSet::from([100]));

        // Controller-confirmed creation of the same ID clears the stale tombstone.
        let mut owned = BTreeSet::from([100]);
        let mut excluded = BTreeSet::from([100, 200]);
        apply_idd_ownership_transitions(
            &BTreeSet::new(),
            &IddRemovalEvidence {
                controller_virtual_ids_after: BTreeSet::from([100]),
                controller_owned_ids_after: BTreeSet::from([100]),
                complete_observed_display_ids: None,
            },
            &[100],
            None,
            &mut owned,
            &mut excluded,
        );
        assert!(!excluded.contains(&100));
        assert!(excluded.contains(&200));
        assert!(owned.contains(&100));
    }

    #[derive(Default)]
    struct QueuedAudioState {
        transitions: Vec<bool>,
        queued: VecDeque<AudioPacket>,
    }

    struct QueuedAudioCapture {
        state: Arc<Mutex<QueuedAudioState>>,
        scope: AudioCaptureScope,
    }

    impl AudioCaptureBackend for QueuedAudioCapture {
        fn reconfigure_scope(
            &mut self,
            scope: AudioCaptureScope,
        ) -> Result<(), crate::audio_wasapi::AudioError> {
            self.scope = scope;
            self.state.lock().queued.clear();
            Ok(())
        }

        fn set_enabled(
            &mut self,
            enabled: bool,
        ) -> Result<(), crate::audio_wasapi::AudioError> {
            let mut state = self.state.lock();
            state.transitions.push(enabled);
            state.queued.clear();
            Ok(())
        }

        fn current_scope(&self) -> AudioCaptureScope {
            self.scope
        }

        fn read_next_packet(
            &mut self,
        ) -> Result<Option<AudioPacket>, crate::audio_wasapi::AudioError> {
            // Packets stay readable regardless of the enabled flag so the test can model samples
            // produced during the disable race window.
            Ok(self.state.lock().queued.pop_front())
        }
    }

    fn queued_audio_packet(sequence: u32) -> AudioPacket {
        AudioPacket {
            sequence,
            codec: AudioCodec::PcmI16Lossless,
            scope: AudioCaptureScope::SystemGlobal,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 20_000,
            capture_pts_us: u64::from(sequence) * 20_000,
            payload: vec![sequence as u8; 8],
            generation: 0,
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum AudioLifecycleCall {
        SetEnabled(bool),
        ReconfigureScope(AudioCaptureScope),
    }

    #[derive(Default)]
    struct PausableAudioState {
        calls: Vec<AudioLifecycleCall>,
    }

    struct PausableAudioCapture {
        state: Arc<Mutex<PausableAudioState>>,
        entered_tx: tokio::sync::mpsc::UnboundedSender<AudioLifecycleCall>,
        release_rx: Mutex<std::sync::mpsc::Receiver<()>>,
        pause: bool,
        fail: bool,
        scope: AudioCaptureScope,
    }

    impl AudioCaptureBackend for PausableAudioCapture {
        fn reconfigure_scope(
            &mut self,
            scope: AudioCaptureScope,
        ) -> Result<(), crate::audio_wasapi::AudioError> {
            let call = AudioLifecycleCall::ReconfigureScope(scope);
            let _ = self.entered_tx.send(call.clone());
            self.scope = scope;
            self.state.lock().calls.push(call);
            if self.fail {
                Err(crate::audio_wasapi::AudioError::CaptureFailed(
                    "scripted audio scope failure".into(),
                ))
            } else {
                Ok(())
            }
        }

        fn set_enabled(
            &mut self,
            enabled: bool,
        ) -> Result<(), crate::audio_wasapi::AudioError> {
            let call = AudioLifecycleCall::SetEnabled(enabled);
            let _ = self.entered_tx.send(call.clone());
            if self.pause {
                let _ = self
                    .release_rx
                    .lock()
                    .recv_timeout(Duration::from_secs(2));
            }
            self.state.lock().calls.push(call);
            if self.fail {
                Err(crate::audio_wasapi::AudioError::CaptureFailed(
                    "scripted audio set_enabled failure".into(),
                ))
            } else {
                Ok(())
            }
        }

        fn current_scope(&self) -> AudioCaptureScope {
            self.scope
        }

        fn read_next_packet(
            &mut self,
        ) -> Result<Option<AudioPacket>, crate::audio_wasapi::AudioError> {
            Ok(None)
        }
    }

    async fn send_paused_audio(
        sequence: u32,
        sent: Arc<Mutex<Vec<u32>>>,
        starts: Arc<AtomicU64>,
        gate: Arc<tokio::sync::Semaphore>,
        started: tokio::sync::mpsc::UnboundedSender<u32>,
    ) {
        starts.fetch_add(1, Ordering::Relaxed);
        let _ = started.send(sequence);
        let permit = gate.acquire().await.expect("test send gate stays open");
        permit.forget();
        sent.lock().push(sequence);
    }

    #[tokio::test]
    async fn audio_mute_barrier_fences_paused_queued_and_rapid_resume_packets() {
        let state = Arc::new(Mutex::new(QueuedAudioState::default()));
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(SyntheticTestCaptureBackend::new(
                640,
                360,
                gpu.adapter_name.clone(),
            )),
            Box::new(QueuedAudioCapture {
                state: Arc::clone(&state),
                scope: AudioCaptureScope::SystemGlobal,
            }),
            gpu,
            None,
        )
        .expect("queued audio engine");
        engine.set_session_id(0xA011);
        engine
            .handle_control_message(auth_message("audio-barrier", [0; 32]))
            .expect("authenticate");
        settle_legacy_caps(&mut engine);
        let audio_config = |enabled| ControlMessage::AudioConfig {
            enabled,
            codec: AudioCodec::PcmI16Lossless,
            sample_rate_hz: 48_000,
            channels: 2,
        };
        let media = Arc::clone(&engine.media);
        let audio_handle = engine.audio_handle();
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let sent = Arc::new(Mutex::new(Vec::<u32>::new()));
        let starts = Arc::new(AtomicU64::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel::<u32>();

        // Phase 1: packets drained before mute, with the first send paused in flight.
        let epoch0 = media.current_audio_epoch();
        state.lock().queued.extend([
            queued_audio_packet(101),
            queued_audio_packet(102),
            queued_audio_packet(103),
        ]);
        let mut queued = audio_handle.lock().drain_packets().expect("drain queued audio");
        assert_eq!(
            queued
                .iter()
                .map(|packet| packet.sequence)
                .collect::<Vec<_>>(),
            vec![101, 102, 103]
        );
        let forward = forward_audio_packets(&media, epoch0, &mut queued, |packet| {
            send_paused_audio(
                packet.sequence,
                Arc::clone(&sent),
                Arc::clone(&starts),
                Arc::clone(&gate),
                started_tx.clone(),
            )
        });
        tokio::pin!(forward);
        tokio::select! {
            biased;
            _ = &mut forward => panic!("the paused send must still be in flight"),
            started = started_rx.recv() => assert_eq!(started, Some(101)),
        }
        assert!(sent.lock().is_empty());
        assert_eq!(starts.load(Ordering::Relaxed), 1);

        let mute_engine = Arc::clone(&engine);
        let mute_task = tokio::spawn(async move {
            apply_audio_config_command(&mute_engine, audio_config(false)).await
        });
        for _ in 0..1_000 {
            if media.current_audio_epoch() == epoch0 + 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            media.current_audio_epoch(),
            epoch0 + 1,
            "mute must advance the audio generation before the barrier"
        );
        assert!(
            !mute_task.is_finished(),
            "mute must wait for the in-flight send"
        );
        assert!(!engine.lock().audio_enabled);
        assert!(
            state.lock().transitions.is_empty(),
            "backend stop must wait for the send barrier"
        );

        gate.add_permits(1);
        tokio::select! {
            biased;
            _ = &mut forward => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                panic!("released old send chain must complete")
            }
        }
        mute_task.await.expect("mute task join").expect("mute completes");
        assert_eq!(
            *sent.lock(),
            vec![101],
            "queued old packets must not be sent after mute"
        );
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        assert!(started_rx.try_recv().is_err());
        assert!(!engine.lock().audio_enabled);
        assert_eq!(media.current_audio_epoch(), epoch0 + 1);
        assert_eq!(state.lock().transitions, vec![false]);
        assert!(
            engine
                .lock()
                .drain_audio_packets()
                .expect("muted drain")
                .is_empty()
        );

        // Phase 2: packets generated during the disabled window cannot escape under the old
        // generation, and a resume clears buffered disabled samples.
        state.lock().queued.extend([
            queued_audio_packet(104),
            queued_audio_packet(105),
        ]);
        let mut disabled_generation = audio_handle
            .lock()
            .drain_packets()
            .expect("drain disabled-window audio");
        assert_eq!(
            disabled_generation
                .iter()
                .map(|packet| packet.sequence)
                .collect::<Vec<_>>(),
            vec![104, 105]
        );
        forward_audio_packets(&media, epoch0, &mut disabled_generation, |packet| {
            send_paused_audio(
                packet.sequence,
                Arc::clone(&sent),
                Arc::clone(&starts),
                Arc::clone(&gate),
                started_tx.clone(),
            )
        })
        .await;
        assert_eq!(
            starts.load(Ordering::Relaxed),
            1,
            "old-generation packets must not start sending after mute"
        );
        assert_eq!(*sent.lock(), vec![101]);

        state.lock().queued.push_back(queued_audio_packet(106));
        apply_audio_config_command(&engine, audio_config(true))
            .await
            .expect("resume audio");
        assert!(engine.lock().audio_enabled);
        assert_eq!(media.current_audio_epoch(), epoch0 + 2);
        assert_eq!(state.lock().transitions, vec![false, true]);
        assert!(
            state.lock().queued.is_empty(),
            "resume must clear disabled-window backend samples"
        );
        assert!(
            engine
                .lock()
                .drain_audio_packets()
                .expect("resumed drain")
                .is_empty()
        );
        forward_audio_packets(&media, epoch0, &mut disabled_generation, |packet| {
            send_paused_audio(
                packet.sequence,
                Arc::clone(&sent),
                Arc::clone(&starts),
                Arc::clone(&gate),
                started_tx.clone(),
            )
        })
        .await;
        assert_eq!(
            starts.load(Ordering::Relaxed),
            1,
            "old-generation packets must not send after resume"
        );
        assert_eq!(*sent.lock(), vec![101]);

        // Phase 3: rapid mute then resume while old-generation packets are still queued and one
        // send is paused. Resume must wait for the old drain and never release stale packets.
        let epoch_before_rapid = media.current_audio_epoch();
        state.lock().queued.extend([
            queued_audio_packet(201),
            queued_audio_packet(202),
            queued_audio_packet(203),
        ]);
        let mut rapid_packets = audio_handle
            .lock()
            .drain_packets()
            .expect("drain rapid packets");
        let forward = forward_audio_packets(&media, epoch_before_rapid, &mut rapid_packets, |packet| {
            send_paused_audio(
                packet.sequence,
                Arc::clone(&sent),
                Arc::clone(&starts),
                Arc::clone(&gate),
                started_tx.clone(),
            )
        });
        tokio::pin!(forward);
        tokio::select! {
            biased;
            _ = &mut forward => panic!("rapid mute send should still be paused"),
            started = started_rx.recv() => assert_eq!(started, Some(201)),
        }
        let mute_engine = Arc::clone(&engine);
        let mute_task = tokio::spawn(async move {
            apply_audio_config_command(&mute_engine, audio_config(false)).await
        });
        for _ in 0..1_000 {
            if media.current_audio_epoch() == epoch_before_rapid + 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(media.current_audio_epoch(), epoch_before_rapid + 1);
        assert!(!mute_task.is_finished());
        let resume_engine = Arc::clone(&engine);
        let resume_task = tokio::spawn(async move {
            apply_audio_config_command(&resume_engine, audio_config(true)).await
        });
        for _ in 0..1_000 {
            if media.current_audio_epoch() == epoch_before_rapid + 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(media.current_audio_epoch(), epoch_before_rapid + 2);
        assert!(
            !resume_task.is_finished(),
            "resume must wait for the old generation drain"
        );
        assert!(
            engine.lock().audio_enabled,
            "the control loop publishes the enabled flag immediately while the backend stays fenced"
        );
        assert_eq!(
            media.audio_applied_epoch(),
            epoch_before_rapid,
            "neither the paused mute nor the queued resume is applied yet"
        );
        assert!(!media.audio_is_ready());
        assert!(
            engine
                .lock()
                .drain_audio_packets()
                .expect("gated drain")
                .is_empty(),
            "draining must stay closed until the backend applies the current generation"
        );
        assert_eq!(
            state.lock().transitions,
            vec![false, true],
            "backend transitions must not run ahead of the barrier"
        );

        gate.add_permits(1);
        tokio::select! {
            biased;
            _ = &mut forward => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                panic!("rapid old send chain must complete after release")
            }
        }
        mute_task
            .await
            .expect("rapid mute task join")
            .expect("rapid mute completes");
        resume_task
            .await
            .expect("rapid resume task join")
            .expect("rapid resume completes");
        assert_eq!(
            *sent.lock(),
            vec![101, 201],
            "stale queued packets must not drain after mute or rapid resume"
        );
        assert_eq!(starts.load(Ordering::Relaxed), 2);
        assert!(started_rx.try_recv().is_err());
        assert!(engine.lock().audio_enabled);
        assert_eq!(media.current_audio_epoch(), epoch_before_rapid + 2);
        assert_eq!(state.lock().transitions, vec![false, true, false, true]);
        assert!(state.lock().queued.is_empty());

        // A packet from the final generation is delivered normally.
        state.lock().queued.push_back(queued_audio_packet(301));
        let mut fresh = audio_handle.lock().drain_packets().expect("drain fresh packet");
        assert_eq!(
            fresh
                .iter()
                .map(|packet| packet.sequence)
                .collect::<Vec<_>>(),
            vec![301]
        );
        let epoch_now = media.current_audio_epoch();
        gate.add_permits(1);
        forward_audio_packets(&media, epoch_now, &mut fresh, |packet| {
            send_paused_audio(
                packet.sequence,
                Arc::clone(&sent),
                Arc::clone(&starts),
                Arc::clone(&gate),
                started_tx.clone(),
            )
        })
        .await;
        assert_eq!(*sent.lock(), vec![101, 201, 301]);
        assert_eq!(starts.load(Ordering::Relaxed), 3);
        assert_eq!(
            fresh[0].generation,
            u32::try_from(epoch_now).expect("wire generation"),
            "the packet keeps the epoch of the stream that produced it"
        );
        apply_audio_config_command(&engine, audio_config(true))
            .await
            .expect("duplicate enable");
        assert_eq!(
            state.lock().transitions,
            vec![false, true, false, true],
            "repeated enable must not restart the backend"
        );
        assert_eq!(media.current_audio_epoch(), epoch_now);
        lifecycle.abort();
    }

    #[tokio::test]
    async fn audio_config_transitions_run_off_control_loop_and_preserve_order() {
        let state = Arc::new(Mutex::new(PausableAudioState::default()));
        let (entered_tx, mut entered_rx) =
            tokio::sync::mpsc::unbounded_channel::<AudioLifecycleCall>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(SyntheticTestCaptureBackend::new(
                640,
                360,
                gpu.adapter_name.clone(),
            )),
            Box::new(PausableAudioCapture {
                state: Arc::clone(&state),
                entered_tx,
                release_rx: Mutex::new(release_rx),
                pause: true,
                fail: false,
                scope: AudioCaptureScope::SystemGlobal,
            }),
            gpu,
            None,
        )
        .expect("pausable audio engine");
        engine.set_session_id(0xA012);
        engine
            .handle_control_message(auth_message("audio-off-loop", [0; 32]))
            .expect("authenticate");
        settle_legacy_caps(&mut engine);
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let audio_config = |enabled| ControlMessage::AudioConfig {
            enabled,
            codec: AudioCodec::PcmI16Lossless,
            sample_rate_hz: 48_000,
            channels: 2,
        };
        let peer = AuthPeerSource::SharedOrUnknown;
        let epoch0 = media.current_audio_epoch();

        let actions = tokio::time::timeout(
            Duration::from_millis(500),
            process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                audio_config(false),
            ),
        )
        .await
        .expect("audio mute must not wait for the paused backend")
        .expect("audio mute");
        assert!(actions.is_empty());
        assert!(!engine.lock().audio_enabled);
        assert_eq!(media.current_audio_epoch(), epoch0 + 1);
        assert_eq!(media.audio_applied_epoch(), epoch0);
        assert!(!media.audio_is_ready());
        let entered = tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("backend transition must start")
            .expect("entered event");
        assert_eq!(entered, AudioLifecycleCall::SetEnabled(false));
        assert!(
            state.lock().calls.is_empty(),
            "paused backend must not finish the transition"
        );

        let ping_actions = tokio::time::timeout(
            Duration::from_millis(500),
            process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                ControlMessage::Ping {
                    client_send_us: 4242,
                },
            ),
        )
        .await
        .expect("ping must be processed while the backend transition is paused")
        .expect("ping");
        assert!(ping_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 4242,
                ..
            })
        )));
        assert!(state.lock().calls.is_empty());
        assert!(engine.try_lock().is_some());

        let duplicate = tokio::time::timeout(
            Duration::from_millis(500),
            process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                audio_config(false),
            ),
        )
        .await
        .expect("duplicate mute must return immediately")
        .expect("duplicate mute");
        assert!(duplicate.is_empty());
        assert!(
            entered_rx.try_recv().is_err(),
            "duplicate mute must not call the backend"
        );
        assert_eq!(media.current_audio_epoch(), epoch0 + 1);
        assert_eq!(media.audio_applied_epoch(), epoch0);
        assert!(state.lock().calls.is_empty());

        release_tx.send(()).expect("release initial mute");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !media.audio_is_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initial mute must publish its applied generation");
        assert_eq!(media.audio_applied_epoch(), epoch0 + 1);
        assert_eq!(
            state.lock().calls,
            vec![AudioLifecycleCall::SetEnabled(false)]
        );

        // Rapid resume then mute while the first transition stays paused on the backend.
        let resume_actions = tokio::time::timeout(
            Duration::from_millis(500),
            process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                audio_config(true),
            ),
        )
        .await
        .expect("resume must not block the control loop")
        .expect("resume");
        assert!(resume_actions.is_empty());
        let entered = tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("resume transition must start")
            .expect("resume entered");
        assert_eq!(entered, AudioLifecycleCall::SetEnabled(true));
        assert!(engine.lock().audio_enabled);
        assert_eq!(media.current_audio_epoch(), epoch0 + 2);
        assert_eq!(media.audio_applied_epoch(), epoch0 + 1);
        assert_eq!(
            state.lock().calls,
            vec![AudioLifecycleCall::SetEnabled(false)]
        );

        let mute_actions = tokio::time::timeout(
            Duration::from_millis(500),
            process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                audio_config(false),
            ),
        )
        .await
        .expect("queued mute must not block the control loop")
        .expect("mute");
        assert!(mute_actions.is_empty());
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(
            entered_rx.try_recv().is_err(),
            "the second transition must wait behind the paused one in FIFO order"
        );
        assert!(
            !engine.lock().audio_enabled,
            "the control loop publishes the disabled flag immediately"
        );
        assert_eq!(media.current_audio_epoch(), epoch0 + 3);
        assert_eq!(media.audio_applied_epoch(), epoch0 + 1);
        assert_eq!(
            state.lock().calls,
            vec![AudioLifecycleCall::SetEnabled(false)]
        );
        let ping_while_paused = tokio::time::timeout(
            Duration::from_millis(500),
            process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                ControlMessage::Ping {
                    client_send_us: 4343,
                },
            ),
        )
        .await
        .expect("ping must still flow during rapid mute/resume")
        .expect("ping");
        assert!(ping_while_paused.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 4343,
                ..
            })
        )));

        release_tx.send(()).expect("release resume");
        let entered = tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("mute transition must start after resume completes")
            .expect("mute entered");
        assert_eq!(entered, AudioLifecycleCall::SetEnabled(false));
        assert_eq!(
            media.audio_applied_epoch(),
            epoch0 + 2,
            "resume publishes its applied generation before mute starts"
        );
        assert_eq!(
            state.lock().calls,
            vec![
                AudioLifecycleCall::SetEnabled(false),
                AudioLifecycleCall::SetEnabled(true)
            ]
        );
        assert!(!media.audio_is_ready());

        release_tx.send(()).expect("release mute");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !media.audio_is_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("mute must publish its applied generation");
        assert_eq!(media.audio_applied_epoch(), epoch0 + 3);
        assert!(!engine.lock().audio_enabled);
        assert_eq!(
            state.lock().calls,
            vec![
                AudioLifecycleCall::SetEnabled(false),
                AudioLifecycleCall::SetEnabled(true),
                AudioLifecycleCall::SetEnabled(false)
            ]
        );
        lifecycle.abort();
    }

    #[tokio::test]
    async fn audio_lifecycle_reports_backend_errors_and_keeps_applying_generations() {
        let state = Arc::new(Mutex::new(PausableAudioState::default()));
        let (entered_tx, mut entered_rx) =
            tokio::sync::mpsc::unbounded_channel::<AudioLifecycleCall>();
        let (_release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(SyntheticTestCaptureBackend::new(
                640,
                360,
                gpu.adapter_name.clone(),
            )),
            Box::new(PausableAudioCapture {
                state: Arc::clone(&state),
                entered_tx,
                release_rx: Mutex::new(release_rx),
                pause: false,
                fail: true,
                scope: AudioCaptureScope::ProcessIsolated { root_pid: 42 },
            }),
            gpu,
            None,
        )
        .expect("failing audio engine");
        engine.set_session_id(0xA013);
        engine
            .handle_control_message(auth_message("audio-errors", [0; 32]))
            .expect("authenticate");
        settle_legacy_caps(&mut engine);
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let audio_config = |enabled| ControlMessage::AudioConfig {
            enabled,
            codec: AudioCodec::PcmI16Lossless,
            sample_rate_hz: 48_000,
            channels: 2,
        };
        let peer = AuthPeerSource::SharedOrUnknown;
        let epoch0 = media.current_audio_epoch();

        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            audio_config(false),
        )
        .await
        .expect("erroring set_enabled must not fail the control command");
        assert!(actions.is_empty());
        let entered = tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("erroring transition must still run")
            .expect("entered event");
        assert_eq!(entered, AudioLifecycleCall::SetEnabled(false));
        tokio::time::timeout(Duration::from_secs(1), async {
            while !media.audio_is_ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("applied epoch must advance even when set_enabled returns an error");
        assert_eq!(media.audio_applied_epoch(), epoch0 + 1);
        assert_eq!(
            state.lock().calls,
            vec![AudioLifecycleCall::SetEnabled(false)]
        );

        // Scope reconfiguration errors are handled the same way without killing the executor.
        let _ = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            }),
        )
        .await
        .expect("switch view with erroring scope reconfiguration");
        lifecycle.flush_future().await;
        let entered = tokio::time::timeout(Duration::from_secs(1), entered_rx.recv())
            .await
            .expect("scope reconfiguration must run")
            .expect("scope entered");
        assert_eq!(
            entered,
            AudioLifecycleCall::ReconfigureScope(AudioCaptureScope::SystemGlobal)
        );
        assert_eq!(
            state.lock().calls,
            vec![
                AudioLifecycleCall::SetEnabled(false),
                AudioLifecycleCall::ReconfigureScope(AudioCaptureScope::SystemGlobal)
            ]
        );

        let epoch_before_later = media.current_audio_epoch();
        process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            audio_config(true),
        )
        .await
        .expect("later transition after backend errors");
        lifecycle.flush_future().await;
        assert_eq!(media.audio_applied_epoch(), epoch_before_later + 1);
        assert!(engine.lock().audio_enabled);
        assert_eq!(
            state.lock().calls,
            vec![
                AudioLifecycleCall::SetEnabled(false),
                AudioLifecycleCall::ReconfigureScope(AudioCaptureScope::SystemGlobal),
                AudioLifecycleCall::SetEnabled(true)
            ]
        );
        lifecycle.abort();
    }

    fn test_video_shard(
        track_id: u16,
        frame_id: u32,
        keyframe: bool,
        payload_len: usize,
    ) -> EncodedVideoShard {
        EncodedVideoShard {
            header: prismadesk_proto::VideoShardHeader {
                track_id,
                substream_id: 0,
                frame_flags: if keyframe {
                    prismadesk_proto::VideoShardHeader::FLAG_KEYFRAME
                } else {
                    0
                },
                frame_id,
                shard_index: 0,
                data_shards: 1,
                parity_shards: 0,
                fec_block_index: 0,
                fec_block_count: 1,
                frame_data_shards: 1,
                payload_len: u16::try_from(payload_len).unwrap_or(u16::MAX),
                host_encode_us: 1,
                format_tag: 0,
                capture_pts_us: u64::from(frame_id),
            },
            payload: vec![0_u8; payload_len].into(),
        }
    }

    fn expect_shard_batch(item: EgressItem) -> (u64, Vec<EncodedVideoShard>) {
        match item {
            EgressItem::Shards(epoch, batch, _) => (epoch, batch),
            EgressItem::Control(_) => panic!("expected video shards, got control"),
            EgressItem::MediaBarrier => panic!("expected video shards, got media barrier"),
            EgressItem::Flush(_) => panic!("expected video shards, got flush"),
        }
    }

    fn pop_video_frame(queue: &LatestMediaQueue) -> (u16, u32, bool) {
        let (_, batch) = expect_shard_batch(queue.try_pop().expect("queued video frame"));
        let first = batch.first().expect("non-empty video batch");
        assert!(batch.iter().all(|shard| {
            shard.header.track_id == first.header.track_id
                && shard.header.frame_id == first.header.frame_id
        }));
        (
            first.header.track_id,
            first.header.frame_id,
            first.header.is_keyframe(),
        )
    }

    #[test]
    fn latest_media_queue_isolates_tracks_preserves_keyframes_and_bounds_bytes() {
        let media = Arc::new(MediaGate::default());
        let queue = LatestMediaQueue::new(Arc::clone(&media));
        assert!(queue.try_pop().is_none());
        let push_frame = |track_id: u16, frame_id: u32, keyframe: bool, payload_len: usize| {
            queue.push(EgressItem::Shards(
                7,
                vec![test_video_shard(track_id, frame_id, keyframe, payload_len)],
                Instant::now(),
            ));
        };

        push_frame(1, 10, false, 64);
        push_frame(2, 20, false, 64);
        assert!(!media.take_recovery_request(1));
        assert!(!media.take_recovery_request(2));
        assert_eq!(pop_video_frame(&queue), (1, 10, false));
        // next_track_id is now 2, so track 2 is selected before track 1 rotates back.
        push_frame(1, 11, false, 64);
        push_frame(2, 21, false, 64);
        assert_eq!(pop_video_frame(&queue), (2, 21, false));
        assert_eq!(pop_video_frame(&queue), (1, 11, false));
        assert!(queue.try_pop().is_none());

        // Predicted replacement keeps only the newest frame and requests recovery.
        push_frame(1, 12, false, 64);
        push_frame(1, 13, false, 64);
        assert!(
            media.take_recovery_request(1),
            "predicted replacement needs a fresh keyframe"
        );
        assert_eq!(pop_video_frame(&queue), (1, 13, false));

        // A newer predicted frame must not evict an unsent keyframe.
        push_frame(2, 22, true, 64);
        push_frame(2, 23, false, 64);
        assert!(
            media.take_recovery_request(2),
            "dropping the successor requests recovery"
        );
        assert_eq!(pop_video_frame(&queue), (2, 22, true));
        assert!(queue.try_pop().is_none());
        push_frame(2, 24, false, 64);
        assert!(!media.take_recovery_request(2));
        assert_eq!(pop_video_frame(&queue), (2, 24, false));

        // A newer keyframe may replace an older keyframe without requesting recovery.
        push_frame(1, 14, true, 64);
        push_frame(1, 15, true, 64);
        assert!(!media.take_recovery_request(1));
        assert_eq!(pop_video_frame(&queue), (1, 15, true));

        // Global byte cap: an oversized incoming frame is rejected while the existing slot stays.
        let half = 33 * 1024 * 1024;
        push_frame(1, 30, true, half);
        push_frame(2, 40, true, half);
        assert!(
            media.take_recovery_request(2),
            "byte-bound rejection requests recovery"
        );
        push_frame(2, 41, true, 1024);
        assert!(!media.take_recovery_request(2));
        let mut drained = BTreeSet::new();
        drained.insert(pop_video_frame(&queue));
        drained.insert(pop_video_frame(&queue));
        assert_eq!(drained, BTreeSet::from([(1, 30, true), (2, 41, true)]));
        assert!(queue.try_pop().is_none());

        // A single frame larger than the whole budget is rejected without touching any slot.
        push_frame(3, 50, true, MAX_QUEUED_VIDEO_BYTES + 1);
        assert!(media.take_recovery_request(3));
        assert!(queue.try_pop().is_none());
        assert!(!media.take_recovery_request(1));
    }

    #[test]
    fn latest_media_queue_counts_inflight_pending_bytes_against_global_budget() {
        let media = Arc::new(MediaGate::default());
        let queue = LatestMediaQueue::new(Arc::clone(&media));
        let half = MAX_QUEUED_VIDEO_BYTES / 2;
        let shard_bytes = |item: &EgressItem| match item {
            EgressItem::Shards(_, batch, _) => {
                batch.iter().map(|shard| shard.payload.len()).sum::<usize>()
            }
            _ => unreachable!("video queue only yields shard batches"),
        };

        queue.push(EgressItem::Shards(
            7,
            vec![test_video_shard(1, 10, true, half)],
            Instant::now(),
        ));
        assert_eq!(queue.total_bytes(), half);
        let popped = queue.try_pop().expect("track 1 popped into egress pending");
        assert_eq!(shard_bytes(&popped), half);
        assert_eq!(
            queue.total_bytes(),
            half,
            "a popped frame keeps its in-flight reservation"
        );

        // Another track may fill the remaining half of the unified queue + in-flight budget.
        queue.push(EgressItem::Shards(
            7,
            vec![test_video_shard(2, 20, true, half)],
            Instant::now(),
        ));
        assert_eq!(queue.total_bytes(), MAX_QUEUED_VIDEO_BYTES);

        queue.push(EgressItem::Shards(
            7,
            vec![test_video_shard(3, 30, true, 1)],
            Instant::now(),
        ));
        assert!(
            media.take_recovery_request(3),
            "a frame exceeding queue + in-flight bytes must request recovery"
        );
        assert_eq!(queue.total_bytes(), MAX_QUEUED_VIDEO_BYTES);

        let second = queue.try_pop().expect("track 2 still queued");
        assert_eq!(shard_bytes(&second), half);
        // Both half-size frames are now in flight; the queue budget is fully reserved.
        assert_eq!(queue.total_bytes(), MAX_QUEUED_VIDEO_BYTES);
        queue.push(EgressItem::Shards(
            7,
            vec![test_video_shard(3, 31, true, 1)],
            Instant::now(),
        ));
        assert!(media.take_recovery_request(3));
        assert_eq!(queue.total_bytes(), MAX_QUEUED_VIDEO_BYTES);

        // Requeueing a popped frame with its existing reservation does not double count.
        queue.requeue_reserved(second, half);
        assert_eq!(
            queue.total_bytes(),
            MAX_QUEUED_VIDEO_BYTES,
            "requeue must move the existing reservation back into the slot"
        );
        let second_again = queue.try_pop().expect("requeued track 2");
        assert_eq!(shard_bytes(&second_again), half);
        assert_eq!(queue.total_bytes(), MAX_QUEUED_VIDEO_BYTES);

        // Finishing one in-flight frame frees exactly its bytes for new queued frames.
        queue.release_inflight(half);
        assert_eq!(queue.total_bytes(), half);
        queue.push(EgressItem::Shards(
            7,
            vec![test_video_shard(3, 32, true, 1)],
            Instant::now(),
        ));
        assert!(!media.take_recovery_request(3));
        assert_eq!(queue.total_bytes(), half + 1);
        queue.release_inflight(half);
        assert_eq!(queue.total_bytes(), 1);

        let third = queue.try_pop().expect("track 3 queued");
        assert_eq!(shard_bytes(&third), 1);
        assert_eq!(queue.total_bytes(), 1);
        queue.release_inflight(1);
        assert_eq!(queue.total_bytes(), 0);
        assert!(queue.try_pop().is_none());
    }

    fn test_track_frame(track_id: u16, frame_id: u32, bitstream_len: usize) -> TrackFrame {
        TrackFrame {
            track_id,
            frame: EncodedFrameOutput {
                substream_id: 0,
                frame_id,
                is_keyframe: true,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag: 0,
                capture_pts_us: u64::from(frame_id) * 1_000,
                bitstream: vec![track_id as u8; bitstream_len].into(),
            },
        }
    }

    #[tokio::test]
    async fn egress_rotates_dual_track_keyframes_without_dropping_or_delaying_track_b() {
        let TestTransportPair {
            host,
            client,
            client_addr,
        } = test_transport_pair(0xE115, "dual-queue-host", "dual-queue-client");
        host.set_direct_peer(client_addr, TransportTier::LanDirect);
        let (control_tx, _retransmit_tx, media_queue, egress_task) = spawn_test_egress_task(&host);
        let config = |track_id: u16, target_id: u64| {
            ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
                track_id,
                target_id,
                codec: prismadesk_proto::VideoCodec::H264,
                chroma: prismadesk_proto::ChromaFormat::Yuv420,
                bit_depth: prismadesk_proto::ColorBitDepth::Bit8Sdr,
                quality_mode: prismadesk_proto::EncodeQualityMode::AdaptiveWan,
                width: 640,
                height: 360,
                target_fps: 60,
                max_bitrate_kbps: 4_000,
                intra_refresh: false,
            })
        };
        control_tx
            .send(EgressItem::Control(config(1, 0)))
            .expect("queue track 1 config");
        control_tx
            .send(EgressItem::Control(config(2, 1)))
            .expect("queue track 2 config");
        let track_a = packetize_media_tick(&RawMediaTick {
            frames: vec![test_track_frame(1, 100, 40_000)],
            ..RawMediaTick::default()
        })
        .expect("packetize track A keyframe");
        let track_b = packetize_media_tick(&RawMediaTick {
            frames: vec![test_track_frame(2, 200, 3_000)],
            ..RawMediaTick::default()
        })
        .expect("packetize track B keyframe");
        let track_a_total = track_a.len();
        let track_b_total = track_b.len();
        assert!(
            track_a_total > 16,
            "track A must span multiple egress bursts: {track_a_total}"
        );
        assert!(
            track_b_total <= 8,
            "track B must fit within one rotation slice: {track_b_total}"
        );
        media_queue.push(EgressItem::Shards(0, track_a, Instant::now()));
        media_queue.push(EgressItem::Shards(0, track_b, Instant::now()));

        let mut track_a_indices = BTreeSet::new();
        let mut track_b_indices = BTreeSet::new();
        let mut a_events = 0_usize;
        let mut b_events = 0_usize;
        let mut a_before_first_b = None;
        let mut a_before_b_complete = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while track_a_indices.len() < track_a_total || track_b_indices.len() < track_b_total {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let event = tokio::time::timeout(remaining, client.recv_event()).await;
            let Ok(Ok(event)) = event else {
                break;
            };
            if let InboundMediaEvent::VideoShard { shard_header, .. } = event {
                match shard_header.track_id {
                    1 => {
                        a_events += 1;
                        track_a_indices.insert(shard_header.shard_index);
                    }
                    2 => {
                        if b_events == 0 {
                            a_before_first_b = Some(a_events);
                        }
                        b_events += 1;
                        track_b_indices.insert(shard_header.shard_index);
                        if b_events == track_b_total && a_before_b_complete.is_none() {
                            a_before_b_complete = Some(a_events);
                        }
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(
            track_a_indices,
            (0..track_a_total as u16).collect::<BTreeSet<_>>(),
            "track A keyframe must not lose or duplicate shards"
        );
        assert_eq!(
            track_b_indices,
            (0..track_b_total as u16).collect::<BTreeSet<_>>(),
            "track B keyframe must not be dropped"
        );
        let a_before_first_b = a_before_first_b.expect("track B shards must arrive");
        assert!(
            a_before_first_b <= 8,
            "track B waited for {a_before_first_b} track A shards"
        );
        assert!(
            a_before_first_b > 0,
            "track A should begin before track B rotates in"
        );
        let a_before_b_complete = a_before_b_complete.expect("track B must complete");
        assert!(
            a_before_b_complete < track_a_total,
            "track B must complete before the long track A burst finishes"
        );
        egress_task.abort();
        let _ = egress_task.await;
    }

    #[test]
    fn e10_encode_failure_alternating_with_empty_polls_exhausts_failure_budget() {
        let (mut engine, track_id, calls) =
            scripted_single_track_engine(ScriptedCaptureResult::AlternatingFrameAndNoFrame);
        let config = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(TimedOutEncoder {
            config,
            attempts: Arc::clone(&encode_attempts),
        });

        for failure in 1..MAX_MEDIA_FAILURES {
            // Odd poll: a real captured frame fails to encode.
            let raw = engine
                .capture_and_encode_video_only()
                .unwrap_or_else(|err| {
                    panic!("failure {failure} must stay below budget: {err}")
                });
            assert!(raw.frames.is_empty());
            let health = &engine.tracks[&track_id].health;
            assert_eq!(health.consecutive_failures, failure);
            assert_eq!(health.failures, u64::from(failure));
            assert_eq!(health.attempts, u64::from(failure * 2 - 1));
            assert_eq!(
                encode_attempts.load(Ordering::Relaxed),
                u64::from(failure)
            );
            let last_error = health.last_error.clone().expect("failure records its reason");
            assert!(
                last_error.contains("simulated encoder timeout"),
                "{last_error}"
            );
            assert!(!health.quarantined && !health.terminal);

            // Even poll: an empty poll counts as a timed attempt but preserves the failure streak.
            let empty = engine
                .capture_and_encode_video_only()
                .expect("empty poll stays non-fatal");
            assert!(empty.frames.is_empty());
            let health = &engine.tracks[&track_id].health;
            assert_eq!(
                health.consecutive_failures, failure,
                "empty poll must not clear the failure budget"
            );
            assert_eq!(health.failures, u64::from(failure));
            assert_eq!(health.attempts, u64::from(failure * 2));
            assert_eq!(
                encode_attempts.load(Ordering::Relaxed),
                u64::from(failure)
            );
            assert_eq!(health.last_error.as_deref(), Some(last_error.as_str()));
            assert!(!health.quarantined && !health.terminal);
        }
        assert_eq!(
            calls.load(Ordering::Relaxed),
            u64::from((MAX_MEDIA_FAILURES - 1) * 2)
        );
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES - 1)
        );
        assert!(engine.take_pending_track_configs().is_empty());

        match engine.capture_and_encode_video_only() {
            Err(HostError::AllVideoTracksFailed(detail)) => {
                assert!(
                    detail.contains("simulated encoder timeout"),
                    "{detail}"
                );
            }
            other => panic!("expected AllVideoTracksFailed at budget exhaustion, got {other:?}"),
        }
        let health = &engine.tracks[&track_id].health;
        assert_eq!(health.consecutive_failures, MAX_MEDIA_FAILURES);
        assert_eq!(health.failures, u64::from(MAX_MEDIA_FAILURES));
        assert_eq!(health.attempts, u64::from(MAX_MEDIA_FAILURES * 2 - 1));
        assert_eq!(
            encode_attempts.load(Ordering::Relaxed),
            u64::from(MAX_MEDIA_FAILURES)
        );
        assert!(health.quarantined && !health.terminal);
        assert!(matches!(
            engine.take_pending_track_configs().as_slice(),
            [ControlMessage::RemoveVideoTrack { track_id: removed }] if *removed == track_id
        ));
        let exhausted_calls = u64::from(MAX_MEDIA_FAILURES * 2 - 1);
        assert_eq!(calls.load(Ordering::Relaxed), exhausted_calls);
        assert!(matches!(
            engine.capture_and_encode_video_only(),
            Err(HostError::AllVideoTracksFailed(_))
        ));
        assert_eq!(
            calls.load(Ordering::Relaxed),
            exhausted_calls,
            "a quarantined track must not be polled again"
        );
    }

    #[test]
    fn recovery_incomplete_attempts_reset_on_explicit_reconfigure_and_invalidation() {
        let (mut engine, track_id, _) =
            scripted_single_track_engine(ScriptedCaptureResult::AlwaysFrame);
        let config = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config.clone(),
                Arc::clone(&force_requests),
                Arc::clone(&encode_attempts),
            )
            .with_last_frame_id(1)
            .with_stuck_recovery(StuckRecoveryMode::Predicted),
        );
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id },
            ))
            .expect("request keyframe");
        for tick in 1..MAX_INCOMPLETE_RECOVERY_ATTEMPTS {
            engine
                .capture_and_encode_video_only()
                .unwrap_or_else(|err| {
                    panic!(
                        "tick {tick}: incomplete recovery below the bound must stay non-fatal: {err}"
                    )
                });
            assert_eq!(engine.tracks[&track_id].incomplete_recovery_attempts, tick);
        }
        let track_cfg = VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: config.codec,
            chroma: config.chroma,
            bit_depth: config.bit_depth,
            quality_mode: config.quality_mode,
            width: config.width,
            height: config.height,
            target_fps: config.target_fps,
            max_bitrate_kbps: config.max_bitrate_kbps,
            intra_refresh: config.intra_refresh,
        };
        engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("explicit reconfigure must succeed");
        {
            let track = &engine.tracks[&track_id];
            assert_eq!(
                track.incomplete_recovery_attempts, 0,
                "reconfigure must reset the incomplete-recovery budget"
            );
            assert!(
                track.recovery_pending,
                "reconfigure must fence the track until a fresh keyframe arrives"
            );
            assert!(!track.health.quarantined && !track.health.terminal);
        }

        for tick in 1..MAX_INCOMPLETE_RECOVERY_ATTEMPTS {
            let raw = engine
                .capture_and_encode_video_only()
                .unwrap_or_else(|err| {
                    panic!(
                        "fresh tick {tick}: reconfigured track must allow a full recovery budget: {err}"
                    )
                });
            assert!(raw.frames.is_empty());
            let track = &engine.tracks[&track_id];
            assert_eq!(track.incomplete_recovery_attempts, tick);
            assert!(!track.health.terminal && !track.health.quarantined);
        }
        let terminal = match engine.capture_and_encode_video_only() {
            Ok(_) => panic!("the eighth fresh incomplete output must terminate the track"),
            Err(err) => err,
        };
        assert!(matches!(terminal, HostError::AllVideoTracksFailed(_)));
        assert!(engine.tracks[&track_id].health.terminal);
        assert_eq!(
            engine.tracks[&track_id].incomplete_recovery_attempts, 0,
            "terminal recovery invalidates media state, resetting the counter for the terminal track too"
        );

        engine.invalidate_media_state();
        let track = &engine.tracks[&track_id];
        assert!(
            track.health.terminal,
            "invalidation must not resurrect a terminal track"
        );
        assert_eq!(
            track.incomplete_recovery_attempts, 0,
            "invalidation keeps the terminal track counter reset"
        );
    }

    #[test]
    fn recovery_quarantine_lift_resets_stale_incomplete_attempts() {
        let (mut engine, track_id, _) =
            scripted_single_track_engine(ScriptedCaptureResult::AlwaysFrame);
        let config = engine
            .track_encoder(track_id)
            .expect("track")
            .config()
            .clone();
        let force_requests = Arc::new(AtomicU64::new(0));
        let encode_attempts = Arc::new(AtomicU64::new(0));
        engine.tracks.get_mut(&track_id).expect("track").encoder = Box::new(
            ScriptedRecoveryEncoder::new(
                config.clone(),
                force_requests,
                encode_attempts,
            )
            .with_last_frame_id(1)
            .with_stuck_recovery(StuckRecoveryMode::Predicted),
        );
        {
            let track = engine.tracks.get_mut(&track_id).expect("track");
            track.health.quarantined = true;
            track.incomplete_recovery_attempts = MAX_INCOMPLETE_RECOVERY_ATTEMPTS;
            track.recovery_pending = true;
            track.keyframe_requested = true;
        }
        let track_cfg = VideoTrackConfig {
            track_id,
            target_id: engine.tracks[&track_id].display_id as u64,
            codec: config.codec,
            chroma: config.chroma,
            bit_depth: config.bit_depth,
            quality_mode: config.quality_mode,
            width: config.width,
            height: config.height,
            target_fps: config.target_fps,
            max_bitrate_kbps: config.max_bitrate_kbps,
            intra_refresh: config.intra_refresh,
        };
        engine
            .handle_control_message(ControlMessage::ConfigureVideoTrack(track_cfg))
            .expect("reconfigure that lifts quarantine must succeed");
        {
            let track = &engine.tracks[&track_id];
            assert!(!track.health.quarantined && !track.health.terminal);
            assert_eq!(
                track.incomplete_recovery_attempts, 0,
                "lifting quarantine must clear stale incomplete-recovery attempts"
            );
            assert!(track.recovery_pending);
        }
        let raw = engine
            .capture_and_encode_video_only()
            .expect("first incomplete output after lifting quarantine must not terminate the track");
        assert!(raw.frames.is_empty());
        let track = &engine.tracks[&track_id];
        assert_eq!(track.incomplete_recovery_attempts, 1);
        assert!(!track.health.terminal && !track.health.quarantined);
        assert!(track.recovery_pending);
    }

    #[tokio::test]
    async fn e06_reclaimed_idd_create_tombstones_output_and_filters_replayed_ghost() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE072, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;

        let create_result = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
        )
        .await;
        assert!(
            create_result.is_err(),
            "a created output reclaimed by validation must fail the standalone create: {create_result:?}"
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                guard.excluded_display_ids.contains(&100),
                "a controller-confirmed create reclaimed by revalidation must be tombstoned"
            );
            assert!(guard.virtual_display.find_display(100).is_none());
            assert!(!guard.tracks.values().any(|track| track.display_id == 100));
        }

        // Simulate the OS later enumerating the reclaimed output as a ghost.
        {
            let mut state = refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    hotplug_virtual_descriptor(100, 640, 0, 1280, 720),
                ],
                privacy_blank_screen: false,
            };
        }
        {
            let mut guard = engine.lock();
            let mut ghost_topology = guard.virtual_display.topology().clone();
            ghost_topology
                .displays
                .push(hotplug_virtual_descriptor(100, 640, 0, 1280, 720));
            guard.virtual_display.commit_display_topology(ghost_topology);
        }
        let reconcile_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 92,
                displays: vec![
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: true,
                    },
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: 640,
                        desktop_y: 0,
                        width: 1280,
                        height: 720,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: false,
                    },
                ],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("reconcile with replayed reclaimed ghost");
        let report = reconcile_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("mapping report");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(
            report.entries[0]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(0)
        );
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(
            report.entries[1]
                .detail
                .contains("excluded removed host output"),
            "{}",
            report.entries[1].detail
        );
        assert!(!report.entries.iter().any(|entry| entry
            .applied
            .as_ref()
            .is_some_and(|display| display.display_id == 100)));
        let topology = reconcile_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                    topology,
                )) => Some(topology),
                _ => None,
            })
            .expect("filtered topology broadcast");
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        {
            let guard = engine.lock();
            assert_eq!(guard.mapped_display_ids, Some(vec![0]));
            assert!(guard.excluded_display_ids.contains(&100));
            assert!(guard.owned_virtual_display_ids.contains(&100));
        }
        lifecycle.abort();
    }

    #[test]
    fn e06_reclaimed_seamless_sandbox_sync_launch_clears_display_id_and_tombstones() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE073, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        engine.seamless = SeamlessAppController::new().with_dry_run(true);
        let actions = engine
            .handle_control_message(ControlMessage::SeamlessCommand(
                SeamlessClientCommand::LaunchApp {
                    app_id: "reclaimed-sandbox-sync".into(),
                    override_path: Some("C:/prismadesk-nonexistent/missing-app.exe".into()),
                    args: Vec::new(),
                    initial_viewport: None,
                    use_virtual_display_sandbox: true,
                    isolate_process_audio: false,
                },
            ))
            .expect("seamless sandbox launch handled");
        let launch_event = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::SeamlessEvent(event)) => {
                    Some(event)
                }
                _ => None,
            })
            .expect("seamless launch event");
        assert!(
            matches!(
                launch_event,
                SeamlessWindowEvent::AppLaunchSucceeded {
                    app_id,
                    sandbox_display_id: None,
                    ..
                } if app_id == "reclaimed-sandbox-sync"
            ),
            "client must not receive the reclaimed sandbox display ID: {launch_event:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                    SeamlessWindowEvent::AppLaunchSucceeded {
                        sandbox_display_id: Some(_),
                        ..
                    }
                ))
            )),
            "no launch event may advertise a reclaimed sandbox ID: {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(_))
            )),
            "seamless sandbox launch keeps its existing wire behavior"
        );
        assert!(engine.owned_virtual_display_ids.contains(&100));
        assert!(
            engine.excluded_display_ids.contains(&100),
            "a reclaimed seamless sandbox display must be tombstoned"
        );
        assert!(engine.virtual_display.find_display(100).is_none());
    }

    #[tokio::test]
    async fn e06_reclaimed_seamless_sandbox_async_launch_clears_display_id_and_tombstones() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE074, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        engine.seamless = SeamlessAppController::new().with_dry_run(true);
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::SeamlessCommand(SeamlessClientCommand::LaunchApp {
                app_id: "reclaimed-sandbox-async".into(),
                override_path: Some("C:/prismadesk-nonexistent/missing-app.exe".into()),
                args: Vec::new(),
                initial_viewport: None,
                use_virtual_display_sandbox: true,
                isolate_process_audio: false,
            }),
        )
        .await
        .expect("seamless sandbox launch handled");
        let launch_event = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::SeamlessEvent(event)) => {
                    Some(event)
                }
                _ => None,
            })
            .expect("seamless launch event");
        assert!(
            matches!(
                launch_event,
                SeamlessWindowEvent::AppLaunchSucceeded {
                    app_id,
                    sandbox_display_id: None,
                    ..
                } if app_id == "reclaimed-sandbox-async"
            ),
            "client must not receive the reclaimed sandbox display ID: {launch_event:?}"
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                guard.excluded_display_ids.contains(&100),
                "a reclaimed seamless sandbox display must be tombstoned"
            );
            assert!(guard.virtual_display.find_display(100).is_none());
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_idd_refresh_attempt_timeout_fails_command_and_control_loop_keeps_running() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, entered_rx, release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE075, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        {
            let mut state = refresh_state.lock();
            state.fail = true;
            state.block_first = true;
        }
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let started = Instant::now();
        let create_task = {
            let engine = Arc::clone(&engine);
            let capture_handle = Arc::clone(&capture_handle);
            let lifecycle = lifecycle.clone();
            tokio::spawn(async move {
                process_inbound_control_off_lock(
                    &engine,
                    &capture_handle,
                    &lifecycle,
                    peer,
                    ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                        width: 1280,
                        height: 720,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        hdr: false,
                        for_seamless_sandbox: false,
                    }),
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(1), entered_rx)
            .await
            .expect("blocked IDD refresh must start")
            .expect("refresh entered");
        assert!(
            IDD_REFRESH_WORST_CASE <= Duration::from_millis(2500),
            "the documented worst-case IDD budget must stay within 2.5 seconds"
        );
        let result = tokio::time::timeout(
            IDD_REFRESH_WORST_CASE + Duration::from_secs(2),
            create_task,
        )
        .await
        .expect("a hung refresh attempt must time out instead of stalling the control task")
        .expect("create task join");
        assert!(
            result.is_err(),
            "timed-out refresh must finish through the IDD failure path: {result:?}"
        );
        assert!(
            started.elapsed() >= IDD_REFRESH_ATTEMPT_TIMEOUT,
            "the command must spend at least one attempt timeout before failing"
        );
        assert!(
            started.elapsed() < IDD_REFRESH_WORST_CASE + Duration::from_secs(1),
            "the total refresh/validation budget must stay bounded: {:?}",
            started.elapsed()
        );
        assert!(
            capture_handle.try_lock().is_none(),
            "the timed-out blocking refresh still owns capture until it returns"
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                guard.excluded_display_ids.contains(&100),
                "a create reclaimed after refresh timeout must still be tombstoned"
            );
            assert!(guard.virtual_display.find_display(100).is_none());
        }

        let ping_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::Ping {
                client_send_us: 0xE075,
            },
        )
        .await
        .expect("control loop must keep handling messages after a refresh timeout");
        assert!(ping_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 0xE075,
                ..
            })
        )));

        release_tx.send(()).expect("release blocked refresh");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if capture_handle.try_lock().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("blocked refresh must release capture after release");
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_deferred_authenticate_waits_behind_idd_command_and_reports_updated_topology() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let state = Arc::new(Mutex::new(SequencedRefreshState {
            topology: initial.clone(),
            queued: VecDeque::new(),
            refresh_calls: 0,
        }));
        let gpu = GpuCapabilityProfile::rtx_5070_ti();
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: None,
                dry_run_power: true,
                ..HostConfig::default()
            },
            Box::new(SequencedRefreshCapture {
                state: Arc::clone(&state),
            }),
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            gpu,
            None,
        )
        .expect("sequenced refresh synthetic engine");
        authenticate_passwordless_engine(&mut engine, 0xE076, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let held = capture_handle.lock();

        let deferred_create = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
        )
        .await
        .expect("defer create while capture is held");
        assert!(deferred_create.is_empty());

        let queued_reauth = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::Authenticate {
                device_id: "e06-reauth-client".into(),
                password_proof_sha256: [0; 32],
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            },
        )
        .await
        .expect("queue re-authentication behind deferred IDD command");
        assert!(
            queued_reauth.is_empty(),
            "re-authentication must not be processed ahead of a deferred IDD command: {queued_reauth:?}"
        );
        {
            let guard = engine.lock();
            let deferred: Vec<_> = guard
                .deferred_control
                .iter()
                .map(|deferred| deferred.message.clone())
                .collect();
            assert_eq!(deferred.len(), 2);
            assert!(matches!(
                deferred[0],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor { .. })
            ));
            assert!(matches!(deferred[1], ControlMessage::Authenticate { .. }));
            assert_eq!(
                guard
                    .deferred_control
                    .back()
                    .expect("queued Authenticate")
                    .auth_peer_source,
                peer
            );
            assert!(
                guard.virtual_display.find_display(100).is_none(),
                "the deferred create must not have executed yet"
            );
        }

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        let created_generation = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), virtual_100],
            privacy_blank_screen: false,
        };
        state
            .lock()
            .queued
            .extend([created_generation.clone(), created_generation]);
        drop(held);
        let drain_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::Ping {
                client_send_us: 0xE076,
            },
        )
        .await
        .expect("drain deferred IDD command and re-authentication");
        let topology_index = drain_actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                        if topology
                            .displays
                            .iter()
                            .any(|display| display.display_id == 100)
                )
            })
            .expect("deferred create topology update");
        let auth_result_index = drain_actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::AuthResult {
                        accepted: true,
                        topology: Some(topology),
                        ..
                    }) if topology
                        .displays
                        .iter()
                        .any(|display| display.display_id == 100)
                )
            })
            .expect("re-authentication must report the post-command topology");
        assert!(
            topology_index < auth_result_index,
            "the deferred IDD command must complete before re-authentication: {drain_actions:?}"
        );
        assert!(drain_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 0xE076,
                ..
            })
        )));
        {
            let guard = engine.lock();
            assert!(guard.deferred_control.is_empty());
            assert!(guard.virtual_display.find_display(100).is_some());
        }
        assert_eq!(
            state.lock().refresh_calls,
            2,
            "the deferred create must refresh once plus one final read-back and re-authentication must not refresh"
        );
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_owned_idd_capture_bind_failure_on_reconcile_is_not_tombstoned_and_rebinds() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE081, vec![0]);
        let created = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: false,
                },
            ))
            .expect("synthetic owned monitor");
        assert!(engine.owned_virtual_display_ids.contains(&100));
        assert!(created.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology.displays.iter().any(|display| display.display_id == 100)
        )));

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    virtual_100,
                ],
                privacy_blank_screen: false,
            };
            state.complete = true;
            state.reconfigure_fail_ids = BTreeSet::from([100]);
        }
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;

        let reconcile_specs = || {
            vec![
                prismadesk_proto::ClientMonitorSpec {
                    display_index: 0,
                    desktop_x: 0,
                    desktop_y: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                    is_primary: true,
                },
                prismadesk_proto::ClientMonitorSpec {
                    display_index: 1,
                    desktop_x: 640,
                    desktop_y: 0,
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    is_primary: false,
                },
            ]
        };

        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 810,
                displays: reconcile_specs(),
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("reconcile with capture binding failure");
        let report = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("mapping report");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(
            report.entries[1].detail.contains("capture binding failed"),
            "{}",
            report.entries[1].detail
        );
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology)
                }
                _ => None,
            })
            .expect("topology broadcast");
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "a capture binding failure is not removal evidence"
            );
        }

        // Clear the binding failure and shrink the legacy match to the physical display: the
        // refreshed topology still contains owned 100 and must re-advertise it without tombstone.
        refresh_state.lock().reconfigure_fail_ids.clear();
        let match_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("legacy match rebinds owned output");
        let rebound = match_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology)
                }
                _ => None,
            })
            .expect("rebound topology");
        assert!(
            rebound
                .displays
                .iter()
                .any(|display| display.display_id == 100),
            "owned output must be re-advertised after binding recovers: {rebound:?}"
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_some());
        }

        // A later reconcile now succeeds for entry 1 and applies owned 100.
        let final_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 811,
                displays: reconcile_specs(),
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("reconcile after rebinding");
        let final_report = final_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("final mapping report");
        assert_eq!(final_report.entries.len(), 2);
        assert_ne!(final_report.entries[1].status, DisplayMappingStatus::Failed);
        assert_eq!(
            final_report.entries[1]
                .applied
                .as_ref()
                .map(|display| display.display_id),
            Some(100)
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_some());
        }
        lifecycle.abort();
    }

    struct HiddenOwnedIddFixture {
        engine: Arc<Mutex<HostSessionEngine>>,
        refresh_state: Arc<Mutex<ControlledRefreshState>>,
        lifecycle: AudioLifecycle,
        capture_handle: Arc<Mutex<Box<dyn FrameCaptureBackend>>>,
        command_log: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    async fn hidden_owned_idd_fixture(session_id: u64) -> HiddenOwnedIddFixture {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, session_id, vec![0]);
        engine
            .handle_control_message(deferred_create_message(1280, 720))
            .expect("synthetic owned monitor");
        assert!(engine.owned_virtual_display_ids.contains(&100));
        let command_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        engine
            .virtual_display
            .install_command_log(Arc::clone(&command_log));
        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    virtual_100,
                ],
                privacy_blank_screen: false,
            };
            state.complete = true;
            state.reconfigure_fail_ids = BTreeSet::from([100]);
        }
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 820,
                displays: vec![
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: true,
                    },
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: 640,
                        desktop_y: 0,
                        width: 1280,
                        height: 720,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        is_primary: false,
                    },
                ],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("reconcile hiding owned output");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(guard.virtual_display.owns_display(100));
            assert!(
                guard.virtual_display.find_display(100).is_none(),
                "owned 100 must be hidden from the advertised topology"
            );
        }
        HiddenOwnedIddFixture {
            engine,
            refresh_state,
            lifecycle,
            capture_handle,
            command_log,
        }
    }

    fn command_op_ids(entries: &[serde_json::Value], op: &str) -> Vec<u64> {
        entries
            .iter()
            .filter(|entry| entry.get("op").and_then(|value| value.as_str()) == Some(op))
            .filter_map(|entry| entry.get("display_id").and_then(|value| value.as_u64()))
            .collect()
    }

    #[tokio::test]
    async fn e06_hidden_owned_idd_resize_uses_resize_owned_without_terminating_session() {
        let fixture = hidden_owned_idd_fixture(0xE08B).await;
        let actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            }),
        )
        .await
        .expect("hidden owned resize must not terminate the session");
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
                | SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    ..
                })
        )));
        {
            let guard = fixture.engine.lock();
            assert!(guard.virtual_display.owns_display(100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "resize must not fabricate removal evidence"
            );
            assert!(guard.virtual_display.find_display(100).is_none());
        }
        let entries = fixture.command_log.lock().expect("command log lock").clone();
        assert_eq!(command_op_ids(&entries, "resize_owned"), vec![100]);
        assert!(
            command_op_ids(&entries, "resize").is_empty(),
            "hidden owned resize must not use the non-owned resize op"
        );
        let resize = entries
            .iter()
            .find(|entry| {
                entry.get("op").and_then(|value| value.as_str()) == Some("resize_owned")
            })
            .expect("resize_owned payload");
        assert_eq!(resize.get("width").and_then(|value| value.as_u64()), Some(800));
        assert_eq!(resize.get("height").and_then(|value| value.as_u64()), Some(600));
        assert!(resize.get("owner_token").and_then(|value| value.as_str()).is_some());
        fixture.lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_hidden_owned_idd_remove_uses_remove_owned_tombstones_and_stays_hidden() {
        let fixture = hidden_owned_idd_fixture(0xE08C).await;
        let actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::RemoveMonitor {
                display_id: 100,
            }),
        )
        .await
        .expect("hidden owned remove");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        let entries = fixture.command_log.lock().expect("command log lock").clone();
        assert_eq!(command_op_ids(&entries, "remove_owned"), vec![100]);
        {
            let guard = fixture.engine.lock();
            assert!(
                !guard.virtual_display.owns_display(100),
                "confirmed remove must release controller ownership"
            );
            assert!(guard.virtual_display.session_owned_display_ids().is_empty());
            assert!(
                guard.excluded_display_ids.contains(&100),
                "confirmed remove of a hidden owned output must establish a tombstone"
            );
            assert!(guard.virtual_display.find_display(100).is_none());
        }

        // A later successful refresh after the OS output disappears must not re-advertise the
        // tombstoned ID even when capture binding would succeed again.
        {
            let mut state = fixture.refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
                privacy_blank_screen: false,
            };
            state.complete = true;
            state.reconfigure_fail_ids.clear();
        }
        let follow_up = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("follow-up refresh after hidden remove");
        assert!(follow_up.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        assert!(!follow_up.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        assert!(fixture
            .engine
            .lock()
            .excluded_display_ids
            .contains(&100));
        fixture.lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_hidden_owned_idd_tombstones_only_on_complete_os_absence() {
        let fixture = hidden_owned_idd_fixture(0xE08D).await;
        // OS no longer enumerates 100, but the snapshot is incomplete: no tombstone yet.
        {
            let mut state = fixture.refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
                privacy_blank_screen: false,
            };
            state.complete = false;
            state.reconfigure_fail_ids.clear();
        }
        let incomplete = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("incomplete OS absence refresh");
        assert!(incomplete.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        {
            let guard = fixture.engine.lock();
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "incomplete OS absence must not tombstone a hidden owned output"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
        }

        // The same absence in a complete OS snapshot is positive evidence for the tombstone.
        fixture.refresh_state.lock().complete = true;
        let complete = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("complete OS absence refresh");
        assert!(complete.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        {
            let guard = fixture.engine.lock();
            assert!(
                guard.excluded_display_ids.contains(&100),
                "complete OS snapshot without hidden owned output must tombstone it"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
        }
        fixture.lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_hidden_owned_idd_unconfirmed_remove_does_not_tombstone_immediately() {
        let fixture = hidden_owned_idd_fixture(0xE08E).await;
        fixture
            .engine
            .lock()
            .virtual_display
            .push_forced_idd_outcome(crate::idd_client::IddCommandOutcome::WrittenUnverified(
                "remove timeout".into(),
            ));
        let actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::RemoveMonitor {
                display_id: 100,
            }),
        )
        .await
        .expect("unconfirmed hidden owned remove stays harmless");
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        let entries = fixture.command_log.lock().expect("command log lock").clone();
        assert_eq!(command_op_ids(&entries, "remove_owned"), vec![100]);
        {
            let guard = fixture.engine.lock();
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "an unconfirmed remove must keep RemovalPending instead of tombstoning"
            );
            assert!(
                guard.virtual_display.owns_display(100),
                "controller ownership remains pending until confirmation or disappearance"
            );
            assert!(guard.virtual_display.find_display(100).is_none());
        }

        // Once a complete OS snapshot proves the output disappeared, ownership is released and
        // the hidden owned ID is tombstoned.
        {
            let mut state = fixture.refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
                privacy_blank_screen: false,
            };
            state.complete = true;
            state.reconfigure_fail_ids.clear();
        }
        let absent = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("complete disappearance after unconfirmed remove");
        assert!(!absent.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        {
            let guard = fixture.engine.lock();
            assert!(!guard.virtual_display.owns_display(100));
            assert!(guard.excluded_display_ids.contains(&100));
        }
        fixture.lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_removal_pending_owned_idd_stays_hidden_after_later_idd_refresh() {
        let fixture = hidden_owned_idd_fixture(0xE090).await;
        // The OS keeps enumerating owned 100 for the whole scenario.
        assert!(fixture
            .refresh_state
            .lock()
            .topology
            .displays
            .iter()
            .any(|display| display.display_id == 100));

        fixture
            .engine
            .lock()
            .virtual_display
            .push_forced_idd_outcome(crate::idd_client::IddCommandOutcome::WrittenUnverified(
                "remove timeout".into(),
            ));
        let remove_actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::RemoveMonitor {
                display_id: 100,
            }),
        )
        .await
        .expect("unconfirmed hidden owned remove stays harmless");
        assert!(!remove_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        assert!(remove_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        {
            let guard = fixture.engine.lock();
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "an unconfirmed remove keeps RemovalPending instead of tombstoning"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.virtual_display.owns_display(100));
            assert!(guard.virtual_display.find_display(100).is_none());
        }

        // A later IDD command refreshes against the same OS generation, which still enumerates
        // 100; the removal-pending output must stay out of the broadcast and input topology.
        assert!(fixture
            .refresh_state
            .lock()
            .topology
            .displays
            .iter()
            .any(|display| display.display_id == 100));
        let refresh_actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("later IDD command refreshing against an OS that still enumerates 100");
        assert!(!refresh_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        let topology = refresh_actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology)
                }
                _ => None,
            })
            .expect("later IDD command topology broadcast");
        assert!(
            topology
                .displays
                .iter()
                .any(|display| display.display_id == 0),
            "the physical display stays advertised: {topology:?}"
        );
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "a RemovalPending owned output must not revive after a later IDD refresh: {topology:?}"
        );
        {
            let guard = fixture.engine.lock();
            assert!(guard.virtual_display.owns_display(100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "the OS still enumerates 100, so no removal evidence exists"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                guard.virtual_display.find_display(100).is_none(),
                "the committed controller topology must stay hidden"
            );
            assert!(
                !guard.tracks.values().any(|track| track.display_id == 100),
                "no video track may be created for a removal-pending output"
            );
        }
        fixture.lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_incomplete_snapshot_absent_removal_pending_keeps_ownership_and_stays_hidden() {
        let fixture = hidden_owned_idd_fixture(0xE094).await;
        // An unconfirmed remove leaves owned 100 as RemovalPending while the OS still enumerates it.
        fixture
            .engine
            .lock()
            .virtual_display
            .push_forced_idd_outcome(crate::idd_client::IddCommandOutcome::WrittenUnverified(
                "remove timeout".into(),
            ));
        let remove_actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::RemoveMonitor {
                display_id: 100,
            }),
        )
        .await
        .expect("unconfirmed hidden owned remove stays harmless");
        assert!(!remove_actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        {
            let guard = fixture.engine.lock();
            assert!(guard.virtual_display.owns_display(100));
            assert!(guard.virtual_display.find_display(100).is_none());
        }

        // The OS snapshot becomes incomplete and skips owned 100 (for example because its identity
        // could not be resolved). Two identical incomplete read-backs must not release ownership,
        // identity or pending cleanup state, and must not tombstone the owned output.
        {
            let mut state = fixture.refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
                privacy_blank_screen: false,
            };
            state.complete = false;
            state.reconfigure_fail_ids.clear();
        }
        for round in 0..2 {
            let actions = process_inbound_control_off_lock(
                &fixture.engine,
                &fixture.capture_handle,
                &fixture.lifecycle,
                AuthPeerSource::SharedOrUnknown,
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                    specs: vec![prismadesk_proto::ClientDisplaySpec {
                        display_index: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                    }],
                    restore_on_disconnect: true,
                }),
            )
            .await
            .unwrap_or_else(|err| {
                panic!("incomplete absence refresh round {round} failed: {err:?}")
            });
            assert!(!actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::CloseSession
            )));
            let topology = actions
                .iter()
                .find_map(|action| match action {
                    SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(
                        topology,
                    )) => Some(topology),
                    _ => None,
                })
                .expect("incomplete absence topology broadcast");
            assert!(topology
                .displays
                .iter()
                .any(|display| display.display_id == 0));
            assert!(topology
                .displays
                .iter()
                .all(|display| display.display_id != 100));
            let guard = fixture.engine.lock();
            assert!(
                guard.virtual_display.owns_display(100),
                "incomplete absence must keep RemovalPending ownership (round {round})"
            );
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "incomplete absence must not tombstone the removal-pending output (round {round})"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_none());
            assert!(
                !guard.tracks.values().any(|track| track.display_id == 100),
                "no video track may be created for a removal-pending output (round {round})"
            );
        }

        // A later complete snapshot that enumerates 100 again must neither re-advertise it nor
        // create a track for it: RemovalPending ownership survived the incomplete snapshots.
        {
            let mut state = fixture.refresh_state.lock();
            let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
            virtual_100.refresh_hz = 60;
            virtual_100.dpi_scale_percent = 100;
            state.topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    virtual_100,
                ],
                privacy_blank_screen: false,
            };
            state.complete = true;
            state.reconfigure_fail_ids.clear();
        }
        let actions = process_inbound_control_off_lock(
            &fixture.engine,
            &fixture.capture_handle,
            &fixture.lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("complete re-enumeration of removal-pending output");
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology)
                }
                _ => None,
            })
            .expect("complete re-enumeration topology broadcast");
        assert!(topology
            .displays
            .iter()
            .any(|display| display.display_id == 0));
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "a RemovalPending output must stay hidden when a complete snapshot enumerates it again: {topology:?}"
        );
        {
            let guard = fixture.engine.lock();
            assert!(guard.virtual_display.owns_display(100));
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_none());
            assert!(
                !guard.tracks.values().any(|track| track.display_id == 100),
                "a complete re-enumeration must not create a video track for a removal-pending output"
            );
        }
        fixture.lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_idd_refresh_retry_late_enumeration_failure_does_not_commit_stale_snapshot() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial.clone());
        authenticate_passwordless_engine(&mut engine, 0xE091, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        // The first attempt enumerates the created output at a stale mode (so the requested
        // outputs are not yet present and the retry loop continues); every later attempt fails.
        let mut stale_virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 640, 480);
        stale_virtual_100.refresh_hz = 60;
        stale_virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = initial;
            state.refreshes.push_back(ScriptedRefreshResult::Ok {
                topology: DisplayTopology {
                    displays: vec![
                        hotplug_descriptor(0, 0, 0, 640, 480),
                        stale_virtual_100,
                    ],
                    privacy_blank_screen: false,
                },
                complete: true,
            });
            for _ in 1..IDD_REFRESH_MAX_ATTEMPTS {
                state.refreshes.push_back(ScriptedRefreshResult::Err(
                    "injected late IDD topology enumeration failure".into(),
                ));
            }
        }

        let result = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            deferred_create_message(1280, 720),
        )
        .await;
        let error = result.expect_err(
            "a failed final enumeration must take the refresh-failure path instead of committing the stale mid-retry snapshot",
        );
        let message = error.to_string();
        assert!(
            message.contains("host output 100 was absent after OS topology re-enumeration"),
            "the failure revalidation must run without the stale snapshot: {message}"
        );
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.refresh_calls,
                IDD_REFRESH_MAX_ATTEMPTS as usize,
                "every refresh attempt must run"
            );
            assert!(
                state.reconfigure_calls.is_empty(),
                "the stale mid-retry snapshot must never reach capture rebinding: {:?}",
                state.reconfigure_calls
            );
        }
        {
            let guard = engine.lock();
            assert!(
                guard.excluded_display_ids.contains(&100),
                "the unreported create is reclaimed by the failure revalidation"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                guard.virtual_display.find_display(100).is_none(),
                "the stale snapshot must not be committed into the controller topology"
            );
        }
        lifecycle.abort();
    }

    fn generation_bound_identity(
        display: &DisplayDescriptor,
    ) -> crate::capture_dxgi_wgc::BoundDisplayIdentity {
        crate::capture_dxgi_wgc::BoundDisplayIdentity {
            display_id: display.display_id,
            adapter_luid_high: 0,
            adapter_luid_low: 100 + display.display_id,
            device_name: display.name.clone(),
            monitor_device_path: Some(format!("monitor-{}", display.display_id)),
            container_id: Some((display.display_id as u128) + 1),
            os_target_id: Some(display.display_id),
            is_prismadesk_idd: display.is_virtual_idd,
        }
    }

    struct GenerationBatchCapture {
        topology: DisplayTopology,
        identities: BTreeMap<u32, crate::capture_dxgi_wgc::BoundDisplayIdentity>,
        bound: BTreeMap<u32, crate::capture_dxgi_wgc::BoundDisplayIdentity>,
        batch_targets: Vec<Vec<u32>>,
        verify_bindings: Vec<BatchDisplayBinding>,
        reconfigure_calls: Vec<u32>,
        refresh_calls: usize,
        lose_binding_on_readback: Option<u32>,
    }

    impl GenerationBatchCapture {
        fn new(topology: DisplayTopology) -> Self {
            let identities = topology
                .displays
                .iter()
                .map(|display| (display.display_id, generation_bound_identity(display)))
                .collect();
            Self {
                topology,
                identities,
                bound: BTreeMap::new(),
                batch_targets: Vec::new(),
                verify_bindings: Vec::new(),
                reconfigure_calls: Vec::new(),
                refresh_calls: 0,
                lose_binding_on_readback: None,
            }
        }
    }

    impl FrameCaptureBackend for GenerationBatchCapture {
        fn enumerate_displays(&self) -> Result<DisplayTopology, CaptureError> {
            Ok(self.topology.clone())
        }

        fn refresh_display_topology_with_idd_identities_complete(
            &mut self,
            _identities: &[IddOsIdentity],
        ) -> Result<PhysicalTopologyRefresh, CaptureError> {
            self.refresh_calls += 1;
            if let Some(display_id) = self.lose_binding_on_readback.take() {
                self.bound.remove(&display_id);
            }
            Ok(PhysicalTopologyRefresh {
                topology: self.topology.clone(),
                complete: true,
            })
        }

        fn capture_next_frame(
            &mut self,
            _target: CaptureTarget,
            _timeout_ms: u32,
        ) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(None)
        }

        fn reconfigure_target(&mut self, target: CaptureTarget) -> Result<(), CaptureError> {
            let display_id = match target {
                CaptureTarget::DesktopDisplay { display_id } => display_id,
                CaptureTarget::SeamlessWindow { .. } => {
                    return Err(CaptureError::Platform("unexpected window target".into()));
                }
            };
            self.reconfigure_calls.push(display_id);
            let Some(identity) = self.identities.get(&display_id).cloned() else {
                return Err(CaptureError::Platform(format!(
                    "display {display_id} has no identity"
                )));
            };
            // Model the real backend: per-target re-enumeration prunes every other binding.
            self.bound.clear();
            self.bound.insert(display_id, identity);
            Ok(())
        }

        fn bind_desktop_displays_batch(&mut self, display_ids: &[u32]) -> BatchDisplayBinding {
            self.batch_targets.push(display_ids.to_vec());
            let frozen = self.identities.clone();
            let mut result = BatchDisplayBinding::default();
            for display_id in display_ids.iter().copied() {
                if result.bound.contains_key(&display_id) || result.failed.contains_key(&display_id) {
                    continue;
                }
                if let Some(identity) = frozen.get(&display_id) {
                    self.bound.insert(display_id, identity.clone());
                    result.bound.insert(display_id, identity.clone());
                } else {
                    result.failed.insert(
                        display_id,
                        format!("display {display_id} has no resolvable OS identity in the frozen snapshot"),
                    );
                }
            }
            result
        }

        fn verify_desktop_display_bindings(
            &mut self,
            binding: &BatchDisplayBinding,
        ) -> Result<(), CaptureError> {
            self.verify_bindings.push(binding.clone());
            for (display_id, expected) in &binding.bound {
                if self.bound.get(display_id) != Some(expected) {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: bound output is absent or changed"
                    )));
                }
                if self.identities.get(display_id) != Some(expected) {
                    return Err(CaptureError::Platform(format!(
                        "capture binding for display {display_id} disappeared after IDD rebinding: current OS identity changed"
                    )));
                }
            }
            Ok(())
        }
    }

    fn two_target_reconciled_controller() -> (VirtualDisplayController, DisplayTopology) {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 1920, 1080),
                hotplug_virtual_descriptor(100, 1920, 0, 1920, 1080),
            ],
            privacy_blank_screen: false,
        };
        let mut controller = VirtualDisplayController::new(initial.clone()).with_dry_run(true);
        let specs = initial
            .displays
            .iter()
            .enumerate()
            .map(|(index, display)| prismadesk_proto::ClientMonitorSpec {
                display_index: index as u32,
                desktop_x: display.desktop_x,
                desktop_y: display.desktop_y,
                width: display.width,
                height: display.height,
                refresh_hz: display.refresh_hz,
                dpi_scale_percent: display.dpi_scale_percent,
                is_primary: display.is_primary,
            })
            .collect();
        controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 77,
                displays: specs,
                restore_on_disconnect: true,
            })
            .expect("dry-run reconciliation");
        let provisional = controller.topology().clone();
        (controller, provisional)
    }

    #[test]
    fn e06_generation_batch_binding_keeps_all_targets_verified_together() {
        let (mut controller, provisional) = two_target_reconciled_controller();
        let actual = provisional.clone();
        let mut capture = GenerationBatchCapture::new(actual.clone());
        let update = complete_refreshed_idd_update(
            &mut controller,
            &mut capture,
            &provisional,
            actual,
            true,
            &[],
        );
        let committed = update.result.expect("refreshed IDD update commits");
        assert_eq!(capture.batch_targets.len(), 1);
        let mut targets = capture.batch_targets[0].clone();
        targets.sort_unstable();
        assert_eq!(targets, vec![0, 100]);
        assert!(
            capture.reconfigure_calls.is_empty(),
            "batch binding must not fall back to per-target reconfiguration: {:?}",
            capture.reconfigure_calls
        );
        assert_eq!(capture.refresh_calls, 1);
        assert_eq!(capture.verify_bindings.len(), 1);
        let verified_keys: Vec<u32> = capture.verify_bindings[0].bound.keys().copied().collect();
        assert_eq!(verified_keys, vec![0, 100]);
        assert_eq!(capture.bound.len(), 2);
        assert_eq!(committed.displays.len(), 2);
        assert!(update.evidence.complete_observed_display_ids.is_some());
    }

    #[test]
    fn e06_final_binding_loss_before_verification_does_not_commit() {
        let (mut controller, provisional) = two_target_reconciled_controller();
        let mut actual = provisional.clone();
        actual.displays[1].desktop_x = 2560;
        let mut capture = GenerationBatchCapture::new(actual.clone());
        capture.lose_binding_on_readback = Some(100);
        let update = complete_refreshed_idd_update(
            &mut controller,
            &mut capture,
            &provisional,
            actual,
            true,
            &[],
        );
        let error = update
            .result
            .expect_err("a binding lost before final verification must fail");
        let message = error.to_string();
        assert!(
            message.contains("capture binding for display 100 disappeared after IDD rebinding"),
            "{message}"
        );
        assert_eq!(capture.refresh_calls, 1);
        assert_eq!(capture.batch_targets.len(), 1);
        assert_eq!(capture.verify_bindings.len(), 1);
        assert!(capture.reconfigure_calls.is_empty());
        assert!(update.evidence.complete_observed_display_ids.is_none());
        assert_eq!(
            controller.topology().displays[1].desktop_x, 1920,
            "failed final verification must not commit the refreshed generation"
        );
    }

    #[test]
    fn e06_unverifiable_batch_target_does_not_get_success_mapping() {
        let (mut controller, provisional) = two_target_reconciled_controller();
        let actual = provisional.clone();
        let mut capture = GenerationBatchCapture::new(actual.clone());
        capture.identities.remove(&100);
        let update = complete_refreshed_idd_update(
            &mut controller,
            &mut capture,
            &provisional,
            actual,
            true,
            &[],
        );
        let committed = update
            .result
            .expect("the healthy target still commits the partial validated view");
        assert_eq!(
            committed
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(capture.batch_targets.len(), 1);
        assert_eq!(capture.verify_bindings.len(), 1);
        assert_eq!(
            capture.verify_bindings[0]
                .bound
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            vec![0]
        );
        assert_eq!(capture.refresh_calls, 1);
        let report = controller
            .take_display_mapping_report()
            .expect("mapping report remains available");
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Failed);
        assert!(report.entries[1].applied.is_none());
        assert!(report.entries[1].detail.contains("capture binding failed"));
    }

    #[tokio::test]
    async fn e06_idd_final_binding_verification_fails_when_rebound_target_binding_disappears() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE092, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        let generation = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), virtual_100],
            privacy_blank_screen: false,
        };
        {
            let mut state = refresh_state.lock();
            state.default_topology = generation.clone();
            state.refreshes.push_back(ScriptedRefreshResult::Ok {
                topology: generation.clone(),
                complete: true,
            });
            state.refreshes.push_back(ScriptedRefreshResult::Ok {
                topology: generation,
                complete: true,
            });
            state.reconfigure_outcomes.insert(
                100,
                VecDeque::from([
                    Ok(()),
                    Err("injected binding loss after rebind".into()),
                ]),
            );
        }

        let result = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            deferred_create_message(1280, 720),
        )
        .await;
        let error = result.expect_err(
            "a target whose binding disappeared after the batch rebind must fail final verification",
        );
        let message = error.to_string();
        assert!(
            message.contains("capture binding for display 100 disappeared after IDD rebinding"),
            "{message}"
        );
        assert!(
            message.contains("injected binding loss after rebind"),
            "{message}"
        );
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.refresh_calls, 2,
                "one refresh attempt plus one final read-back verification"
            );
            assert_eq!(
                state.reconfigure_calls,
                vec![100, 100],
                "one batch rebind plus one final binding confirmation"
            );
        }
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "a failed final verification must not fabricate removal evidence"
            );
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_idd_final_readback_generation_mismatch_does_not_commit() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE093, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        let validated_generation = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), virtual_100.clone()],
            privacy_blank_screen: false,
        };
        let mut moved_virtual_100 = virtual_100;
        moved_virtual_100.desktop_x = 960;
        let readback_generation = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), moved_virtual_100],
            privacy_blank_screen: false,
        };
        {
            let mut state = refresh_state.lock();
            state.default_topology = validated_generation.clone();
            state.refreshes.push_back(ScriptedRefreshResult::Ok {
                topology: validated_generation,
                complete: true,
            });
            state.refreshes.push_back(ScriptedRefreshResult::Ok {
                topology: readback_generation,
                complete: true,
            });
        }

        let result = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            deferred_create_message(1280, 720),
        )
        .await;
        let error = result.expect_err(
            "a final read-back that differs from the refreshed generation must not commit",
        );
        let message = error.to_string();
        assert!(
            message
                .contains("OS display topology changed while validating the refreshed IDD generation"),
            "{message}"
        );
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.refresh_calls, 2,
                "one refresh attempt plus one final read-back verification"
            );
            assert_eq!(
                state.reconfigure_calls,
                vec![100],
                "the generation mismatch must fail before any final binding confirmation"
            );
        }
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(!guard.excluded_display_ids.contains(&100));
        }
        lifecycle.abort();
    }

    #[test]
    fn e06_sync_idd_refresh_retry_late_enumeration_failure_does_not_commit_stale_snapshot() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let mut controller = VirtualDisplayController::new(initial.clone()).with_dry_run(true);
        let provisional = controller
            .apply_command(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect("synthetic owned monitor");
        let mut stale_virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 640, 480);
        stale_virtual_100.refresh_hz = 60;
        stale_virtual_100.dpi_scale_percent = 100;
        let mut refreshes = VecDeque::new();
        refreshes.push_back(ScriptedRefreshResult::Ok {
            topology: DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), stale_virtual_100],
                privacy_blank_screen: false,
            },
            complete: true,
        });
        for _ in 1..IDD_REFRESH_MAX_ATTEMPTS {
            refreshes.push_back(ScriptedRefreshResult::Err(
                "injected late IDD topology enumeration failure".into(),
            ));
        }
        let state = Arc::new(Mutex::new(ScriptedRefreshState {
            default_topology: initial,
            refreshes,
            refresh_calls: 0,
            reconfigure_calls: Vec::new(),
            reconfigure_outcomes: BTreeMap::new(),
        }));
        let mut capture = ScriptedRefreshCapture {
            state: Arc::clone(&state),
        };
        let identities = controller.idd_os_identity_snapshot();
        let error = refresh_provisional_idd_topology(
            &mut controller,
            &mut capture,
            provisional,
            &identities,
        )
        .err()
        .expect("a failed final enumeration must not commit the stale snapshot");
        match error {
            IddRefreshError::ValidationFailed { error, evidence } => {
                assert!(
                    error
                        .to_string()
                        .contains("host output 100 was absent after OS topology re-enumeration"),
                    "{error}"
                );
                assert!(evidence.complete_observed_display_ids.is_none());
            }
            IddRefreshError::RefreshFailed { detail, .. } => {
                panic!("unexpected refresh failure: {detail}")
            }
        }
        assert!(controller.find_display(100).is_none());
        assert!(!controller.owns_display(100));
        let state = state.lock();
        assert_eq!(state.refresh_calls, IDD_REFRESH_MAX_ATTEMPTS as usize);
        assert!(
            state.reconfigure_calls.is_empty(),
            "the stale snapshot must never reach capture rebinding: {:?}",
            state.reconfigure_calls
        );
    }

    #[test]
    fn e06_resize_monitor_unknown_unowned_and_physical_targets_are_harmless() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 480),
                hotplug_virtual_descriptor(5, 640, 0, 640, 480),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial.clone());
        authenticate_passwordless_engine(&mut engine, 0xE08F, vec![0]);
        {
            let mut state = refresh_state.lock();
            state.topology = initial;
            state.complete = true;
        }
        engine.d3d11_device = Some(std::ptr::null_mut());

        for target in [999_u32, 5] {
            let actions = engine
                .handle_control_message(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::ResizeMonitor {
                        display_id: target,
                        width: 800,
                        height: 600,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                    },
                ))
                .unwrap_or_else(|err| {
                    panic!("ResizeMonitor({target}) must be a harmless command-level failure: {err:?}")
                });
            assert!(actions.is_empty(), "ResizeMonitor({target}) has no side effects: {actions:?}");
        }
        let physical = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::ResizeMonitor {
                    display_id: 0,
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                },
            ))
            .expect("physical ResizeMonitor keeps existing behavior");
        assert!(!physical.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        assert!(engine.excluded_display_ids.is_empty());
        assert!(engine.owned_virtual_display_ids.is_empty());
        assert!(engine.virtual_display.find_display(0).is_some());
        assert!(engine.virtual_display.find_display(5).is_some());
    }

    #[tokio::test]
    async fn e06_unconfirmed_owned_resize_reconciles_observed_mode_on_next_command() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE094, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), virtual_100.clone()],
                privacy_blank_screen: false,
            };
        }
        let created = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            deferred_create_message(1280, 720),
        )
        .await
        .expect("owned virtual create succeeds");
        assert!(created.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology.displays.iter().any(|display| display.display_id == 100)
        )));

        // The OS enumerates output 100 throughout; an unconfirmed resize must not hide it,
        // tombstone it or trigger a mismatch-refresh retry storm.
        {
            let mut state = refresh_state.lock();
            state.refresh_calls = 0;
            state.reconfigure_calls.clear();
        }
        engine
            .lock()
            .virtual_display
            .push_forced_idd_outcome(crate::idd_client::IddCommandOutcome::WrittenUnverified(
                "resize timeout".into(),
            ));
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            }),
        )
        .await
        .expect("an unconfirmed resize is a harmless command-level failure");
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::CloseSession
                    | SessionOutboundAction::Control(ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    })
            )),
            "an unconfirmed resize must not end the session: {actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(_))
            )),
            "a harmless failed resize must not broadcast a filtered topology: {actions:?}"
        );
        {
            let guard = engine.lock();
            let kept = guard
                .virtual_display
                .find_display(100)
                .expect("the unconfirmed output stays in the controller topology");
            assert_eq!(
                (kept.width, kept.height, kept.refresh_hz, kept.dpi_scale_percent),
                (1280, 720, 60, 100),
                "the last confirmed mode must be retained"
            );
            assert!(guard.virtual_display.owns_display(100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "an unconfirmed resize must not tombstone the output"
            );
        }
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.refresh_calls, 0,
                "an unconfirmed resize fails before any OS refresh or mismatch retry storm"
            );
            assert!(
                state.reconfigure_calls.is_empty(),
                "an unconfirmed resize must not bind the unchanged display: {:?}",
                state.reconfigure_calls
            );
        }

        // Simulate the driver having applied the unconfirmed resize and recreated the output
        // under a new device name before the next command: the OS now reports output 100 at
        // the requested 800x600 mode with a changed device name.
        virtual_100.name = r"\\.\PRISMA_IDD_100_RENUMBERED".into();
        virtual_100.width = 800;
        virtual_100.height = 600;

        let mut virtual_101 = hotplug_virtual_descriptor(101, 640, 0, 1024, 768);
        virtual_101.refresh_hz = 60;
        virtual_101.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    virtual_100,
                    virtual_101,
                ],
                privacy_blank_screen: false,
            };
            state.refresh_calls = 0;
            state.reconfigure_calls.clear();
        }
        let follow_up = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1024,
                height: 768,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
        )
        .await
        .expect("a follow-up command must still be processed after an unconfirmed resize");
        assert!(!follow_up.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        let follow_topology = follow_up
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology.clone())
                }
                _ => None,
            })
            .expect("the follow-up command broadcasts its topology");
        assert!(
            follow_topology
                .displays
                .iter()
                .any(|display| display.display_id == 100
                    && display.name == r"\\.\PRISMA_IDD_100_RENUMBERED"
                    && display.width == 800
                    && display.height == 600
                    && display.refresh_hz == 60),
            "output 100 is reconciled to the observed name and mode on the next successful command: {follow_topology:?}"
        );
        assert!(
            follow_topology
                .displays
                .iter()
                .any(|display| display.display_id == 101
                    && display.width == 1024
                    && display.height == 768),
            "{follow_topology:?}"
        );
        {
            let guard = engine.lock();
            assert!(guard.virtual_display.owns_display(100));
            assert!(guard.virtual_display.owns_display(101));
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(!guard.excluded_display_ids.contains(&101));
            assert_eq!(
                guard
                    .virtual_display
                    .find_display(100)
                    .map(|display| (
                        display.name.as_str(),
                        display.width,
                        display.height,
                    )),
                Some((r"\\.\PRISMA_IDD_100_RENUMBERED", 800, 600)),
                "the successful command must adopt the observed device name and mode for output 100"
            );
            let mut stale_topology = follow_topology.clone();
            let stale_100 = stale_topology
                .displays
                .iter_mut()
                .find(|display| display.display_id == 100)
                .expect("output 100 is in the follow-up topology");
            stale_100.width = 1280;
            stale_100.height = 720;
            assert!(
                !guard
                    .virtual_display
                    .idd_output_ids_match_actual(&stale_topology),
                "the marker is cleared, so a stale mode is rejected strictly again"
            );
        }
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.refresh_calls, 2,
                "the successful follow-up needs only one refresh and one final read-back"
            );
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_unconfirmed_owned_resize_reconciles_observed_absence_on_next_command() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE097, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    virtual_100.clone(),
                ],
                privacy_blank_screen: false,
            };
        }
        let created = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            deferred_create_message(1280, 720),
        )
        .await
        .expect("owned virtual create succeeds");
        assert!(created.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology.displays.iter().any(|display| display.display_id == 100)
        )));

        {
            let mut state = refresh_state.lock();
            state.refresh_calls = 0;
            state.reconfigure_calls.clear();
        }
        engine
            .lock()
            .virtual_display
            .push_forced_idd_outcome(crate::idd_client::IddCommandOutcome::WrittenUnverified(
                "resize timeout".into(),
            ));
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 800,
                height: 600,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            }),
        )
        .await
        .expect("an unconfirmed resize is a harmless command-level failure");
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(_))
        )));
        {
            let guard = engine.lock();
            assert!(guard.virtual_display.find_display(100).is_some());
            assert!(guard.virtual_display.owns_display(100));
            assert!(!guard.excluded_display_ids.contains(&100));
        }
        {
            let state = refresh_state.lock();
            assert_eq!(state.refresh_calls, 0);
            assert!(state.reconfigure_calls.is_empty());
        }

        // Simulate the driver having departed output 100 without a replacement arrival: the OS
        // no longer enumerates it, while a follow-up create arrives as output 101.
        let mut virtual_101 = hotplug_virtual_descriptor(101, 640, 0, 1024, 768);
        virtual_101.refresh_hz = 60;
        virtual_101.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), virtual_101],
                privacy_blank_screen: false,
            };
            state.refresh_calls = 0;
            state.reconfigure_calls.clear();
        }
        let follow_up = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1024,
                height: 768,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
        )
        .await
        .expect("a follow-up command must succeed when a marked display is absent from the OS");
        assert!(!follow_up.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        let follow_topology = follow_up
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology.clone())
                }
                _ => None,
            })
            .expect("the follow-up command broadcasts its topology");
        assert!(
            follow_topology
                .displays
                .iter()
                .all(|display| display.display_id != 100),
            "the absent marked display leaves the advertised topology: {follow_topology:?}"
        );
        assert!(
            follow_topology
                .displays
                .iter()
                .any(|display| display.display_id == 101
                    && display.width == 1024
                    && display.height == 768),
            "{follow_topology:?}"
        );
        {
            let guard = engine.lock();
            assert!(
                guard.virtual_display.find_display(100).is_none(),
                "the committed controller topology no longer contains output 100"
            );
            assert!(
                guard.virtual_display.owns_display(100),
                "existing ownership retention keeps the confirmed display owned"
            );
            assert!(guard.virtual_display.find_display(101).is_some());
            assert!(guard.virtual_display.owns_display(101));
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.owned_virtual_display_ids.contains(&101));
        }
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.refresh_calls, 2,
                "the successful follow-up needs only one refresh and one final read-back"
            );
        }
        // The marker was cleared by the commit: bringing output 100 back into the observation
        // is rejected strictly because the controller no longer expects it.
        let mut reappeared = follow_topology;
        reappeared.displays.push(virtual_100);
        assert!(!engine
            .lock()
            .virtual_display
            .idd_output_ids_match_actual(&reappeared));
        lifecycle.abort();
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn e06_physical_identity_unverified_resize_is_harmless_and_session_continues() {
        let mut physical = hotplug_descriptor(0, 0, 0, 640, 480);
        // An unstable device name fails the physical identity classifier before QDC/DXGI or
        // ChangeDisplaySettingsExW is touched.
        physical.name = "DISPLAY0".into();
        let initial = DisplayTopology {
            displays: vec![physical],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE095, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let placeholder = VirtualDisplayController::new(DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        });
        let controller = std::mem::replace(&mut engine.virtual_display, placeholder);
        engine.virtual_display = controller.with_dry_run(false);
        assert!(!engine.virtual_display.is_dry_run());
        let before = engine.virtual_display.topology().clone();
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        for attempt in 0..2 {
            let actions = process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                AuthPeerSource::SharedOrUnknown,
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                    display_id: 0,
                    width: 800,
                    height: 600,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                }),
            )
            .await
            .unwrap_or_else(|err| {
                panic!(
                    "PhysicalIdentityUnverified ResizeMonitor attempt {attempt} must not end the session: {err:?}"
                )
            });
            assert!(!actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::CloseSession
                    | SessionOutboundAction::Control(ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    })
            )));
        }
        {
            let guard = engine.lock();
            assert_eq!(guard.virtual_display.topology().displays, before.displays);
        }
        {
            let state = refresh_state.lock();
            assert_eq!(state.refresh_calls, 0);
            assert!(state.reconfigure_calls.is_empty());
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_reconcile_validation_failure_does_not_leak_stale_report_into_next_resize() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state) = scripted_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE096, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), virtual_100],
                privacy_blank_screen: false,
            };
            state.reconfigure_outcomes.insert(
                100,
                VecDeque::from([Ok(()), Err("injected binding loss".into())]),
            );
        }
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 901,
                displays: vec![
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: true,
                    },
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: 640,
                        desktop_y: 0,
                        width: 1280,
                        height: 720,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        is_primary: false,
                    },
                ],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("failed reconcile validation still returns a failed mapping report");
        let report = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("the failed reconcile validation emits its failure report");
        assert_eq!(report.request_id, 901);
        assert!(report
            .entries
            .iter()
            .all(|entry| entry.status == prismadesk_proto::DisplayMappingStatus::Failed));
        {
            let guard = engine.lock();
            assert!(guard.virtual_display.owns_display(100));
            assert!(guard.virtual_display.find_display(100).is_some());
        }

        let mut resized_100 = hotplug_virtual_descriptor(100, 640, 0, 1024, 640);
        resized_100.refresh_hz = 60;
        resized_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.default_topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480), resized_100],
                privacy_blank_screen: false,
            };
            state.refresh_calls = 0;
            state.reconfigure_calls.clear();
            state.reconfigure_outcomes.remove(&100);
        }
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ResizeMonitor {
                display_id: 100,
                width: 1024,
                height: 640,
                refresh_hz: 60,
                dpi_scale_percent: 100,
            }),
        )
        .await
        .expect("a standalone resize after a failed reconcile validation must succeed");
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(_))
            )),
            "the stale reconcile report must not be re-emitted: {actions:?}"
        );
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology.clone())
                }
                _ => None,
            })
            .expect("the standalone resize broadcasts its updated topology");
        assert!(topology.displays.iter().any(|display| display.display_id == 100
            && display.width == 1024
            && display.height == 640));
        {
            let state = refresh_state.lock();
            assert_eq!(
                state.reconfigure_calls,
                vec![100, 100],
                "binding and final verification must target only the new standalone resize output"
            );
            assert_eq!(state.refresh_calls, 2);
        }
        {
            let mut guard = engine.lock();
            assert!(
                guard.virtual_display.take_display_mapping_report().is_none(),
                "no stale mapping report may remain pending after the standalone resize"
            );
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_complete_os_snapshot_disappearance_tombstones_owned_idd() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE082, vec![0]);
        engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: false,
                },
            ))
            .expect("synthetic owned monitor");
        assert!(engine.owned_virtual_display_ids.contains(&100));
        {
            let mut state = refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
                privacy_blank_screen: false,
            };
            state.complete = true;
        }
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("match shrinks owned output with complete OS absence");
        let topology = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology)) => {
                    Some(topology)
                }
                _ => None,
            })
            .expect("topology broadcast");
        assert!(
            topology
                .displays
                .iter()
                .all(|display| display.display_id != 100)
        );
        {
            let guard = engine.lock();
            assert!(
                guard.excluded_display_ids.contains(&100),
                "a complete OS snapshot without the owned output is removal evidence"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_none());
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_incomplete_os_snapshot_absence_does_not_tombstone_owned_idd() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE083, vec![0]);
        engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::CreateMonitor {
                    width: 1280,
                    height: 720,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr: false,
                    for_seamless_sandbox: false,
                },
            ))
            .expect("synthetic owned monitor");
        assert!(engine.owned_virtual_display_ids.contains(&100));
        {
            let mut state = refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
                privacy_blank_screen: false,
            };
            state.complete = false;
        }
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::MatchClientDisplays {
                specs: vec![prismadesk_proto::ClientDisplaySpec {
                    display_index: 0,
                    width: 640,
                    height: 480,
                    refresh_hz: 120,
                    dpi_scale_percent: 150,
                }],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("match shrinks owned output with incomplete OS absence");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                if topology
                    .displays
                    .iter()
                    .all(|display| display.display_id != 100)
        )));
        {
            let guard = engine.lock();
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "an incomplete OS snapshot must not tombstone an owned output"
            );
            assert!(guard.owned_virtual_display_ids.contains(&100));
        }
        lifecycle.abort();
    }

    #[test]
    fn e06_remove_monitor_unknown_non_owned_physical_and_reclaimed_ids_are_idempotent() {
        let initial = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 480),
                hotplug_virtual_descriptor(5, 640, 0, 640, 480),
            ],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE084, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());

        for target in [999_u32, 0, 5] {
            let actions = engine
                .handle_control_message(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::RemoveMonitor {
                        display_id: target,
                    },
                ))
                .unwrap_or_else(|err| {
                    panic!("RemoveMonitor({target}) must be idempotent: {err:?}")
                });
            assert!(
                actions.is_empty(),
                "RemoveMonitor({target}) must have no side effects: {actions:?}"
            );
        }
        let ping = engine
            .handle_control_message(ControlMessage::Ping {
                client_send_us: 0xE084,
            })
            .expect("ping after idempotent removes");
        assert!(ping.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 0xE084,
                ..
            })
        )));
        assert!(
            !ping
                .iter()
                .any(|action| matches!(action, SessionOutboundAction::CloseSession))
        );
        assert!(engine.excluded_display_ids.is_empty());
        assert!(engine.owned_virtual_display_ids.is_empty());
        assert!(engine.virtual_display.find_display(0).is_some());
        assert!(engine.virtual_display.find_display(5).is_some());

        // A create reclaimed by validation is tombstoned; removing that absent ID is still a
        // no-op that preserves the tombstone.
        refresh_state.lock().complete = true;
        let reclaim = engine.handle_control_message(ControlMessage::VirtualDisplay(
            VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            },
        ));
        assert!(
            reclaim.is_err(),
            "created output absent from the OS must be reclaimed: {reclaim:?}"
        );
        assert!(engine.owned_virtual_display_ids.contains(&100));
        assert!(engine.excluded_display_ids.contains(&100));
        assert!(engine.virtual_display.find_display(100).is_none());
        let remove_reclaimed = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
            ))
            .expect("RemoveMonitor of a reclaimed output must be idempotent");
        assert!(remove_reclaimed.is_empty());
        assert!(engine.excluded_display_ids.contains(&100));

        // Invalid reconciliation geometry still fails its report instead of being swallowed.
        let reconcile = engine
            .handle_control_message(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id: 830,
                    displays: vec![prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 0,
                        height: 0,
                        refresh_hz: 60,
                        dpi_scale_percent: 100,
                        is_primary: true,
                    }],
                    restore_on_disconnect: true,
                },
            ))
            .expect("invalid reconcile returns a failed report instead of aborting");
        let report = reconcile
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report)
                }
                _ => None,
            })
            .expect("failed mapping report");
        assert_eq!(report.request_id, 830);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Failed);
        assert!(
            !reconcile
                .iter()
                .any(|action| matches!(action, SessionOutboundAction::CloseSession))
        );
    }

    #[tokio::test]
    async fn e06_deferred_remove_monitor_unknown_id_does_not_close_session() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE085, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let held = capture_handle.lock();
        let deferred = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::RemoveMonitor {
                display_id: 999,
            }),
        )
        .await
        .expect("defer remove while capture is held");
        assert!(deferred.is_empty(), "{deferred:?}");
        {
            let guard = engine.lock();
            assert_eq!(guard.deferred_control.len(), 1);
        }
        drop(held);
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::Ping {
                client_send_us: 0xE085,
            },
        )
        .await
        .expect("drain idempotent remove and answer ping");
        assert!(actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 0xE085,
                ..
            })
        )));
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, SessionOutboundAction::CloseSession))
        );
        assert!(!actions.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                ..
            })
        )));
        {
            let guard = engine.lock();
            assert!(guard.deferred_control.is_empty());
            assert!(guard.is_authenticated());
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_deferred_ordered_control_burst_does_not_fail_close() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE086, vec![0]);
        let track_cfg = {
            let track_id = *engine.tracks.keys().next().expect("initial track");
            let track = &engine.tracks[&track_id];
            let config = track.encoder.config().clone();
            VideoTrackConfig {
                track_id,
                target_id: track.display_id as u64,
                codec: config.codec,
                chroma: config.chroma,
                bit_depth: config.bit_depth,
                quality_mode: config.quality_mode,
                width: config.width,
                height: config.height,
                target_fps: config.target_fps,
                max_bitrate_kbps: config.max_bitrate_kbps,
                intra_refresh: config.intra_refresh,
            }
        };
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let held = capture_handle.lock();
        let deferred_idd = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
        )
        .await
        .expect("defer IDD create");
        assert!(deferred_idd.is_empty());
        for index in 0..200_u32 {
            let message = match index % 5 {
                0 => ControlMessage::ConfigureVideoTrack({
                    let mut config = track_cfg.clone();
                    config.width = track_cfg.width + (index % 7) * 2;
                    config.max_bitrate_kbps = track_cfg.max_bitrate_kbps + index;
                    config
                }),
                1 => ControlMessage::AudioConfig {
                    enabled: index % 2 == 0,
                    codec: AudioCodec::PcmI16Lossless,
                    sample_rate_hz: 48_000,
                    channels: 2,
                },
                2 => ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                }),
                3 => ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: true,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                }),
                _ => ControlMessage::VideoFeedback(VideoFeedback::ClientCodecCapabilitiesV2 {
                    supports_hevc_444_hw: true,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                    supports_420: prismadesk_proto::Chroma420Caps {
                        h264: true,
                        hevc: false,
                        av1: false,
                    },
                }),
            };
            let actions = process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                message,
            )
            .await
            .expect("ordinary control message must queue without failing closed");
            assert!(
                actions.is_empty(),
                "message {index} must be queued, got {actions:?}"
            );
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, SessionOutboundAction::CloseSession))
            );
        }
        {
            let guard = engine.lock();
            assert_eq!(
                guard.deferred_control.len(),
                6,
                "200 coalescible messages plus one deferred IDD create must collapse to the key count"
            );
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| deferred.needs_capture)
                    .count(),
                1,
                "only the deferred IDD create needs capture"
            );
            assert!(matches!(
                guard
                    .deferred_control
                    .front()
                    .map(|deferred| &deferred.message),
                Some(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::CreateMonitor { .. }
                ))
            ));
            let track_configs: Vec<_> = guard
                .deferred_control
                .iter()
                .filter_map(|deferred| match &deferred.message {
                    ControlMessage::ConfigureVideoTrack(config) => Some(config.clone()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                track_configs.len(),
                1,
                "same-track ConfigureVideoTrack must coalesce to one entry"
            );
            let last_track_index = 195_u32;
            assert_eq!(
                track_configs[0].width,
                track_cfg.width + (last_track_index % 7) * 2,
                "coalescing must keep the newest track configuration"
            );
            assert_eq!(
                track_configs[0].max_bitrate_kbps,
                track_cfg.max_bitrate_kbps + last_track_index
            );
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| matches!(
                        deferred.message,
                        ControlMessage::AudioConfig { .. }
                    ))
                    .count(),
                1
            );
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| matches!(
                        deferred.message,
                        ControlMessage::SwitchViewMode(_)
                    ))
                    .count(),
                1
            );
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| matches!(
                        deferred.message,
                        ControlMessage::VideoFeedback(
                            VideoFeedback::ClientCodecCapabilities { .. }
                        )
                    ))
                    .count(),
                1
            );
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| matches!(
                        deferred.message,
                        ControlMessage::VideoFeedback(
                            VideoFeedback::ClientCodecCapabilitiesV2 { .. }
                        )
                    ))
                    .count(),
                1
            );
            assert!(
                guard
                    .deferred_control
                    .iter()
                    .all(|deferred| deferred.auth_peer_source == peer),
                "ordinary deferred entries keep the peer source observed at arrival"
            );
        }
        drop(held);
        lifecycle.abort();
    }

    fn deferred_create_message(width: u32, height: u32) -> ControlMessage {
        ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr: false,
            for_seamless_sandbox: false,
        })
    }

    fn deferred_auth_message(device_id: &str, proof: [u8; 32]) -> ControlMessage {
        ControlMessage::Authenticate {
            device_id: device_id.into(),
            password_proof_sha256: proof,
            requested_mode: SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            },
        }
    }

    #[test]
    fn e06_single_deferred_queue_keeps_idd_ordinary_idd_order() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE06F, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let held = capture_handle.lock();

        // A = IDD create, B = ordinary Authenticate, C = IDD create. With capture busy the
        // single queue must keep A, B, C in arrival order and block all behind A.
        assert!(
            engine
                .handle_control_message(deferred_create_message(1280, 720))
                .expect("defer A")
                .is_empty()
        );
        assert!(
            engine
                .handle_control_message(deferred_auth_message("order-b", [1; 32]))
                .expect("defer B")
                .is_empty()
        );
        assert!(
            engine
                .handle_control_message(deferred_create_message(1024, 768))
                .expect("defer C")
                .is_empty()
        );
        {
            let messages: Vec<_> = engine
                .deferred_control
                .iter()
                .map(|deferred| deferred.message.clone())
                .collect();
            assert_eq!(messages.len(), 3);
            assert!(matches!(
                messages[0],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor { .. })
            ));
            assert!(matches!(messages[1], ControlMessage::Authenticate { .. }));
            assert!(matches!(
                messages[2],
                ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor { .. })
            ));
            assert_eq!(
                engine
                    .deferred_control
                    .iter()
                    .map(|deferred| deferred.needs_capture)
                    .collect::<Vec<_>>(),
                vec![true, false, true]
            );
        }

        // While capture stays busy the head stays in place: neither B nor C may run.
        let ping_while_busy = engine
            .handle_control_message(ControlMessage::Ping {
                client_send_us: 0xE06F_01,
            })
            .expect("ping while capture busy");
        assert!(ping_while_busy.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 0xE06F_01,
                ..
            })
        )));
        assert!(!ping_while_busy.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(
                ControlMessage::DisplayTopologyChanged(_) | ControlMessage::AuthResult { .. }
            )
        )));
        assert_eq!(engine.deferred_control.len(), 3);

        drop(held);
        engine.d3d11_device = None;
        let actions = engine
            .handle_control_message(ControlMessage::Ping {
                client_send_us: 0xE06F_02,
            })
            .expect("drain A B C in arrival order");
        let messages: Vec<ControlMessage> = actions
            .iter()
            .filter_map(|action| match action {
                SessionOutboundAction::Control(message) => Some(message.clone()),
                _ => None,
            })
            .collect();
        let topo_a = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::DisplayTopologyChanged(topology)
                        if topology.displays.iter().any(|d| d.display_id == 100)
                            && topology.displays.iter().all(|d| d.display_id != 101)
                )
            })
            .expect("A topology before C");
        let auth_b = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::AuthResult {
                        accepted: true,
                        topology: Some(topology),
                        ..
                    } if topology.displays.iter().any(|d| d.display_id == 100)
                        && topology.displays.iter().all(|d| d.display_id != 101)
                )
            })
            .expect("B executes after A and before C");
        let topo_c = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::DisplayTopologyChanged(topology)
                        if topology.displays.iter().any(|d| d.display_id == 101)
                )
            })
            .expect("C topology after A and B");
        assert!(
            topo_a < auth_b && auth_b < topo_c,
            "expected A(100) then B then C(101): {actions:?}"
        );
        assert!(engine.deferred_control.is_empty());
    }

    #[test]
    fn e06_single_deferred_queue_keeps_mixed_id_ordinary_order() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE070, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let held = capture_handle.lock();
        for message in [
            deferred_create_message(1280, 720),
            deferred_auth_message("mixed-b", [2; 32]),
            deferred_create_message(1024, 768),
            deferred_auth_message("mixed-d", [3; 32]),
        ] {
            let actions = engine
                .handle_control_message(message)
                .expect("defer mixed queue entry");
            assert!(actions.is_empty(), "mixed entry must queue: {actions:?}");
        }
        assert_eq!(
            engine
                .deferred_control
                .iter()
                .map(|deferred| deferred.needs_capture)
                .collect::<Vec<_>>(),
            vec![true, false, true, false]
        );
        drop(held);
        engine.d3d11_device = None;
        let actions = engine
            .handle_control_message(ControlMessage::Ping {
                client_send_us: 0xE070,
            })
            .expect("drain mixed queue in arrival order");
        let messages: Vec<ControlMessage> = actions
            .iter()
            .filter_map(|action| match action {
                SessionOutboundAction::Control(message) => Some(message.clone()),
                _ => None,
            })
            .collect();
        let topo_a = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::DisplayTopologyChanged(topology)
                        if topology.displays.iter().any(|d| d.display_id == 100)
                            && topology.displays.iter().all(|d| d.display_id != 101)
                )
            })
            .expect("first IDD topology");
        let auth_b = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::AuthResult {
                        accepted: true,
                        topology: Some(topology),
                        ..
                    } if topology.displays.iter().any(|d| d.display_id == 100)
                        && topology.displays.iter().all(|d| d.display_id != 101)
                )
            })
            .expect("first ordinary AuthResult");
        let topo_c = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::DisplayTopologyChanged(topology)
                        if topology.displays.iter().any(|d| d.display_id == 101)
                )
            })
            .expect("second IDD topology");
        let auth_d = messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ControlMessage::AuthResult {
                        accepted: true,
                        topology: Some(topology),
                        ..
                    } if topology.displays.iter().any(|d| d.display_id == 101)
                )
            })
            .expect("second ordinary AuthResult");
        assert!(
            topo_a < auth_b && auth_b < topo_c && topo_c < auth_d,
            "expected IDD, ordinary, IDD, ordinary order: {actions:?}"
        );
        assert!(engine.deferred_control.is_empty());
    }

    #[test]
    fn e06_deferred_authenticate_limit_fails_closed_at_fifth() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _) = mutable_topology_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE071, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let held = capture_handle.lock();
        assert!(
            engine
                .handle_control_message(deferred_create_message(1280, 720))
                .expect("defer IDD head")
                .is_empty()
        );
        for index in 0..MAX_DEFERRED_AUTHENTICATE_COMMANDS {
            let actions = engine
                .handle_control_message(deferred_auth_message(
                    &format!("auth-limit-{index}"),
                    [index as u8; 32],
                ))
                .expect("Authenticate within bounded queue");
            assert!(actions.is_empty(), "Authenticate {index} must queue");
        }
        {
            let guard = &engine;
            assert_eq!(guard.deferred_control.len(), 1 + MAX_DEFERRED_AUTHENTICATE_COMMANDS);
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| matches!(deferred.message, ControlMessage::Authenticate { .. }))
                    .count(),
                MAX_DEFERRED_AUTHENTICATE_COMMANDS
            );
        }
        let overflow = engine
            .handle_control_message(deferred_auth_message("auth-limit-overflow", [9; 32]))
            .expect("overflow still returns outbound actions");
        assert!(
            overflow.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }) if reason.contains("too many Authenticate commands deferred")
            )),
            "fifth deferred Authenticate must fail closed explicitly: {overflow:?}"
        );
        assert!(overflow
            .iter()
            .any(|action| matches!(action, SessionOutboundAction::CloseSession)));
        assert_eq!(
            engine.deferred_control.len(),
            1 + MAX_DEFERRED_AUTHENTICATE_COMMANDS,
            "overflowing Authenticate must not be enqueued"
        );
        drop(held);
    }

    #[tokio::test]
    async fn e06_deferred_idd_queue_cap_still_fails_closed_at_eight() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, _refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE087, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let peer = AuthPeerSource::SharedOrUnknown;
        let held = capture_handle.lock();
        let create = || {
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            })
        };
        let first = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            create(),
        )
        .await
        .expect("first IDD command deferred");
        assert!(first.is_empty());
        // Ordinary order-sensitive traffic occupies the unbounded queue and must not consume
        // the bounded IDD queue budget.
        for _ in 0..3 {
            let actions = process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                ControlMessage::AudioConfig {
                    enabled: false,
                    codec: AudioCodec::PcmI16Lossless,
                    sample_rate_hz: 48_000,
                    channels: 2,
                },
            )
            .await
            .expect("ordinary deferred");
            assert!(actions.is_empty());
        }
        for index in 1..8 {
            let actions = process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                create(),
            )
            .await
            .expect("IDD command within bounded queue");
            assert!(
                actions.is_empty(),
                "IDD command {index} must queue without closing: {actions:?}"
            );
        }
        {
            let guard = engine.lock();
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| deferred.needs_capture)
                    .count(),
                MAX_DEFERRED_IDD_COMMANDS
            );
            assert_eq!(
                guard.deferred_control.len(),
                MAX_DEFERRED_IDD_COMMANDS + 1,
                "three AudioConfig messages coalesce into one ordinary entry"
            );
        }
        let overflow = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            peer,
            create(),
        )
        .await
        .expect("overflow still returns actions");
        assert!(
            overflow.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                }) if reason.contains("too many IDD commands deferred")
            )),
            "9th IDD command must fail closed: {overflow:?}"
        );
        assert!(overflow.iter().any(|action| matches!(
            action,
            SessionOutboundAction::CloseSession
        )));
        {
            let guard = engine.lock();
            assert_eq!(
                guard
                    .deferred_control
                    .iter()
                    .filter(|deferred| deferred.needs_capture)
                    .count(),
                MAX_DEFERRED_IDD_COMMANDS
            );
            assert_eq!(
                guard.deferred_control.len(),
                MAX_DEFERRED_IDD_COMMANDS + 1,
                "ordinary entry stays intact when the IDD budget overflows"
            );
            assert!(matches!(
                guard
                    .deferred_control
                    .get(1)
                    .map(|deferred| &deferred.message),
                Some(ControlMessage::AudioConfig { .. })
            ));
        }
        drop(held);
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_idd_validation_busy_keeps_owned_output_and_capture_failure_quarantines_track() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE088, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        engine.seamless = SeamlessAppController::new().with_dry_run(true);
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));

        let pending = {
            let mut guard = engine.lock();
            match guard
                .apply_control_message_step(
                    ControlMessage::SeamlessCommand(SeamlessClientCommand::LaunchApp {
                        app_id: "validation-busy-sandbox".into(),
                        override_path: Some("C:/prismadesk-nonexistent/missing-app.exe".into()),
                        args: Vec::new(),
                        initial_viewport: None,
                        use_virtual_display_sandbox: true,
                        isolate_process_audio: false,
                    }),
                    Instant::now(),
                )
                .expect("prepare pending sandbox launch")
            {
                ControlStep::PendingIdd(pending) => pending,
                ControlStep::Done(actions) => {
                    panic!("expected pending IDD sandbox launch, got {actions:?}")
                }
            }
        };
        let sandbox_display = pending
            .provisional
            .displays
            .iter()
            .find(|display| display.display_id == 100)
            .cloned()
            .expect("provisional sandbox display");
        assert!(sandbox_display.is_virtual_idd && sandbox_display.is_seamless_sandbox);
        let actual = DisplayTopology {
            displays: vec![
                hotplug_descriptor(0, 0, 0, 640, 480),
                sandbox_display,
            ],
            privacy_blank_screen: false,
        };
        {
            let mut state = refresh_state.lock();
            state.topology = actual.clone();
            state.complete = true;
        }

        let held = capture_handle.lock();
        let started = Instant::now();
        let actions = finish_pending_idd_refreshed_off_lock(
            &engine,
            &pending.context,
            &pending.controller,
            &pending.provisional,
            actual,
            true,
            &pending.identities,
            pending.prelude_actions,
        )
        .await
        .expect("validation busy finishes without error");
        assert!(
            started.elapsed()
                >= IDD_VALIDATION_RETRY_SLEEP * (IDD_VALIDATION_MAX_ATTEMPTS - 1),
            "validation must exhaust the bounded busy-capture retries: {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < IDD_REFRESH_WORST_CASE + Duration::from_secs(1),
            "validation failure path must stay bounded: {:?}",
            started.elapsed()
        );
        drop(held);
        assert!(
            actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                    SeamlessWindowEvent::AppLaunchSucceeded {
                        app_id,
                        sandbox_display_id: None,
                        ..
                    }
                )) if app_id == "validation-busy-sandbox"
            )),
            "client must not receive the unconfirmed sandbox ID: {actions:?}"
        );
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "busy validation must not fabricate removal evidence"
            );
            assert!(guard.virtual_display.find_display(100).is_some());
        }

        // Track creation is allowed in synthetic mode so the retained output is visible to
        // media; its capture failures are isolated by the per-track failure budget.
        engine.lock().d3d11_device = None;
        refresh_state.lock().capture_error_display = Some(100);
        let switch_actions = engine
            .lock()
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![0, 100],
                },
            ))
            .expect("switch to retained sandbox display");
        assert!(
            switch_actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                    if config.target_id == 100
            )),
            "retained output must be announced as a track: {switch_actions:?}"
        );
        let track_100 = {
            let guard = engine.lock();
            guard
                .tracks
                .iter()
                .find_map(|(id, track)| (track.display_id == 100).then_some(*id))
                .expect("track for retained display 100")
        };
        for _ in 0..MAX_MEDIA_FAILURES {
            engine
                .lock()
                .capture_and_encode_video_only()
                .expect("healthy display 0 keeps the media tick alive");
        }
        {
            let mut guard = engine.lock();
            let track = &guard.tracks[&track_100];
            assert!(track.health.quarantined);
            assert!(!track.health.terminal);
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_some());
            let pending_configs = guard.take_pending_track_configs();
            assert!(
                pending_configs.iter().any(|message| matches!(
                    message,
                    ControlMessage::RemoveVideoTrack { track_id } if *track_id == track_100
                )),
                "quarantined track must be removed from the client layout: {pending_configs:?}"
            );
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_idd_refresh_failure_keeps_owned_reconcile_output_and_capture_failure_quarantines_track() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        authenticate_passwordless_engine(&mut engine, 0xE089, vec![0]);
        engine.d3d11_device = Some(std::ptr::null_mut());
        refresh_state.lock().fail = true;
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let started = Instant::now();
        let actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 880,
                displays: vec![
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 0,
                        desktop_x: 0,
                        desktop_y: 0,
                        width: 640,
                        height: 480,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: true,
                    },
                    prismadesk_proto::ClientMonitorSpec {
                        display_index: 1,
                        desktop_x: 640,
                        desktop_y: 0,
                        width: 1280,
                        height: 720,
                        refresh_hz: 120,
                        dpi_scale_percent: 150,
                        is_primary: false,
                    },
                ],
                restore_on_disconnect: true,
            }),
        )
        .await
        .expect("reconcile failure returns a report instead of aborting");
        assert!(
            started.elapsed() >= IDD_REFRESH_RETRY_SLEEP * (IDD_REFRESH_MAX_ATTEMPTS - 1),
            "all bounded refresh retries must run: {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < IDD_REFRESH_WORST_CASE + Duration::from_secs(2),
            "refresh failure path must stay bounded: {:?}",
            started.elapsed()
        );
        assert_eq!(
            refresh_state.lock().refresh_calls,
            IDD_REFRESH_MAX_ATTEMPTS as usize,
            "reconcile must retry the failed refresh exactly the bounded count"
        );
        let report = actions
            .iter()
            .find_map(|action| match action {
                SessionOutboundAction::Control(ControlMessage::DisplayMappingReport(report)) => {
                    Some(report.clone())
                }
                _ => None,
            })
            .expect("failed mapping report");
        assert_eq!(report.request_id, 880);
        assert_eq!(report.entries.len(), 2);
        assert!(report
            .entries
            .iter()
            .all(|entry| entry.status == DisplayMappingStatus::Failed));
        {
            let guard = engine.lock();
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(
                !guard.excluded_display_ids.contains(&100),
                "a failed refresh must not tombstone an owned reconciliation output"
            );
            assert!(guard.virtual_display.find_display(100).is_some());
        }

        // Let the retained output back a synthetic track; its capture failures are isolated by
        // the per-track budget instead of tombstoning the display.
        {
            let mut guard = engine.lock();
            guard.d3d11_device = None;
            guard.mapped_display_ids = None;
        }
        refresh_state.lock().capture_error_display = Some(100);
        let switch_actions = engine
            .lock()
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![0, 100],
                },
            ))
            .expect("switch to retained reconcile output");
        assert!(
            switch_actions.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(config))
                    if config.target_id == 100
            )),
            "retained reconciliation output must be announced as a track: {switch_actions:?}"
        );
        let track_100 = {
            let guard = engine.lock();
            guard
                .tracks
                .iter()
                .find_map(|(id, track)| (track.display_id == 100).then_some(*id))
                .expect("track for retained reconcile display 100")
        };
        for _ in 0..MAX_MEDIA_FAILURES {
            engine
                .lock()
                .capture_and_encode_video_only()
                .expect("healthy display 0 keeps the media tick alive");
        }
        {
            let mut guard = engine.lock();
            let track = &guard.tracks[&track_100];
            assert!(track.health.quarantined);
            assert!(!track.health.terminal);
            assert!(!guard.excluded_display_ids.contains(&100));
            assert!(guard.owned_virtual_display_ids.contains(&100));
            assert!(guard.virtual_display.find_display(100).is_some());
            let pending_configs = guard.take_pending_track_configs();
            assert!(
                pending_configs.iter().any(|message| matches!(
                    message,
                    ControlMessage::RemoveVideoTrack { track_id } if *track_id == track_100
                )),
                "quarantined track must be removed from the client layout: {pending_configs:?}"
            );
        }
        lifecycle.abort();
    }

    #[tokio::test]
    async fn e06_deferred_authenticate_preserves_peer_source_across_intervening_traffic() {
        let initial = DisplayTopology {
            displays: vec![hotplug_descriptor(0, 0, 0, 640, 480)],
            privacy_blank_screen: false,
        };
        let (mut engine, refresh_state, _entered_rx, _release_tx) =
            controlled_refresh_engine(initial);
        let session_id = 0xE08A;
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        engine.config.access_password = Some("vault-pw".into());
        engine.password_verified = false;
        engine.initial_mode_accepted = false;
        engine.session_auth_failures = 0;
        engine.auth_throttle = Arc::clone(&throttle);
        engine.set_session_id(session_id);
        engine.set_auth_peer_source(direct_ip(5));
        let proof = compute_salted_password_proof_sha256("vault-pw", session_id);
        let auth = engine
            .handle_control_message_at(auth_message("source-client", proof), Instant::now())
            .expect("initial authentication");
        assert!(auth.iter().any(|action| matches!(
            action,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
        // Lock the second peer source in the shared throttle so a replayed Authenticate from it
        // must be rejected with AUTH_LOCKED_REASON.
        {
            let mut throttle = throttle.lock();
            let now = Instant::now();
            for _ in 0..AUTH_FAILURE_THRESHOLD {
                throttle.record_failure(direct_ip(9), now);
            }
            assert!(throttle.gate_remaining(direct_ip(9), now).is_some());
            assert!(
                throttle.gate_remaining(direct_ip(42), now).is_none(),
                "other direct sources must stay outside the source backoff"
            );
        }
        engine.d3d11_device = Some(std::ptr::null_mut());
        let capture_handle = engine.capture_handle();
        let media = Arc::clone(&engine.media);
        let lifecycle = AudioLifecycle::spawn(Arc::clone(&media));
        engine.set_audio_lifecycle(lifecycle.clone());
        let engine = Arc::new(Mutex::new(engine));
        let held = capture_handle.lock();

        let deferred_create = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            AuthPeerSource::SharedOrUnknown,
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
        )
        .await
        .expect("defer create");
        assert!(deferred_create.is_empty());

        let queued_auth = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            direct_ip(9),
            ControlMessage::Authenticate {
                device_id: "source-reauth".into(),
                password_proof_sha256: proof,
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            },
        )
        .await
        .expect("defer authenticate with its peer source");
        assert!(queued_auth.is_empty());
        {
            let guard = engine.lock();
            assert_eq!(guard.deferred_control.len(), 2);
            assert!(matches!(
                guard
                    .deferred_control
                    .front()
                    .map(|deferred| &deferred.message),
                Some(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::CreateMonitor { .. }
                ))
            ));
            assert_eq!(
                guard
                    .deferred_control
                    .back()
                    .expect("queued auth")
                    .auth_peer_source,
                direct_ip(9)
            );
        }

        // Intervening non-auth traffic from other sources must not overwrite the engine's
        // current source or the queued Authenticate's captured source.
        for (peer, send_us) in [
            (direct_ip(42), 0xE08A_01_u64),
            (AuthPeerSource::SharedOrUnknown, 0xE08A_02_u64),
        ] {
            let ping = process_inbound_control_off_lock(
                &engine,
                &capture_handle,
                &lifecycle,
                peer,
                ControlMessage::Ping {
                    client_send_us: send_us,
                },
            )
            .await
            .expect("ping while capture is busy");
            assert!(ping.iter().any(|action| matches!(
                action,
                SessionOutboundAction::Control(ControlMessage::Pong { client_send_us, .. })
                    if *client_send_us == send_us
            )));
            assert!(
                !ping
                    .iter()
                    .any(|action| matches!(action, SessionOutboundAction::CloseSession))
            );
            assert_eq!(engine.lock().auth_peer_source, direct_ip(5));
        }

        let mut virtual_100 = hotplug_virtual_descriptor(100, 640, 0, 1280, 720);
        virtual_100.refresh_hz = 60;
        virtual_100.dpi_scale_percent = 100;
        {
            let mut state = refresh_state.lock();
            state.topology = DisplayTopology {
                displays: vec![
                    hotplug_descriptor(0, 0, 0, 640, 480),
                    virtual_100,
                ],
                privacy_blank_screen: false,
            };
            state.complete = true;
        }
        drop(held);
        let drain_actions = process_inbound_control_off_lock(
            &engine,
            &capture_handle,
            &lifecycle,
            direct_ip(88),
            ControlMessage::Ping {
                client_send_us: 0xE08A_03,
            },
        )
        .await
        .expect("drain queued create and deferred authenticate");
        let topology_index = drain_actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::DisplayTopologyChanged(topology))
                        if topology
                            .displays
                            .iter()
                            .any(|display| display.display_id == 100)
                )
            })
            .expect("deferred create must advertise topology first");
        let auth_reject_index = drain_actions
            .iter()
            .position(|action| {
                matches!(
                    action,
                    SessionOutboundAction::Control(ControlMessage::AuthResult {
                        accepted: false,
                        reason,
                        ..
                    }) if *reason == AUTH_LOCKED_REASON
                )
            })
            .expect("deferred authenticate must use its captured throttled source");
        assert!(
            topology_index < auth_reject_index,
            "IDD command must complete before the deferred authenticate: {drain_actions:?}"
        );
        assert!(drain_actions
            .iter()
            .any(|action| matches!(action, SessionOutboundAction::CloseSession)));
        {
            let guard = engine.lock();
            assert_eq!(
                guard.auth_peer_source,
                direct_ip(9),
                "drained authenticate must execute with the source captured at arrival"
            );
            assert!(guard.deferred_control.is_empty());
        }
        lifecycle.abort();
    }

    #[test]
    fn rdp_platform_best_rejection_blocks_remote_desktop_entry() {
        let guidance = rdp_platform_best_rejection(true)
            .expect("RDP session must be rejected at platform host entry");
        assert!(guidance.contains("远程桌面 (RDP)"));
        assert_eq!(rdp_platform_best_rejection(false), None);
    }
}
