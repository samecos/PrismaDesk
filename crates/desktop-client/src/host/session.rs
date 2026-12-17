//! One inbound remote-control session on the host side.
//!
//! Wire contract (identical to `prismadesk-host`): the connecting side sends
//! `Authenticate` first, the host answers `AuthResult`, then one `ConfigureVideoTrack` per
//! active display; video travels as FEC-protected shards stamped with monotonic `capture_pts_us`;
//! the peer pings once a second and reports losses through `VideoFeedback`.
//!
//! Entry point: `run`, spawned per accepted connection by `host::agent` or the cluster
//! signaling loop. Each session runs a Tokio task for the control plane (this module), an egress
//! task that serializes all datagrams onto the transport, and one dedicated OS thread
//! (`prisma-media-<session_id>`) that owns the platform `HostBackend`. Only the newest
//! authenticated session may capture physical displays (see `claim_display_ownership`); this loop
//! is wire-compatible with `crates/host-win/src/session_runner.rs`.

mod audio_clock;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_net::{
    ActivePathState, EncodedVideoShard, FecVideoPacketizer, HybridSessionTransport,
    InboundMediaEvent, NetError, OutboundShardRetransmitCache,
};
use prismadesk_proto::{
    AudioCodec, AudioPacket, ClipboardFormatKind, ClipboardPayload, ControlMessage,
    DisplayMappingReport, DisplayMappingStatus, DisplayTopology, EncodeQualityMode,
    HostPowerCommand, InputEvent, SeamlessWindowEvent, SessionViewMode, VideoFeedback,
    VideoTrackConfig, VirtualDisplayCommand,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use self::audio_clock::AudioPtsRebaser;
use super::backend::{ClientCaps, HostBackend, TrackProfile};
#[cfg(windows)]
use super::win::TERMINAL_VIDEO_ENCODE_PREFIX;
use super::{HostEvent, HostSettings};

/// The peer is considered gone when nothing arrives for this long (it pings every second).
const PEER_SILENCE_TIMEOUT: Duration = Duration::from_secs(15);
/// A session that never authenticates is dropped.
const AUTH_TIMEOUT: Duration = Duration::from_secs(25);
/// Legacy peers that never send decoder capabilities get the conservative defaults after this.
const CAPABILITY_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(2);
/// Legacy capability feedback gets a bounded window for the client's following V2 message.
const CAPABILITY_V2_GRACE: Duration = Duration::from_millis(500);
/// Desktop-host capability marker consumed by clients before choosing legacy or V2 feedback.
const CHROMA_420_V2_CAPABILITY: &str = ";caps=420v2";
/// Interval of the session loop's housekeeping tick: authentication timeout, backend-failure
/// check and streaming-ownership check.
const STREAM_CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// Upper bound on waiting for the egress task to drain queued control messages before the
/// session aborts it after a rejection was queued.
const EGRESS_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// Extra time for the flush outcome to return after the egress-side ACK deadline.
const EGRESS_FLUSH_GRACE: Duration = Duration::from_millis(250);
/// Poll interval while the single egress task waits for reliable-control ACKs.
const EGRESS_FLUSH_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Best-effort delivery bound before media initialization has an egress task.
const INIT_FAILURE_DELIVERY_TIMEOUT: Duration = Duration::from_millis(1500);
/// Brief wait for a transport path during pre-egress rejection delivery.
const INIT_FAILURE_PATH_WAIT: Duration = Duration::from_millis(500);
/// Receive retry interval while delivering a pre-egress rejection.
const RELIABLE_DELIVERY_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Capacity in shards of the outbound retransmit cache used to answer selective NACKs.
const RETRANSMIT_CACHE_ENTRIES: usize = 2048;
/// Consecutive capture / encode failures before one track is quarantined.
const MAX_MEDIA_FAILURES: u32 = 60;
/// Bound each host video queue by frame count, payload bytes and local queueing age.
const HOST_VIDEO_QUEUE_LIMITS: media_flow::QueueLimits = media_flow::QueueLimits {
    max_frames: 4,
    max_bytes: 64 * 1024 * 1024,
    max_age: Duration::from_millis(100),
};
/// Audio is loss-tolerant; reliable control remains on its own unbounded FIFO.
const AUDIO_QUEUE_CAPACITY: usize = 32;
const CURSOR_QUEUE_CAPACITY: usize = 2;
const RETRANSMIT_QUEUE_CAPACITY: usize = 64;

/// Process-wide registry of live inbound sessions (`session_id -> preempt flag`).
///
/// DXGI Desktop Duplication allows only **one** duplication object per physical output, so two
/// concurrent sessions can never capture the same displays. The newest authenticated session
/// therefore preempts every older one ("newest operator wins"), which also releases stale
/// duplications immediately instead of waiting for the 15 s peer-silence timeout.
static ACTIVE_SESSIONS: Mutex<BTreeMap<u64, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());
/// Session currently allowed to stream physical displays (`0` = none).
static STREAM_OWNER: AtomicU64 = AtomicU64::new(0);

/// Registers `session_id` in the live-session registry (returns this session's preempt flag).
fn register_session(session_id: u64) -> Arc<AtomicBool> {
    let preempt = Arc::new(AtomicBool::new(false));
    ACTIVE_SESSIONS
        .lock()
        .insert(session_id, Arc::clone(&preempt));
    preempt
}

/// Claims exclusive physical-display ownership for an **authenticated** session: preempts every
/// older live session (releasing its DXGI duplications) and becomes the only video streamer.
fn claim_display_ownership(session_id: u64) {
    STREAM_OWNER.store(session_id, Ordering::Release);
    for (other_id, flag) in ACTIVE_SESSIONS.lock().iter() {
        if *other_id != session_id {
            flag.store(true, Ordering::Release);
        }
    }
}

/// Removes `session_id` from the registry and frees display ownership when it was the owner.
fn unregister_session(session_id: u64) {
    ACTIVE_SESSIONS.lock().remove(&session_id);
    let _ = STREAM_OWNER.compare_exchange(session_id, 0, Ordering::AcqRel, Ordering::Relaxed);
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
/// Fallback copy of the Windows NVENC terminal track marker on platforms without that backend.
#[cfg(not(windows))]
const TERMINAL_VIDEO_ENCODE_PREFIX: &str = "terminal video encode failure";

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
/// Every inbound desktop host session in this process shares one table. The unauthenticated,
/// client-supplied `Authenticate.device_id` is never used as a throttle key. Gate checks happen
/// *before* credential verification and failures are only recorded after a wrong proof, so
/// attempts rejected by an active backoff never extend it (an attacker cannot hold the host
/// throttled forever by hammering). A successful authentication clears the source entry and the
/// global failure state. All methods take an explicit `now` so tests can drive time without
/// sleeping.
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

/// Process-wide throttle shared by every inbound host session in this process.
static PROCESS_AUTH_THROTTLE: LazyLock<Arc<Mutex<AuthThrottle>>> =
    LazyLock::new(|| Arc::new(Mutex::new(AuthThrottle::new())));

/// Where a session's datagrams come from.
pub enum DatagramSource {
    /// The session owns its UDP socket and reads it directly.
    Socket,
    /// Datagrams are read from a shared socket by the direct-LAN listener and routed here.
    Fed(mpsc::UnboundedReceiver<(Bytes, SocketAddr)>),
}

/// Factory for the platform backend; called once on the session's media thread.
pub type BackendFactory = Arc<dyn Fn() -> Result<Box<dyn HostBackend>, String> + Send + Sync>;

/// Construction parameters for one inbound session, passed to [`run`].
pub struct SessionParams {
    /// Wire session identifier; also keys the live-session registry and display ownership.
    pub session_id: u64,
    /// How the session arrived: `lan` or `cluster`.
    pub via: &'static str,
    /// Peer label until the peer authenticates.
    pub peer_hint: String,
    /// Host settings snapshot for this session (password, quality, FPS, bitrate, FEC overhead).
    pub settings: Arc<HostSettings>,
    /// Factory invoked once on the session's media thread to create the platform backend.
    pub backend: BackendFactory,
    /// Unbounded sink for [`HostEvent`]s reported to the host status by the agent's event pump.
    pub events: mpsc::UnboundedSender<HostEvent>,
}

/// Backend identity and topology captured once at media-thread startup.
struct BackendInfo {
    /// Value of `HostBackend::name`; forwarded as `AuthResult.host_gpu_name`.
    name: String,
    /// Initial display topology, sent in `AuthResult` and updated by virtual-display commands.
    topology: DisplayTopology,
    /// Whether the backend advertises `ReconcileClientDisplays` support.
    supports_display_reconciliation: bool,
}

/// Advertises V2 decoder feedback first while preserving the legacy reconciliation suffix at the
/// very end for clients that detect it with ends_with.
fn advertised_host_gpu_name(info: &BackendInfo) -> String {
    let with_v2 = format!("{}{CHROMA_420_V2_CAPABILITY}", info.name);
    if info.supports_display_reconciliation {
        prismadesk_proto::with_display_reconcile_capability(&with_v2)
    } else {
        with_v2
    }
}

type PrivacyComponents = (bool, u32, bool, bool);

fn privacy_status_message(
    (active, curtain_monitors, physical_input_blocked, local_speakers_muted): PrivacyComponents,
) -> ControlMessage {
    ControlMessage::PrivacyModeStatus {
        active,
        curtain_monitors,
        physical_input_blocked,
        local_speakers_muted,
    }
}

fn is_privacy_command(cmd: &VirtualDisplayCommand) -> bool {
    matches!(
        cmd,
        VirtualDisplayCommand::SetPrivacyMode { .. }
            | VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { .. }
    )
}

/// Reply of a virtual-display command run on the media thread: the new topology, optional
/// `(active, curtain_monitors, physical_input_blocked, local_speakers_muted)` privacy status, and
/// optional display-mapping report.
type VirtualDisplayOutcome = Result<
    (
        DisplayTopology,
        Option<PrivacyComponents>,
        Option<DisplayMappingReport>,
    ),
    String,
>;

/// The control loop is the only epoch writer and NACK reader. A capture keeps the epoch of
/// its SetStreaming command, even if that command was still queued when the mode was rejected.
struct MediaGate {
    epoch: AtomicU64,
    cache: Mutex<OutboundShardRetransmitCache>,
    /// Latest configuration generation announced or being configured for each session track.
    profile_generations: Mutex<BTreeMap<u16, u64>>,
    terminal_tracks: Mutex<Vec<(u16, u32, String)>>,
    quarantined_tracks: Mutex<Vec<(u16, u32, String)>>,
}

impl MediaGate {
    fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
            cache: Mutex::new(OutboundShardRetransmitCache::new(RETRANSMIT_CACHE_ENTRIES)),
            profile_generations: Mutex::new(BTreeMap::new()),
            terminal_tracks: Mutex::new(Vec::new()),
            quarantined_tracks: Mutex::new(Vec::new()),
        }
    }

    fn current(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    fn invalidate(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *self.cache.lock() = OutboundShardRetransmitCache::new(RETRANSMIT_CACHE_ENTRIES);
    }

    fn record_terminal_track(&self, track_id: u16, display_id: u32, error: String) {
        self.terminal_tracks
            .lock()
            .push((track_id, display_id, error));
    }

    fn take_terminal_tracks(&self) -> Vec<(u16, u32, String)> {
        std::mem::take(&mut *self.terminal_tracks.lock())
    }

    /// Records a track isolated by the consecutive-failure budget so the control layer stops
    /// tracking it; unlike a terminal failure the display stays retryable on reconfiguration.
    fn record_quarantined_track(&self, track_id: u16, display_id: u32, error: String) {
        self.quarantined_tracks
            .lock()
            .push((track_id, display_id, error));
    }

    fn take_quarantined_tracks(&self) -> Vec<(u16, u32, String)> {
        std::mem::take(&mut *self.quarantined_tracks.lock())
    }

    /// Starts one control-driven configuration attempt and returns its generation.
    fn begin_track_profile(&self, track_id: u16) -> u64 {
        let mut generations = self.profile_generations.lock();
        let generation = generations
            .get(&track_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        generations.insert(track_id, generation);
        generation
    }

    /// Marks a media-thread fallback announcement newer than any earlier configure reply.
    fn advance_track_profile(&self, track_id: u16) -> u64 {
        self.begin_track_profile(track_id)
    }

    fn track_profile_is_current(&self, track_id: u16, generation: u64) -> bool {
        self.profile_generations.lock().get(&track_id).copied() == Some(generation)
    }

    fn record(&self, epoch: u64, shards: &[EncodedVideoShard]) -> bool {
        // Check under the cache lock so late FEC cannot repopulate the replacement cache.
        let mut cache = self.cache.lock();
        if self.current() != epoch {
            return false;
        }
        cache.record_all(shards.to_vec());
        true
    }

    // This single egress task also sends the rejection, so any send already started finishes
    // before the rejection. Check each shard, not just the start of a potentially large burst.
    async fn send_if_current<T>(&self, epoch: u64, send: impl Future<Output = T>) -> Option<T> {
        if self.current() != epoch {
            return None;
        }
        Some(send.await)
    }
}

/// Minimal control sink abstraction keeps raw-channel test fixtures while production uses one
/// ordered control/flush FIFO.
trait ControlSend {
    fn send(&self, message: ControlMessage) -> Result<(), ()>;
}

impl ControlSend for mpsc::UnboundedSender<ControlMessage> {
    fn send(&self, message: ControlMessage) -> Result<(), ()> {
        mpsc::UnboundedSender::send(self, message).map_err(|_| ())
    }
}

#[derive(Clone)]
struct EgressControlSender {
    tx: mpsc::UnboundedSender<EgressControlItem>,
}

impl ControlSend for EgressControlSender {
    fn send(&self, message: ControlMessage) -> Result<(), ()> {
        self.tx
            .send(EgressControlItem::Control(message))
            .map_err(|_| ())
    }
}

/// A flush cannot overtake a rejection because both arrive on this sole reliable-control FIFO.
enum EgressControlItem {
    Control(ControlMessage),
    Flush(EgressFlushRequest),
}

#[derive(Debug)]
struct EgressFlushOutcome {
    acknowledged: bool,
    pending_control: usize,
    send_error: Option<String>,
}

/// A barrier completes after earlier reliable controls are acknowledged or its deadline expires.
enum EgressFlushRequest {
    Async(oneshot::Sender<EgressFlushOutcome>),
    Blocking(std_mpsc::Sender<EgressFlushOutcome>),
}

impl EgressFlushRequest {
    /// Test fixtures without a transport can acknowledge a successful barrier directly.
    #[cfg(test)]
    fn ack(self) {
        self.complete(EgressFlushOutcome {
            acknowledged: true,
            pending_control: 0,
            send_error: None,
        });
    }

    fn complete(self, outcome: EgressFlushOutcome) {
        match self {
            Self::Async(ack) => {
                let _ = ack.send(outcome);
            }
            Self::Blocking(ack) => {
                let _ = ack.send(outcome);
            }
        }
    }
}

/// Production uses Ordered; Direct retains lightweight blocking media-loop test fixtures.
#[derive(Clone)]
enum EgressFlushSink {
    Ordered(mpsc::UnboundedSender<EgressControlItem>),
    #[cfg(test)]
    Direct(mpsc::UnboundedSender<EgressFlushRequest>),
}

/// Cloneable handle used to request an egress flush bounded by a timeout.
#[derive(Clone)]
struct EgressFlush {
    tx: EgressFlushSink,
}

impl EgressFlush {
    fn ordered(tx: mpsc::UnboundedSender<EgressControlItem>) -> Self {
        Self {
            tx: EgressFlushSink::Ordered(tx),
        }
    }

    #[cfg(test)]
    fn direct(tx: mpsc::UnboundedSender<EgressFlushRequest>) -> Self {
        Self {
            tx: EgressFlushSink::Direct(tx),
        }
    }

    fn request_async(&self) -> Option<oneshot::Receiver<EgressFlushOutcome>> {
        let (ack_tx, ack_rx) = oneshot::channel();
        let sent = match &self.tx {
            EgressFlushSink::Ordered(tx) => tx
                .send(EgressControlItem::Flush(EgressFlushRequest::Async(ack_tx)))
                .map_err(|_| ()),
            #[cfg(test)]
            EgressFlushSink::Direct(tx) => {
                tx.send(EgressFlushRequest::Async(ack_tx)).map_err(|_| ())
            }
        };
        sent.is_ok().then_some(ack_rx)
    }

    #[cfg(test)]
    async fn flush_async(&self, timeout: Duration) -> Option<EgressFlushOutcome> {
        let ack_rx = self.request_async()?;
        tokio::time::timeout(timeout, ack_rx).await.ok()?.ok()
    }

    /// Blocking flush request for the media thread; bounded by timeout.
    fn flush_blocking(&self, timeout: Duration) -> Option<EgressFlushOutcome> {
        let (ack_tx, ack_rx) = std_mpsc::channel();
        let sent = match &self.tx {
            EgressFlushSink::Ordered(tx) => tx
                .send(EgressControlItem::Flush(EgressFlushRequest::Blocking(
                    ack_tx,
                )))
                .map_err(|_| ()),
            #[cfg(test)]
            EgressFlushSink::Direct(tx) => tx
                .send(EgressFlushRequest::Blocking(ack_tx))
                .map_err(|_| ()),
        };
        if sent.is_err() {
            return None;
        }
        ack_rx.recv_timeout(timeout).ok()
    }
}

/// Commands sent from the control-plane loop to the session's media thread.
///
/// Delivered over a `std::sync::mpsc` channel; commands that need a result carry a `oneshot`
/// sender that the media thread answers after calling the backend.
enum MediaCmd {
    /// Creates or reconfigures the encoder for `display_id` with the peer capabilities and
    /// requested quality / FPS / bitrate; replies with the negotiated [`TrackProfile`] or an error.
    Configure {
        track_id: u16,
        display_id: u32,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
        reply: oneshot::Sender<Result<TrackProfile, String>>,
    },
    /// Closes the encoder and capture resources of `display_id`.
    Close { display_id: u32 },
    /// Starts or stops capture; `on` toggles streaming, `tracks` lists `(track_id, display_id)`
    /// pairs, and `fps` sets the capture period (clamped to `15..=360`).
    SetStreaming {
        on: bool,
        epoch: u64,
        /// `(track_id, display_id)` of every active track.
        tracks: Vec<(u16, u32)>,
        fps: u16,
    },
    /// Reports a lost frame so the encoder stops referencing `damaged_frame_id`;
    /// `last_good_frame_id` is the newest confirmed frame.
    Invalidate {
        display_id: u32,
        damaged_frame_id: u32,
        last_good_frame_id: u32,
    },
    /// Makes the next encoded frame of `display_id` a keyframe.
    ForceKeyframe { display_id: u32 },
    /// Injects a batch of remote input events.
    Input(Vec<InputEvent>),
    /// Executes an OS power / SAS command.
    Power(HostPowerCommand),
    /// Applies a virtual-display / privacy-mode command and replies with the outcome.
    VirtualDisplay {
        cmd: VirtualDisplayCommand,
        reply: oneshot::Sender<VirtualDisplayOutcome>,
        privacy_updates: Option<std_mpsc::Sender<(bool, PrivacyComponents)>>,
    },
    /// Writes a clipboard payload to the local host clipboard.
    SetClipboard(ClipboardPayload),
    /// Reads the local host clipboard in `format`; any payload is sent as
    /// `ControlMessage::Clipboard`.
    RequestClipboard { format: ClipboardFormatKind },
    /// Configures or toggles host audio loopback capture.
    AudioConfig {
        enabled: bool,
        codec: AudioCodec,
        sample_rate_hz: u32,
        channels: u8,
    },
    /// Stops the media loop and drops the backend.
    Shutdown,
}

/// Mutable control-plane state owned by the session loop.
struct CtlState {
    /// Whether the peer has passed `Authenticate`; gates messages that require an authenticated
    /// session.
    authenticated: bool,
    /// Consecutive rejected `Authenticate` messages observed in this session.
    auth_failures: u32,
    /// Observed network source of this session used for authentication rate limiting.
    auth_peer: AuthPeerSource,
    /// Process-wide authentication failure throttle shared by every session.
    auth_throttle: Arc<Mutex<AuthThrottle>>,
    /// Peer device id from the accepted `Authenticate`, used as the control-banner label.
    peer_device_id: Option<String>,
    /// Currently requested view mode; starts as full desktop with an empty display list (all
    /// non-sandbox displays).
    view_mode: SessionViewMode,
    /// Latest known host display topology.
    topology: DisplayTopology,
    /// Replaced with each privacy request so queued observations cannot overtake its result.
    privacy_updates: Option<std_mpsc::Receiver<(bool, PrivacyComponents)>>,
    /// `Some` distinguishes a reconciled empty selection from the legacy "all displays" default.
    mapped_display_ids: Option<Vec<u32>>,
    /// Latest decoder capabilities reported by the peer; starts at [`ClientCaps::default`].
    caps: ClientCaps,
    /// Track creation and streaming stay gated until the first capability message or timeout.
    capabilities_ready: bool,
    /// Legacy caps have arrived, but this V2-advertising host still waits briefly for V2.
    awaiting_v2: bool,
    /// Current no-capability or legacy-to-V2 fallback deadline.
    capability_negotiation_deadline: Option<Instant>,
    /// `track_id -> display_id`.
    tracks: BTreeMap<u16, u32>,
    /// Next session-unique track id. IDs are never derived from the remaining map and never reused.
    next_track_id: u16,
    /// Latest failure by display, retained only while that display remains in the wanted set.
    track_failures: BTreeMap<u32, (u16, String)>,
    /// Displays whose encoder failed terminally while remaining in the current selection.
    terminal_displays: BTreeSet<u32>,
    /// Whether authentication, ownership and the active path allow streaming. An application
    /// rejection suspends it independently until an explicit desktop switch.
    streaming: bool,
    media: Arc<MediaGate>,
    /// Set after a `SeamlessApp` request is rejected: no display is selected and audio stays
    /// muted until the peer explicitly switches back to full desktop.
    application_capture_rejected: bool,
    /// Last audio configuration requested by the peer, replayed when an explicit full-desktop
    /// switch lifts an application-capture rejection.
    audio_config: Option<(bool, AudioCodec, u32, u8)>,
}

/// Outcome of one inbound wait in the session loop.
enum Recv {
    /// A decoded media / control event.
    Event(InboundMediaEvent),
    /// A datagram was consumed without producing an event.
    Idle,
    /// The direct-LAN router dropped the session's feed.
    Closed,
    /// The transport returned an error while receiving or decoding.
    Failed(NetError),
}

fn host_failure_reason(detail: &str) -> String {
    if detail.starts_with("host capture/encode failed: ") {
        detail.to_string()
    } else {
        format!("host capture/encode failed: {detail}")
    }
}

/// Receives through the session's only inbound source, processing reliable ACKs in both routes.
async fn recv_from_source(transport: &HybridSessionTransport, source: &mut DatagramSource) -> Recv {
    match source {
        DatagramSource::Socket => match transport.recv_event().await {
            Ok(event) => Recv::Event(event),
            Err(err) => Recv::Failed(err),
        },
        DatagramSource::Fed(rx) => {
            use prismadesk_net::FedReceive;
            match transport.recv_fed_event(rx).await {
                Ok(FedReceive::Event(event)) => Recv::Event(event),
                Ok(FedReceive::Idle) => Recv::Idle,
                Ok(FedReceive::Closed) => Recv::Closed,
                Err(err) => Recv::Failed(err),
            }
        }
    }
}

/// Delivers a startup rejection before the egress task exists. Reliable retransmission and client
/// ACK processing are driven directly through the same Socket/Fed receive source as the main loop.
async fn deliver_initialization_failure(
    transport: &HybridSessionTransport,
    source: &mut DatagramSource,
    detail: &str,
) -> String {
    let reason = host_failure_reason(detail);
    let rejection = ControlMessage::AuthResult {
        accepted: false,
        reason: reason.clone(),
        host_gpu_name: String::new(),
        topology: None,
    };
    let initial_send = transport.send_control(&rejection).await;
    if let Err(error) = &initial_send {
        warn!(%error, "startup rejection initial send failed; reliable retransmission may remain queued");
    }
    if transport.pending_reliable_control_count() == 0 {
        return reason;
    }

    let start = Instant::now();
    let delivery_deadline = start + INIT_FAILURE_DELIVERY_TIMEOUT;
    let path_wait_deadline = start + INIT_FAILURE_PATH_WAIT;
    let mut retry_after_error = false;
    let mut recv = Box::pin(recv_from_source(transport, source));
    loop {
        let pending = transport.pending_reliable_control_count();
        if pending == 0 {
            return reason;
        }
        let now = Instant::now();
        if now >= delivery_deadline {
            warn!(pending, "startup rejection acknowledgment deadline expired");
            return reason;
        }
        if transport.active_path().is_none() && now >= path_wait_deadline {
            warn!(pending, "startup rejection found no active transport path");
            return reason;
        }
        if retry_after_error {
            retry_after_error = false;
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
                    Recv::Event(_) | Recv::Idle => {}
                    Recv::Closed => return reason,
                    Recv::Failed(error) => {
                        debug!(%error, "receive error while delivering startup rejection");
                        retry_after_error = true;
                    }
                }
                restart_recv = true;
            }
        }
        if restart_recv {
            drop(recv);
            recv = Box::pin(recv_from_source(transport, source));
        }
    }
}

/// Queues the final barrier on the reliable-control FIFO and keeps processing inbound ACKs until
/// the egress outcome arrives or the bounded deadline expires.
async fn flush_egress_pumping_inbound(
    transport: &HybridSessionTransport,
    source: &mut DatagramSource,
    flush: &EgressFlush,
    timeout: Duration,
) -> Option<EgressFlushOutcome> {
    let mut ack_rx = flush.request_async()?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut recv = Box::pin(recv_from_source(transport, source));
    let mut backing_off = false;
    loop {
        tokio::select! {
            biased;
            outcome = &mut ack_rx => {
                return outcome.ok();
            }
            _ = tokio::time::sleep_until(deadline) => {
                return None;
            }
            event = recv.as_mut(), if !backing_off => {
                match event {
                    Recv::Event(_) | Recv::Idle => {
                        drop(recv);
                        recv = Box::pin(recv_from_source(transport, source));
                    }
                    Recv::Closed => return None,
                    Recv::Failed(error) => {
                        debug!(%error, "receive error while flushing reliable control");
                        backing_off = true;
                    }
                }
            }
            _ = tokio::time::sleep(RELIABLE_DELIVERY_POLL_INTERVAL), if backing_off => {
                backing_off = false;
                drop(recv);
                recv = Box::pin(recv_from_source(transport, source));
            }
        }
    }
}

fn log_flush_outcome(outcome: &Option<EgressFlushOutcome>, context: &str) {
    match outcome {
        Some(outcome) => {
            if let Some(error) = &outcome.send_error {
                warn!(
                    context,
                    send_error = error,
                    "reliable control send failed before flush"
                );
            }
            if !outcome.acknowledged {
                warn!(
                    context,
                    pending = outcome.pending_control,
                    "flush ended with unacknowledged reliable control"
                );
            }
        }
        None => warn!(context, "flush did not complete before its deadline"),
    }
}

/// Runs one session to completion and reports the outcome through params.events.
///
/// Sends `HostEvent::SessionStarted` before entering `run_inner`, then
/// `HostEvent::SessionEnded` with reason `"closed"` when the inner loop returns `Ok(())` or the
/// error string otherwise. Errors are logged and reported through the event; this function never
/// returns them.
pub async fn run(
    params: SessionParams,
    transport: Arc<HybridSessionTransport>,
    mut source: DatagramSource,
) {
    let _ = params.events.send(HostEvent::SessionStarted {
        session_id: params.session_id,
        peer: params.peer_hint.clone(),
        via: params.via,
    });
    info!(session_id = params.session_id, peer = %params.peer_hint, via = params.via, "inbound session started");
    let outcome = run_inner(&params, &transport, &mut source).await;
    let reason = match outcome {
        Ok(()) => "closed".to_string(),
        Err(err) => err,
    };
    info!(session_id = params.session_id, %reason, "inbound session ended");
    let _ = params.events.send(HostEvent::SessionEnded {
        session_id: params.session_id,
        reason,
    });
}

/// Sets up the media thread, egress task and control state, runs the receive loop until it
/// fails, times out or is preempted, then shuts the media thread down and unregisters the session.
///
/// Streaming starts only while the session is authenticated, has an active transport path, and
/// either owns the physical displays (`STREAM_OWNER == session_id`) or no session owns them yet.
///
/// # Errors
///
/// Returns the reason string that ended the session (peer silence, auth timeout, preemption,
/// backend failure, transport error, or an error from a control message).
async fn run_inner(
    params: &SessionParams,
    transport: &Arc<HybridSessionTransport>,
    source: &mut DatagramSource,
) -> Result<(), String> {
    // Newest session wins the physical displays: preempt every older live session so its DXGI
    // Desktop Duplication objects are released before this session binds its own.
    let preempted = register_session(params.session_id);
    let session_guard = SessionGuard(params.session_id);

    let settings = Arc::clone(&params.settings);
    let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
    // Control ordering and reliable events (including key releases) are never dropped. Video,
    // cursor and audio use separate loss-tolerant queues so a slow sender cannot grow memory.
    let (control_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
    let ctl_tx = EgressControlSender {
        tx: control_tx.clone(),
    };
    let (retx_tx, retx_rx) = mpsc::channel::<(u64, EncodedVideoShard)>(RETRANSMIT_QUEUE_CAPACITY);
    let (shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
    let (cursor_tx, cursor_rx) =
        mpsc::channel::<(u64, prismadesk_proto::CursorFastUpdate)>(CURSOR_QUEUE_CAPACITY);
    let (audio_tx, audio_rx) = mpsc::channel::<(u64, AudioPacket)>(AUDIO_QUEUE_CAPACITY);
    let (init_tx, init_rx) = oneshot::channel::<Result<BackendInfo, String>>();
    let media = Arc::new(MediaGate::new());
    let backend_failed = Arc::new(AtomicBool::new(false));
    let egress_flush = EgressFlush::ordered(control_tx);

    let media_thread = {
        let factory = Arc::clone(&params.backend);
        let settings = Arc::clone(&settings);
        let media = Arc::clone(&media);
        let backend_failed = Arc::clone(&backend_failed);
        let egress_flush = egress_flush.clone();
        let ctl_tx = ctl_tx.clone();
        let session_id = params.session_id;
        match std::thread::Builder::new()
            .name(format!("prisma-media-{session_id}"))
            .spawn(move || {
                media_loop(
                    session_id,
                    factory,
                    settings,
                    media_rx,
                    shard_tx,
                    cursor_tx,
                    audio_tx,
                    ctl_tx,
                    media,
                    backend_failed,
                    egress_flush,
                    init_tx,
                )
            }) {
            Ok(thread) => thread,
            Err(error) => {
                let detail = format!("spawn media thread: {error}");
                let reason = deliver_initialization_failure(transport, source, &detail).await;
                return Err(reason);
            }
        }
    };

    // The backend must exist before the peer can authenticate: its topology goes into AuthResult.
    let info = match init_rx.await {
        Ok(Ok(info)) => info,
        Ok(Err(detail)) => {
            let reason = deliver_initialization_failure(transport, source, &detail).await;
            drop(media_tx);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = media_thread.join();
            })
            .await;
            return Err(reason);
        }
        Err(_) => {
            let reason = deliver_initialization_failure(
                transport,
                source,
                "media thread stopped during startup",
            )
            .await;
            drop(media_tx);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = media_thread.join();
            })
            .await;
            return Err(reason);
        }
    };
    info!(session_id = params.session_id, backend = %info.name, displays = info.topology.displays.len(), "host backend ready");

    // Single sender: control, flush barriers, 0ms cursor fast-path, audio, and retransmits take
    // priority over bulk video shards.
    let egress = tokio::spawn(run_egress_task(
        Arc::clone(transport),
        ctl_rx,
        cursor_rx,
        audio_rx,
        retx_rx,
        shard_rx,
        Arc::clone(&media),
    ));

    let mut state = CtlState {
        authenticated: false,
        auth_failures: 0,
        auth_peer: auth_peer_source_from_path(transport.active_path()),
        auth_throttle: Arc::clone(&PROCESS_AUTH_THROTTLE),
        peer_device_id: None,
        view_mode: SessionViewMode::FullDesktop {
            active_display_ids: Vec::new(),
        },
        topology: info.topology.clone(),
        privacy_updates: None,
        mapped_display_ids: None,
        caps: ClientCaps::default(),
        capabilities_ready: false,
        awaiting_v2: false,
        capability_negotiation_deadline: None,
        tracks: BTreeMap::new(),
        next_track_id: 1,
        track_failures: BTreeMap::new(),
        terminal_displays: BTreeSet::new(),
        streaming: false,
        media,
        application_capture_rejected: false,
        audio_config: None,
    };
    let started = Instant::now();
    let mut last_inbound = Instant::now();
    let mut error_streak = 0u32;
    let mut check = tokio::time::interval(STREAM_CHECK_INTERVAL);
    check.tick().await;
    // Anti-silent-control banner for this session, created only once authentication is accepted.
    let mut banner: Option<SessionBanner> = None;

    let result: Result<(), SessionFailure> = loop {
        if preempted.load(Ordering::Acquire) {
            break Err(SessionFailure::failed(
                "superseded by a newer remote session",
            ));
        }
        let silence_left = PEER_SILENCE_TIMEOUT.saturating_sub(last_inbound.elapsed());
        let recv = recv_from_source(transport, source);

        tokio::select! {
            _ = check.tick() => {
                if !state.authenticated && started.elapsed() > AUTH_TIMEOUT {
                    break Err(SessionFailure::failed("peer never authenticated"));
                }
                if backend_failed.load(Ordering::Relaxed) {
                    // The media thread waited for the egress flush before setting this flag, so
                    // the rejection was already drained and no second flush is needed here.
                    break Err(SessionFailure::failed("host capture/encode failed"));
                }
                if preempted.load(Ordering::Acquire) {
                    break Err(SessionFailure::failed("superseded by a newer remote session"));
                }
                state.absorb_terminal_track_failures(&ctl_tx);
                state.forward_privacy_updates(&ctl_tx);
                if let Err(failure) = sync_tracks_after_capability_timeout(
                    &mut state,
                    &settings,
                    &media_tx,
                    &ctl_tx,
                    Instant::now(),
                )
                .await
                {
                    break Err(failure);
                }
                // When no authenticated session owns the displays yet (`0`), any authenticated
                // session with an active path may stream; once an owner is set, only it may.
                let is_owner = STREAM_OWNER.load(Ordering::Acquire) == params.session_id;
                let want = state.authenticated
                    && state.capabilities_ready
                    && transport.active_path().is_some()
                    && (is_owner || STREAM_OWNER.load(Ordering::Acquire) == 0);
                if want != state.streaming {
                    state.streaming = want;
                    state.update_streaming(&media_tx, settings.target_fps);
                    info!(session_id = params.session_id, streaming = want, "video streaming toggled");
                }
            }
            received = tokio::time::timeout(silence_left, recv) => {
                let received = match received {
                    Ok(r) => r,
                    Err(_) => break Err(SessionFailure::failed("peer silent for 15 s")),
                };
                match received {
                    Recv::Event(ev) => {
                        let now = Instant::now();
                        last_inbound = now;
                        error_streak = 0;
                        // Refresh the observed source before handling the event; relay paths
                        // report the shared relay address and therefore fall back to the
                        // global auth budget only.
                        state.auth_peer = auth_peer_source_from_path(transport.active_path());
                        match handle_event(params, &settings, &info, &mut state, ev, &media_tx, &ctl_tx, &retx_tx, now).await {
                            Ok(()) => {
                                // Show the banner only after authentication was accepted; rejected
                                // or unauthenticated connections never reach this state.
                                if state.authenticated && banner.is_none() {
                                    let peer = state
                                        .peer_device_id
                                        .as_deref()
                                        .unwrap_or(params.peer_hint.as_str());
                                    banner = Some(SessionBanner::show(params.session_id, peer));
                                }
                            }
                            Err(failure) => break Err(failure),
                        }
                    }
                    Recv::Idle => {}
                    Recv::Closed => {
                        break Err(SessionFailure::failed(
                            "direct-LAN listener closed the session",
                        ));
                    }
                    Recv::Failed(err) => {
                        error_streak += 1;
                        debug!(session_id = params.session_id, "discarding inbound datagram: {err}");
                        // Briefly back off so repeated malformed datagrams cannot spin the loop.
                        if error_streak > 200 {
                            break Err(SessionFailure::failed(format!("transport error: {err}")));
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
    };

    // Hide this session's banner as soon as the loop exits, before tearing down the media thread.
    drop(banner);
    // Stop the producer first. While its thread finishes (possibly waiting for its own bounded
    // rejection flush), this sole inbound receiver continues to process client ACKs.
    let _ = media_tx.send(MediaCmd::Shutdown);
    drop(media_tx);
    let mut join = Box::pin(tokio::task::spawn_blocking(move || {
        let _ = media_thread.join();
    }));
    let mut inbound_open = true;
    let mut recv = Box::pin(recv_from_source(transport, source));
    loop {
        tokio::select! {
            _ = &mut join => break,
            event = recv.as_mut(), if inbound_open => {
                match event {
                    Recv::Event(_) | Recv::Idle => {
                        drop(recv);
                        recv = Box::pin(recv_from_source(transport, source));
                    }
                    Recv::Closed => inbound_open = false,
                    Recv::Failed(_) => {
                        drop(recv);
                        recv = Box::pin(recv_from_source(transport, source));
                    }
                }
            }
        }
    }
    drop(recv);

    // Every producer has stopped, so this is the final control/flush FIFO barrier. Only after its
    // reliable ACK outcome (or bounded timeout) may the single egress task be aborted.
    let should_flush = result
        .as_ref()
        .err()
        .is_some_and(|failure| failure.rejection_queued)
        || transport.pending_reliable_control_count() > 0;
    if should_flush {
        let outcome = flush_egress_pumping_inbound(
            transport,
            source,
            &egress_flush,
            EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
        )
        .await;
        log_flush_outcome(&outcome, "session teardown flush");
    }
    drop(ctl_tx);
    egress.abort();
    drop(session_guard);
    result.map_err(|failure| failure.reason)
}

/// Serializes every outbound datagram onto the session transport. Control and flush barriers
/// share one FIFO; cursor, audio, retransmits and bounded video bursts remain lower priority.
#[allow(clippy::too_many_arguments)]
async fn run_egress_task(
    transport: Arc<HybridSessionTransport>,
    mut ctl_rx: mpsc::UnboundedReceiver<EgressControlItem>,
    mut cursor_rx: mpsc::Receiver<(u64, prismadesk_proto::CursorFastUpdate)>,
    mut audio_rx: mpsc::Receiver<(u64, AudioPacket)>,
    mut retx_rx: mpsc::Receiver<(u64, EncodedVideoShard)>,
    shard_rx: media_flow::AsyncVideoReceiver<(u64, Vec<EncodedVideoShard>)>,
    media: Arc<MediaGate>,
) {
    let (mut ctl_open, mut cur_open, mut aud_open, mut retx_open, mut shard_open) =
        (true, true, true, true, true);
    let mut pending_shards: Option<(u64, Vec<EncodedVideoShard>, usize)> = None;
    let mut last_control_send_error: Option<String> = None;
    loop {
        let mut priority_handled = false;
        tokio::select! { biased;
            item = ctl_rx.recv(), if ctl_open => {
                priority_handled = true;
                match item {
                    Some(EgressControlItem::Control(message)) => {
                        if let Err(error) = transport.send_control(&message).await {
                            warn!(%error, "reliable control send failed");
                            last_control_send_error = Some(error.to_string());
                        }
                    }
                    Some(EgressControlItem::Flush(request)) => {
                        let deadline = Instant::now() + EGRESS_FLUSH_TIMEOUT;
                        loop {
                            let pending_control = transport.pending_reliable_control_count();
                            if pending_control == 0 || Instant::now() >= deadline {
                                request.complete(EgressFlushOutcome {
                                    acknowledged: pending_control == 0,
                                    pending_control,
                                    send_error: last_control_send_error.take(),
                                });
                                break;
                            }
                            // The control task is still the sole inbound receiver and pumps ACKs.
                            tokio::time::sleep(EGRESS_FLUSH_POLL_INTERVAL).await;
                        }
                    }
                    None => ctl_open = false,
                }
            },
            cursor = cursor_rx.recv(), if cur_open => {
                priority_handled = true;
                match cursor {
                    Some((epoch, cursor)) => {
                        let _ = media.send_if_current(epoch, transport.send_cursor(&cursor)).await;
                    }
                    None => cur_open = false,
                }
            },
            audio = audio_rx.recv(), if aud_open => {
                priority_handled = true;
                match audio {
                    Some((epoch, pkt)) => {
                        let _ = media.send_if_current(epoch, transport.send_audio(&pkt)).await;
                    }
                    None => aud_open = false,
                }
            },
            shard = retx_rx.recv(), if retx_open => {
                priority_handled = true;
                match shard {
                    Some((epoch, shard)) => {
                        let _ = media.send_if_current(epoch, transport.send_video_shard(&shard)).await;
                    }
                    None => retx_open = false,
                }
            },
            batch = shard_rx.recv(), if shard_open && pending_shards.is_none() => match batch {
                Some((epoch, shards)) => pending_shards = Some((epoch, shards, 0)),
                None => shard_open = false,
            },
            // Recheck reliable control and other priority queues after every small video burst.
            _ = tokio::task::yield_now(), if pending_shards.is_some() => {},
        }
        if !priority_handled {
            let finished = if let Some((epoch, shards, offset)) = pending_shards.as_mut() {
                let Some((start, end)) = media_flow::video_burst_range(*offset, shards.len())
                else {
                    pending_shards = None;
                    continue;
                };
                let mut valid = true;
                for shard in &shards[start..end] {
                    let Some(result) = media
                        .send_if_current(*epoch, transport.send_video_shard(shard))
                        .await
                    else {
                        valid = false;
                        break;
                    };
                    if let Err(err) = result {
                        if !matches!(err, NetError::NoActiveTransportPath) {
                            warn!("video shard send failed: {err}");
                        }
                        valid = false;
                        break;
                    }
                }
                *offset = end;
                !valid || *offset >= shards.len()
            } else {
                false
            };
            if finished {
                pending_shards = None;
            }
        }
        if !ctl_open && !cur_open && !aud_open && !retx_open && !shard_open {
            break;
        }
    }
}

/// RAII guard that unregisters the session (and frees display ownership) on every exit path.
struct SessionGuard(u64);

impl Drop for SessionGuard {
    fn drop(&mut self) {
        unregister_session(self.0);
    }
}

/// Keeps the anti-silent-control banner visible while an authenticated session is alive.
///
/// On Windows this delegates to `prismadesk_host`'s topmost GDI banner; other platforms keep a
/// no-op guard so the session loop stays platform-independent. Dropping it hides this session's
/// entry, which happens on every exit path of `run_inner` (or when the session task is aborted).
struct SessionBanner {
    #[cfg(windows)]
    _guard: prismadesk_host::ControlBannerGuard,
}

impl SessionBanner {
    /// Shows the banner for `session_id` labeled with `peer`; dropping the value hides it.
    fn show(session_id: u64, peer: &str) -> Self {
        #[cfg(windows)]
        {
            Self {
                _guard: prismadesk_host::show_control_banner(session_id, peer),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (session_id, peer);
            Self {}
        }
    }
}

/// Session-ending failure returned by [`handle_event`].
#[derive(Debug)]
struct SessionFailure {
    /// Human-readable reason reported in logs and the session-ended event.
    reason: String,
    /// Whether a rejected `AuthResult` was already queued on the control channel; `run_inner`
    /// then flushes the egress task before aborting it so the rejection is not dropped.
    rejection_queued: bool,
}

impl SessionFailure {
    /// A session failure that queued a rejected `AuthResult` for the peer.
    fn rejected(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            rejection_queued: true,
        }
    }

    /// A session failure with no queued rejection to flush.
    fn failed(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            rejection_queued: false,
        }
    }
}

/// Queues a rejected `AuthResult` with a concrete reason and returns the matching failure so
/// the session loop flushes the egress task before tearing it down.
fn reject_with_reason<S: ControlSend>(ctl_tx: &S, reason: String) -> SessionFailure {
    // Clients distinguish host capture/encode faults from authentication rejections by this
    // prefix, so every host termination reason emitted here carries it exactly once.
    let reason = host_failure_reason(&reason);
    warn!("rejecting session: {reason}");
    let queued = ctl_tx
        .send(ControlMessage::AuthResult {
            accepted: false,
            reason: reason.clone(),
            host_gpu_name: String::new(),
            topology: None,
        })
        .is_ok();
    SessionFailure {
        reason,
        rejection_queued: queued,
    }
}

/// Handles one [`InboundMediaEvent`] from the transport and updates control state.
///
/// Control messages requiring an authenticated session are dropped until `Authenticate` succeeds.
/// Successful authentication claims display ownership and announces `AuthResult`, then syncs
/// tracks; a rejected authentication sends `AuthResult` and fails the session after a short
/// delay so the reply can leave. Video feedback either retransmits cached shards, forwards a
/// keyframe / invalidation request to the media thread, or updates decoder capabilities and
/// resyncs tracks. Virtual-display commands wait for the media thread reply, emit
/// `DisplayTopologyChanged`, `DisplayMappingReport` and `PrivacyModeStatus` as applicable, and
/// resync tracks. Non-control events are logged and ignored.
///
/// # Errors
///
/// Returns a [`SessionFailure`] when authentication is rejected or when syncing tracks fails
/// (the media thread is gone, or a track configuration command returns an error); a rejected
/// `AuthResult` carrying the concrete reason is queued before returning.
#[allow(clippy::too_many_arguments)]
async fn handle_event<S: ControlSend + Sync>(
    params: &SessionParams,
    settings: &HostSettings,
    info: &BackendInfo,
    state: &mut CtlState,
    event: InboundMediaEvent,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
    retx_tx: &mpsc::Sender<(u64, EncodedVideoShard)>,
    now: Instant,
) -> Result<(), SessionFailure> {
    let msg = match event {
        InboundMediaEvent::Control(msg) => msg,
        InboundMediaEvent::PathPromoted(path) => {
            info!(session_id = params.session_id, tier = ?path.tier, relayed = path.is_relayed, remote = %path.remote_addr, "transport path ready");
            return Ok(());
        }
        InboundMediaEvent::VideoShard { .. }
        | InboundMediaEvent::Audio(_)
        | InboundMediaEvent::Cursor(_) => {
            debug!(
                session_id = params.session_id,
                "ignoring reverse media from peer"
            );
            return Ok(());
        }
    };

    if msg.requires_authenticated_session() && !state.authenticated {
        debug!(
            session_id = params.session_id,
            "dropping unauthenticated control message"
        );
        return Ok(());
    }

    match msg {
        ControlMessage::Authenticate {
            device_id,
            password_proof_sha256,
            requested_mode,
        } => {
            // Keep the per-session retry budget, but never gate on the self-reported
            // `device_id`: only the observed direct source IP and the process-wide global
            // bucket can throttle attempts. A correct password is accepted unless this session
            // itself exhausted its retry budget or a source/global backoff is active, and a
            // successful auth clears the source + global accounting.
            let session_limit_reached = state.auth_failures >= AUTH_MAX_FAILURES_PER_SESSION;
            let passwordless = settings
                .password
                .as_deref()
                .is_none_or(|password| password.is_empty());
            // Hold the throttle lock across gate-check, verification and accounting so
            // concurrent sessions cannot race past the same failure budget. Keep the guard in
            // this synchronous block so it is never held across an await point.
            let (accepted, rate_limited, failure_outcome) = {
                let throttle_handle = Arc::clone(&state.auth_throttle);
                let mut throttle = throttle_handle.lock();
                let mut rate_limited: Option<Duration> = None;
                let mut failure_outcome = AuthFailureOutcome::default();
                let accepted = if passwordless {
                    true
                } else if session_limit_reached {
                    false
                } else if let Some(remaining) = throttle.gate_remaining(state.auth_peer, now) {
                    rate_limited = Some(remaining);
                    false
                } else if verify_password(
                    settings.password.as_deref(),
                    &password_proof_sha256,
                    params.session_id,
                ) {
                    true
                } else {
                    failure_outcome = throttle.record_failure(state.auth_peer, now);
                    state.auth_failures = state.auth_failures.saturating_add(1);
                    false
                };
                if accepted {
                    throttle.record_success(state.auth_peer);
                }
                (accepted, rate_limited, failure_outcome)
            };
            // Application window capture is not implemented yet; reject the request instead of
            // accepting the session and streaming a desktop display in its place.
            let unsupported_mode =
                accepted && matches!(&requested_mode, SessionViewMode::SeamlessApp { .. });
            let accepted = accepted && !unsupported_mode;
            if accepted {
                state.auth_failures = 0;
                state.peer_device_id = Some(device_id.clone());
                // Newest authenticated session wins the physical displays: preempt older live
                // sessions so their DXGI Desktop Duplication objects are released immediately.
                claim_display_ownership(params.session_id);
                state.view_mode = requested_mode;
                state.capabilities_ready = false;
                state.awaiting_v2 = false;
                state.capability_negotiation_deadline = Some(now + CAPABILITY_NEGOTIATION_TIMEOUT);
                state.streaming = false;
                state.update_streaming(media_tx, settings.target_fps);
                let _ = params.events.send(HostEvent::SessionAuthenticated {
                    session_id: params.session_id,
                    peer_device_id: device_id.clone(),
                });
                info!(session_id = params.session_id, peer = %device_id, "peer authenticated");
            }
            let reason = if unsupported_mode {
                warn!(
                    session_id = params.session_id,
                    peer = %device_id,
                    "peer authentication rejected: seamless application capture is not implemented"
                );
                SEAMLESS_APP_UNSUPPORTED_REASON.to_string()
            } else if accepted {
                "authenticated".to_string()
            } else if session_limit_reached {
                warn!(
                    session_id = params.session_id,
                    peer = %device_id,
                    failures = state.auth_failures,
                    "peer authentication rejected: per-session retry limit reached"
                );
                AUTH_LOCKED_REASON.to_string()
            } else if let Some(remaining) = rate_limited {
                warn!(
                    session_id = params.session_id,
                    peer = %device_id,
                    peer_source = ?state.auth_peer,
                    retry_after_secs = remaining.as_secs().max(1),
                    "peer authentication rejected: throttled by source/global auth bucket"
                );
                AUTH_LOCKED_REASON.to_string()
            } else {
                warn!(
                    session_id = params.session_id,
                    peer = %device_id,
                    peer_source = ?state.auth_peer,
                    failures = state.auth_failures,
                    source_locked = failure_outcome.source_locked,
                    global_locked = failure_outcome.global_locked,
                    "peer authentication rejected: invalid access password"
                );
                if state.auth_failures >= AUTH_MAX_FAILURES_PER_SESSION {
                    AUTH_LOCKED_REASON.to_string()
                } else {
                    "invalid access password".to_string()
                }
            };
            state.authenticated = accepted;
            if unsupported_mode {
                reject_application_capture(state, settings, media_tx, ctl_tx).await?;
                state.streaming = false;
            }
            let _ = ctl_tx.send(ControlMessage::AuthResult {
                accepted,
                reason: reason.clone(),
                host_gpu_name: advertised_host_gpu_name(info),
                topology: accepted.then(|| state.topology.clone()),
            });
            if !accepted {
                // Give the rejection a moment to leave before the session is torn down. Returning
                // a failure stops the session loop, flushes the egress task, aborts it and
                // releases the transport, so the peer cannot retry on this connection.
                tokio::time::sleep(Duration::from_millis(300)).await;
                return Err(SessionFailure::rejected(format!(
                    "authentication rejected: {reason}"
                )));
            }
            sync_tracks_if_capabilities_ready(state, settings, media_tx, ctl_tx).await?;
        }
        ControlMessage::Ping { client_send_us } => {
            let _ = ctl_tx.send(ControlMessage::Pong {
                client_send_us,
                host_recv_us: now_us(),
            });
        }
        ControlMessage::VideoFeedback(feedback) => match feedback {
            VideoFeedback::SelectiveNack {
                track_id,
                frame_id,
                missing_shards,
            } => {
                let found = state
                    .media
                    .cache
                    .lock()
                    .lookup(track_id, frame_id, &missing_shards);
                debug!(
                    track_id,
                    frame_id,
                    requested = missing_shards.len(),
                    retransmitted = found.len(),
                    "selective NACK"
                );
                for shard in found {
                    let _ = retx_tx.try_send((state.media.current(), shard));
                }
            }
            VideoFeedback::SelectiveNackSubstream {
                track_id,
                substream_id,
                frame_id,
                missing_shards,
            } => {
                let found = state.media.cache.lock().lookup_substream(
                    track_id,
                    substream_id,
                    frame_id,
                    &missing_shards,
                );
                for shard in found {
                    let _ = retx_tx.try_send((state.media.current(), shard));
                }
            }
            VideoFeedback::RequestKeyframe { track_id } => {
                if let Some(display_id) = state.tracks.get(&track_id).copied() {
                    let _ = media_tx.send(MediaCmd::ForceKeyframe { display_id });
                }
            }
            VideoFeedback::InvalidateReferenceFrame {
                track_id,
                damaged_frame_id,
                last_good_frame_id,
            } => {
                if let Some(display_id) = state.tracks.get(&track_id).copied() {
                    let _ = media_tx.send(MediaCmd::Invalidate {
                        display_id,
                        damaged_frame_id,
                        last_good_frame_id,
                    });
                }
            }
            VideoFeedback::ClientCodecCapabilities {
                supports_hevc_444_hw,
                supports_av1_444_hw,
                supports_dual_nv12_shader,
                supports_hdr10,
                max_refresh_hz,
            } => {
                state.caps = ClientCaps {
                    supports_hevc_444_hw,
                    supports_av1_444_hw,
                    supports_dual_nv12_shader,
                    supports_hdr10,
                    max_refresh_hz,
                    supports_420: None,
                };
                if state.capabilities_ready {
                    // Once ready, later legacy feedback is an ordinary reconfiguration.
                    sync_tracks(state, settings, media_tx, ctl_tx).await?;
                } else {
                    // This host advertised V2, so even legacy-first clients get a bounded chance
                    // for their subsequent V2 message before any track or media is started.
                    state.awaiting_v2 = true;
                    state.capability_negotiation_deadline = Some(now + CAPABILITY_V2_GRACE);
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
                state.caps = ClientCaps {
                    supports_hevc_444_hw,
                    supports_av1_444_hw,
                    supports_dual_nv12_shader,
                    supports_hdr10,
                    max_refresh_hz,
                    supports_420: Some(supports_420),
                };
                state.capabilities_ready = true;
                state.awaiting_v2 = false;
                state.capability_negotiation_deadline = None;
                sync_tracks(state, settings, media_tx, ctl_tx).await?;
            }
        },
        ControlMessage::InputBatch(events) => {
            if !events.is_empty() {
                let _ = media_tx.send(MediaCmd::Input(events));
            }
        }
        ControlMessage::SwitchViewMode(mode) => {
            if let SessionViewMode::SeamlessApp { app_id, .. } = &mode {
                // WGC window, menu-tree and process-isolated audio capture are not implemented.
                // Reject instead of falling back to a desktop display, stop every existing track
                // and mute audio until the peer explicitly asks for full desktop again.
                warn!(
                    session_id = params.session_id,
                    app_id = %app_id,
                    "rejecting unsupported seamless application view mode"
                );
                reject_application_capture(state, settings, media_tx, ctl_tx).await?;
                let _ = ctl_tx.send(ControlMessage::SeamlessEvent(
                    SeamlessWindowEvent::AppLaunchFailed {
                        app_id: app_id.clone(),
                        reason: SEAMLESS_APP_UNSUPPORTED_REASON.to_string(),
                    },
                ));
                return Ok(());
            }
            let restore_audio = state.application_capture_rejected;
            state.application_capture_rejected = false;
            state.mapped_display_ids = None;
            state.view_mode = mode;
            if restore_audio {
                let (enabled, codec, sample_rate_hz, channels) =
                    state
                        .audio_config
                        .unwrap_or((true, AudioCodec::PcmI16Lossless, 48_000, 2));
                let _ = media_tx.send(MediaCmd::AudioConfig {
                    enabled,
                    codec,
                    sample_rate_hz,
                    channels,
                });
            }
            sync_tracks_if_capabilities_ready(state, settings, media_tx, ctl_tx).await?;
        }
        ControlMessage::Power(cmd) => {
            let _ = media_tx.send(MediaCmd::Power(cmd));
        }
        ControlMessage::VirtualDisplay(cmd) => {
            let reconcile_request = match &cmd {
                VirtualDisplayCommand::ReconcileClientDisplays {
                    request_id,
                    displays,
                    ..
                } => Some((*request_id, displays.clone())),
                _ => None,
            };
            let failure_report = |detail: &str| {
                reconcile_request.as_ref().map(|(request_id, displays)| {
                    DisplayMappingReport::failed(*request_id, displays, detail)
                })
            };
            let privacy_updates = is_privacy_command(&cmd).then(|| {
                let (tx, rx) = std_mpsc::channel();
                state.privacy_updates = Some(rx);
                tx
            });
            let (reply_tx, reply_rx) = oneshot::channel();
            if media_tx
                .send(MediaCmd::VirtualDisplay {
                    cmd,
                    privacy_updates,
                    reply: reply_tx,
                })
                .is_err()
            {
                if let Some(report) = failure_report("media thread stopped before execution") {
                    state.mapped_display_ids = Some(Vec::new());
                    remove_all_tracks_without_backend(state, ctl_tx);
                    let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                }
                warn!("media thread stopped before virtual display command");
                return Ok(());
            }
            match reply_rx.await {
                Ok(Ok((new_topology, privacy_status, mapping_report))) => {
                    state.topology = new_topology.clone();
                    let _ = ctl_tx.send(ControlMessage::DisplayTopologyChanged(new_topology));
                    if let Some(report) = mapping_report {
                        let mut seen = std::collections::BTreeSet::new();
                        let mapped_ids = report
                            .entries
                            .iter()
                            .filter(|entry| entry.status != DisplayMappingStatus::Failed)
                            .filter_map(|entry| entry.applied.as_ref())
                            .filter(|display| !display.is_seamless_sandbox)
                            .map(|display| display.display_id)
                            .filter(|display_id| seen.insert(*display_id))
                            .collect();
                        state.mapped_display_ids = Some(mapped_ids);
                        let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                    }
                    if let Some(status) = privacy_status {
                        let _ = ctl_tx.send(privacy_status_message(status));
                    }
                    sync_tracks_if_capabilities_ready(state, settings, media_tx, ctl_tx).await?;
                }
                Ok(Err(err)) => {
                    if let Some(report) = failure_report(&err) {
                        state.mapped_display_ids = Some(Vec::new());
                        let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                        sync_tracks_if_capabilities_ready(state, settings, media_tx, ctl_tx)
                            .await?;
                    }
                    warn!("virtual display command failed: {err}");
                }
                Err(err) => {
                    let detail = err.to_string();
                    if let Some(report) = failure_report(&detail) {
                        state.mapped_display_ids = Some(Vec::new());
                        remove_all_tracks_without_backend(state, ctl_tx);
                        let _ = ctl_tx.send(ControlMessage::DisplayMappingReport(report));
                    }
                    warn!("virtual display command reply failed: {err}");
                }
            }
        }
        ControlMessage::Clipboard(payload) => {
            let _ = media_tx.send(MediaCmd::SetClipboard(payload));
        }
        ControlMessage::ClipboardRequest { format } => {
            let _ = media_tx.send(MediaCmd::RequestClipboard { format });
        }
        ControlMessage::AudioConfig {
            enabled,
            codec,
            sample_rate_hz,
            channels,
        } => {
            state.audio_config = Some((enabled, codec, sample_rate_hz, channels));
            if !state.application_capture_rejected {
                let _ = media_tx.send(MediaCmd::AudioConfig {
                    enabled,
                    codec,
                    sample_rate_hz,
                    channels,
                });
            }
        }
        other => debug!(
            session_id = params.session_id,
            ?other,
            "ignoring control message"
        ),
    }
    Ok(())
}

impl CtlState {
    fn forward_privacy_updates<S: ControlSend>(&mut self, ctl_tx: &S) {
        if self.authenticated
            && let Some(updates) = &self.privacy_updates
            && let Some((blank, status)) = updates.try_iter().last()
        {
            if self.topology.privacy_blank_screen != blank {
                self.topology.privacy_blank_screen = blank;
                let _ = ctl_tx.send(ControlMessage::DisplayTopologyChanged(
                    self.topology.clone(),
                ));
            }
            let _ = ctl_tx.send(privacy_status_message(status));
        }
    }

    /// Consumes track failures reported by the media thread: terminal failures stop announcing
    /// and reconfiguring the failed display for the rest of the session, while budget-quarantined
    /// tracks are forgotten without marking the display permanently terminal so an explicit
    /// reconfiguration can retry it.
    fn absorb_terminal_track_failures<S: ControlSend>(&mut self, ctl_tx: &S) {
        for (track_id, display_id, error) in self.media.take_terminal_tracks() {
            self.absorb_track_failure(ctl_tx, track_id, display_id, error, true);
        }
        for (track_id, display_id, error) in self.media.take_quarantined_tracks() {
            self.absorb_track_failure(ctl_tx, track_id, display_id, error, false);
        }
    }

    /// Removes the failed track (and any stale track for the same display) from the control
    /// map. The media thread already announced the failed track, so only stale track ids are
    /// sent to the peer as `RemoveVideoTrack`.
    fn absorb_track_failure<S: ControlSend>(
        &mut self,
        ctl_tx: &S,
        track_id: u16,
        display_id: u32,
        error: String,
        terminal: bool,
    ) {
        self.track_failures
            .insert(display_id, (track_id, error.clone()));
        if terminal {
            self.terminal_displays.insert(display_id);
        }
        let stale: Vec<u16> = self
            .tracks
            .iter()
            .filter(|(_, d)| **d == display_id)
            .map(|(track, _)| *track)
            .collect();
        for stale_track in stale {
            self.tracks.remove(&stale_track);
            if stale_track != track_id {
                let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack {
                    track_id: stale_track,
                });
            }
        }
        if terminal {
            warn!(
                track_id,
                display_id, "terminal video track failure reported to control layer: {error}"
            );
        } else {
            warn!(
                track_id,
                display_id,
                "quarantined video track failure reported to control layer (retryable): {error}"
            );
        }
    }

    fn update_streaming(&self, media_tx: &std_mpsc::Sender<MediaCmd>, fps: u16) {
        let _ = media_tx.send(MediaCmd::SetStreaming {
            on: self.streaming && !self.application_capture_rejected && !self.tracks.is_empty(),
            epoch: self.media.current(),
            tracks: self.tracks.iter().map(|(t, d)| (*t, *d)).collect(),
            fps,
        });
    }
}

/// Revoke in-flight work before announcing either a failed switch or a rejected Authenticate.
async fn reject_application_capture<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
) -> Result<(), SessionFailure> {
    state.media.invalidate();
    state.application_capture_rejected = true;
    let _ = media_tx.send(MediaCmd::AudioConfig {
        enabled: false,
        codec: AudioCodec::PcmI16Lossless,
        sample_rate_hz: 48_000,
        channels: 2,
    });
    sync_tracks_preserving_epoch(state, settings, media_tx, ctl_tx).await
}

/// Announces `RemoveVideoTrack` for every tracked display and clears the track map when the
/// media thread is no longer available to close encoders.
fn remove_all_tracks_without_backend<S: ControlSend>(state: &mut CtlState, ctl_tx: &S) {
    for track_id in state.tracks.keys().copied().collect::<Vec<_>>() {
        let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
    }
    state.tracks.clear();
}

/// Resolves which `display_id`s should be streamed for `view_mode`.
///
/// For `SessionViewMode::FullDesktop`, listed `active_display_ids` are filtered against the
/// known displays; when `active_display_ids` is empty, all non-sandbox displays are streamed
/// simultaneously so multi-monitor clients immediately receive every screen, and if every display
/// is a sandbox display the first display is used as the fallback. A non-empty list whose ids are
/// all unknown yields an empty selection instead of falling back to every monitor.
/// For `SessionViewMode::SeamlessApp`, no display is selected: application window capture is not
/// implemented, and falling back to any desktop display (including the seamless sandbox) would
/// expose the rest of the desktop under an application track.
pub fn select_wanted_displays(topology: &DisplayTopology, view_mode: &SessionViewMode) -> Vec<u32> {
    let primary = topology
        .displays
        .iter()
        .find(|d| d.is_primary && !d.is_seamless_sandbox)
        .or_else(|| topology.displays.iter().find(|d| !d.is_seamless_sandbox))
        .or_else(|| topology.displays.first())
        .map(|d| d.display_id);
    let known: Vec<u32> = topology.displays.iter().map(|d| d.display_id).collect();
    match view_mode {
        SessionViewMode::FullDesktop { active_display_ids } => {
            let picked: Vec<u32> = active_display_ids
                .iter()
                .copied()
                .filter(|id| known.contains(id))
                .collect();
            if picked.is_empty() && active_display_ids.is_empty() {
                let all_non_sandbox: Vec<u32> = topology
                    .displays
                    .iter()
                    .filter(|d| !d.is_seamless_sandbox)
                    .map(|d| d.display_id)
                    .collect();
                if all_non_sandbox.is_empty() {
                    primary.into_iter().collect()
                } else {
                    all_non_sandbox
                }
            } else {
                picked
            }
        }
        SessionViewMode::SeamlessApp { .. } => Vec::new(),
    }
}

/// Returns whether a track configuration error starts with the terminal video encode prefix so
/// the session stops only that track instead of rejecting the whole session.
fn is_terminal_track_config_error(message: &str) -> bool {
    message.starts_with(TERMINAL_VIDEO_ENCODE_PREFIX)
}

/// Authentication, view and topology changes wait for capability negotiation. V2, either timeout,
/// and capability messages received after readiness call sync_tracks directly; legacy-first peers
/// otherwise remain in their bounded V2 grace window.
async fn sync_tracks_if_capabilities_ready<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
) -> Result<(), SessionFailure> {
    if state.capabilities_ready {
        sync_tracks(state, settings, media_tx, ctl_tx).await?;
    }
    Ok(())
}

/// Driven by the existing housekeeping tick; injected timestamps make the two-second fallback
/// deterministic in tests without sleeping.
async fn sync_tracks_after_capability_timeout<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
    now: Instant,
) -> Result<bool, SessionFailure> {
    if !state.authenticated || state.capabilities_ready {
        return Ok(false);
    }
    let Some(deadline) = state.capability_negotiation_deadline else {
        return Ok(false);
    };
    if now < deadline {
        return Ok(false);
    }
    state.capabilities_ready = true;
    state.awaiting_v2 = false;
    state.capability_negotiation_deadline = None;
    sync_tracks(state, settings, media_tx, ctl_tx).await?;
    Ok(true)
}

/// Revokes queued media and cached retransmissions before every ordinary track sync. The
/// application-capture rejection path performs its own invalidation and calls the inner function.
async fn sync_tracks<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
) -> Result<(), SessionFailure> {
    state.media.invalidate();
    sync_tracks_preserving_epoch(state, settings, media_tx, ctl_tx).await
}

/// Brings the track set in line with the current selection and reconfigures every encoder.
async fn sync_tracks_preserving_epoch<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
) -> Result<(), SessionFailure> {
    state.absorb_terminal_track_failures(ctl_tx);
    let view_wanted = if state.application_capture_rejected {
        Vec::new()
    } else {
        select_wanted_displays(&state.topology, &state.view_mode)
    };
    // Keep the pre-terminal selection: an empty selection is intentional, while a non-empty
    // selection with no surviving tracks is a host failure and must be rejected explicitly.
    let selected: Vec<u32> = if let Some(allowed) = &state.mapped_display_ids {
        view_wanted
            .into_iter()
            .filter(|id| allowed.contains(id))
            .collect()
    } else {
        view_wanted
    };
    let wanted: Vec<u32> = selected
        .iter()
        .copied()
        .filter(|display_id| !state.terminal_displays.contains(display_id))
        .collect();

    // Remove announcements for every track no longer eligible. Backend Close is issued separately
    // exactly once for every display that leaves the selection, including failed tracks already
    // absent from the active map.
    let stale_tracks: Vec<(u16, u32)> = state
        .tracks
        .iter()
        .filter(|(_, display)| !wanted.contains(display))
        .map(|(track, display)| (*track, *display))
        .collect();
    for (track_id, _) in &stale_tracks {
        state.tracks.remove(track_id);
        let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack {
            track_id: *track_id,
        });
    }
    let mut known_displays = BTreeSet::new();
    known_displays.extend(stale_tracks.iter().map(|(_, display)| *display));
    known_displays.extend(state.track_failures.keys().copied());
    known_displays.extend(state.terminal_displays.iter().copied());
    known_displays.retain(|display_id| !selected.contains(display_id));
    for display_id in known_displays {
        let _ = media_tx.send(MediaCmd::Close { display_id });
        state.track_failures.remove(&display_id);
        state.terminal_displays.remove(&display_id);
    }

    for display_id in wanted {
        let track_id = match state.tracks.iter().find(|(_, d)| **d == display_id) {
            Some((track, _)) => *track,
            None => {
                let track = state.next_track_id;
                let Some(next) = state.next_track_id.checked_add(1) else {
                    return Err(reject_with_reason(
                        ctl_tx,
                        "session video track id space exhausted".to_string(),
                    ));
                };
                state.next_track_id = next;
                state.tracks.insert(track, display_id);
                track
            }
        };
        let profile_generation = state.media.begin_track_profile(track_id);
        let (reply_tx, reply_rx) = oneshot::channel();
        if media_tx
            .send(MediaCmd::Configure {
                track_id,
                display_id,
                caps: state.caps,
                quality: settings.quality,
                target_fps: settings.target_fps,
                max_bitrate_kbps: settings.max_bitrate_kbps,
                reply: reply_tx,
            })
            .is_err()
        {
            return Err(reject_with_reason(
                ctl_tx,
                format!(
                    "media thread stopped while configuring video track {track_id} (display {display_id})"
                ),
            ));
        }
        let profile = match reply_rx.await {
            Ok(Ok(profile)) => profile,
            Ok(Err(err)) if is_terminal_track_config_error(&err) => {
                state
                    .media
                    .record_terminal_track(track_id, display_id, err.clone());
                state
                    .track_failures
                    .insert(display_id, (track_id, err.clone()));
                state.terminal_displays.insert(display_id);
                state.tracks.remove(&track_id);
                let _ = media_tx.send(MediaCmd::Close { display_id });
                let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
                warn!(
                    track_id,
                    display_id,
                    "terminal video track reconfigure failure; stopping only this track: {err}"
                );
                continue;
            }
            Ok(Err(err)) => {
                return Err(reject_with_reason(
                    ctl_tx,
                    format!(
                        "video track {track_id} (display {display_id}) configuration failed: {err}"
                    ),
                ));
            }
            Err(_) => {
                return Err(reject_with_reason(
                    ctl_tx,
                    format!(
                        "media thread stopped before replying for video track {track_id} (display {display_id})"
                    ),
                ));
            }
        };
        state.track_failures.remove(&display_id);
        info!(
            track_id,
            display_id,
            codec = ?profile.codec,
            chroma = ?profile.chroma,
            requested_quality = ?settings.quality,
            actual_quality = ?profile.quality_mode,
            width = profile.width,
            height = profile.height,
            fps = profile.target_fps,
            "video track configured"
        );
        if settings.quality == EncodeQualityMode::HardwareLossless
            && profile.quality_mode != settings.quality
        {
            warn!(
                track_id,
                display_id,
                requested_quality = ?settings.quality,
                actual_quality = ?profile.quality_mode,
                codec = ?profile.codec,
                chroma = ?profile.chroma,
                reason = "negotiated codec/chroma cannot provide HEVC 4:4:4 const-QP-0 lossless",
                "video quality request degraded"
            );
        }
        // The media thread may have announced a fallback after releasing the configure reply.
        // Never let this older profile overwrite that newer announcement at the client.
        if state
            .media
            .track_profile_is_current(track_id, profile_generation)
        {
            let _ = ctl_tx.send(ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
                track_id,
                target_id: display_id as u64,
                codec: profile.codec,
                chroma: profile.chroma,
                bit_depth: profile.bit_depth,
                quality_mode: profile.quality_mode,
                width: profile.width,
                height: profile.height,
                target_fps: profile.target_fps,
                max_bitrate_kbps: profile.max_bitrate_kbps,
                intra_refresh: profile.intra_refresh,
            }));
        }
    }

    if state.tracks.is_empty() && !selected.is_empty() {
        let mut failures: Vec<(u16, u32, String)> = selected
            .iter()
            .filter_map(|display_id| {
                state
                    .track_failures
                    .get(display_id)
                    .map(|(track_id, error)| (*track_id, *display_id, error.clone()))
            })
            .collect();
        failures.sort_by_key(|(track_id, _, _)| *track_id);
        let detail = if failures.is_empty() {
            "selected displays have no active video track".to_string()
        } else {
            failures
                .into_iter()
                .map(|(track_id, display_id, error)| {
                    format!("track {track_id} (display {display_id}): {error}")
                })
                .collect::<Vec<_>>()
                .join("; ")
        };
        return Err(reject_with_reason(ctl_tx, detail));
    }

    if state.streaming {
        state.update_streaming(media_tx, settings.target_fps);
    }
    Ok(())
}

mod media_flow;
mod poll_budget;

/// Owns the platform backend on the dedicated media thread and executes [`MediaCmd`]s.
///
/// Startup creates the backend through the factory and reports its [`BackendInfo`] through
/// `init_tx` before serving commands. While streaming it wakes once per capture period (set by
/// `SetStreaming`, clamped to `15..=360` fps), captures each track, packetizes frames into
/// FEC-protected shards stamped with the shared monotonic `capture_pts_us` clock, records the
/// shards in the retransmit cache, drains up to 16 audio packets (rebasing every capturer
/// generation onto the same clock), and polls host clipboard changes to emit `ClipboardOffer`
/// plus `Clipboard`. While not streaming it wakes every 200 ms to process commands. Multiple
/// tracks share the per-tick capture wait budget so every stream gets a bounded non-zero wait
/// without an idle monitor stalling the loop for the whole period.
///
/// Each track has an independent failure budget and capture-time / failure-rate report. A failing
/// track is quarantined without stopping healthy tracks and reported to the control layer and the
/// peer via `RemoveVideoTrack`; only when every active track has been removed is streaming stopped,
/// a rejected `AuthResult` summarizing each failed track sent, and the egress flush barrier awaited
/// before `backend_failed` lets the session loop abort the egress task.
/// The loop exits on `Shutdown` or when the command channel disconnects.
#[allow(clippy::too_many_arguments)]
fn media_loop<S: ControlSend + Send + 'static>(
    session_id: u64,
    factory: BackendFactory,
    settings: Arc<HostSettings>,
    rx: std_mpsc::Receiver<MediaCmd>,
    shard_tx: media_flow::AsyncVideoSender<(u64, Vec<EncodedVideoShard>)>,
    cursor_tx: mpsc::Sender<(u64, prismadesk_proto::CursorFastUpdate)>,
    audio_tx: mpsc::Sender<(u64, AudioPacket)>,
    ctl_tx: S,
    media: Arc<MediaGate>,
    backend_failed: Arc<AtomicBool>,
    egress_flush: EgressFlush,
    init_tx: oneshot::Sender<Result<BackendInfo, String>>,
) {
    let mut backend = match factory() {
        Ok(backend) => backend,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let info = BackendInfo {
        name: backend.name(),
        topology: backend.topology(),
        supports_display_reconciliation: backend.supports_display_reconciliation(),
    };
    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let packetizer = FecVideoPacketizer::new(settings.fec_overhead_percent);
    let session_epoch = Instant::now();
    let mut audio_pts = AudioPtsRebaser::default();
    let mut streaming = false;
    let mut epoch = 0;
    let mut tracks: Vec<(u16, u32)> = Vec::new();
    let mut terminal_displays: BTreeSet<u32> = BTreeSet::new();
    let mut period = Duration::from_micros(1_000_000 / 160);
    let mut next_tick = Instant::now();
    let mut track_health = media_flow::TrackHealthBook::new(MAX_MEDIA_FAILURES);
    let mut failed_tracks: BTreeMap<u16, (u32, String)> = BTreeMap::new();
    let mut privacy_watch = None;
    let mut next_privacy_poll = Instant::now();

    loop {
        let wait = if streaming {
            next_tick.saturating_duration_since(Instant::now())
        } else {
            Duration::from_millis(200)
        };
        match rx.recv_timeout(wait) {
            Ok(MediaCmd::Configure {
                track_id,
                display_id,
                caps,
                quality,
                target_fps,
                max_bitrate_kbps,
                reply,
            }) => {
                let result = if terminal_displays.contains(&display_id) {
                    Err(format!(
                        "{TERMINAL_VIDEO_ENCODE_PREFIX}: display {display_id} is not configurable"
                    ))
                } else {
                    let result = backend.configure_track(
                        display_id,
                        caps,
                        quality,
                        target_fps,
                        max_bitrate_kbps,
                    );
                    if result.is_ok() {
                        backend.force_keyframe(display_id);
                    }
                    result
                };
                if let Err(error) = &result {
                    debug!(track_id, display_id, %error, "video track configuration failed");
                }
                let _ = reply.send(result);
            }
            Ok(MediaCmd::Close { display_id }) => {
                backend.close_track(display_id);
                // The display is no longer active in this session: discard its old failure
                // entries so an all-track rejection only lists currently tracked failures.
                failed_tracks.retain(|_, (failed_display, _)| *failed_display != display_id);
                terminal_displays.remove(&display_id);
            }
            Ok(MediaCmd::ForceKeyframe { display_id }) => backend.force_keyframe(display_id),
            Ok(MediaCmd::SetStreaming {
                on,
                epoch: next_epoch,
                tracks: next,
                fps,
            }) => {
                epoch = next_epoch;
                streaming = on && epoch == media.current();
                tracks = next
                    .into_iter()
                    .filter(|(_, display_id)| !terminal_displays.contains(display_id))
                    .collect();
                // A successful retry supersedes this display's old failure. Failed displays that
                // remain selected but inactive stay in the summary; Close handles deselection.
                failed_tracks.retain(|_, (display_id, _)| {
                    !tracks
                        .iter()
                        .any(|(_, active_display)| active_display == display_id)
                });
                track_health.reset();
                period = Duration::from_micros((1_000_000 / u64::from(fps.clamp(15, 360))).max(1));
                next_tick = Instant::now();
                if streaming {
                    for (_, display_id) in &tracks {
                        backend.force_keyframe(*display_id);
                    }
                }
            }
            Ok(MediaCmd::Invalidate {
                display_id,
                damaged_frame_id,
                last_good_frame_id,
            }) => backend.invalidate_reference(display_id, damaged_frame_id, last_good_frame_id),
            Ok(MediaCmd::Input(events)) => {
                if let Err(err) = backend.inject_input(&events) {
                    warn!("input injection failed: {err}");
                }
            }
            Ok(MediaCmd::Power(cmd)) => {
                if let Err(err) = backend.execute_power(cmd) {
                    warn!("power command execution failed: {err}");
                }
            }
            Ok(MediaCmd::VirtualDisplay {
                cmd,
                reply,
                privacy_updates,
            }) => {
                let outcome = backend.apply_virtual_display(cmd).map(|topo| {
                    let report = backend.take_display_mapping_report();
                    let status = privacy_updates.and_then(|tx| {
                        let status = backend.privacy_mode_status()?;
                        privacy_watch = Some(tx);
                        Some(status)
                    });
                    (topo, status, report)
                });
                let _ = reply.send(outcome);
            }
            Ok(MediaCmd::SetClipboard(payload)) => {
                if let Err(err) = backend.set_clipboard(payload) {
                    warn!("set_clipboard failed: {err}");
                }
            }
            Ok(MediaCmd::RequestClipboard { format }) => match backend.get_clipboard(format) {
                Ok(Some(payload)) => {
                    let _ = ctl_tx.send(ControlMessage::Clipboard(payload));
                }
                Ok(None) => {}
                Err(err) => warn!("get_clipboard failed: {err}"),
            },
            Ok(MediaCmd::AudioConfig {
                enabled,
                codec,
                sample_rate_hz,
                channels,
            }) => {
                audio_pts.restart();
                if let Err(err) = backend.configure_audio(enabled, codec, sample_rate_hz, channels)
                {
                    warn!("configure_audio failed: {err}");
                }
            }
            Ok(MediaCmd::Shutdown) => break,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // Keep observing privacy even when video is suspended. No status queries on connect,
        // display reconciliation, or sessions that have not requested privacy.
        if let Some(tx) = &privacy_watch
            && Instant::now() >= next_privacy_poll
        {
            next_privacy_poll = Instant::now() + STREAM_CHECK_INTERVAL;
            if let Some(status) = backend.privacy_mode_status() {
                let _ = tx.send((backend.topology().privacy_blank_screen, status));
            }
        }
        if epoch != media.current() {
            streaming = false;
        }
        if streaming && Instant::now() >= next_tick {
            next_tick = Instant::now() + period;
            let capture_pts_us = session_epoch.elapsed().as_micros() as u64;
            let timeout_ms = poll_budget::track_capture_timeout_ms(tracks.len(), period);

            let mut quarantined = Vec::new();
            let mut terminal_stopped: Vec<(u16, u32, String)> = Vec::new();
            for &(track_id, display_id) in &tracks {
                // Every track gets a non-zero share of the per-tick wait budget so empty polls
                // never consume a pending keyframe request before a frame is captured, and two
                // streams can deliver their recovery frames in the same tick without an idle
                // monitor stalling the loop for the whole period.
                let capture_started = Instant::now();
                match backend.capture_and_encode(display_id, timeout_ms) {
                    Ok(frames) => {
                        track_health.record_success(track_id, capture_started.elapsed());
                        if let Some(profile) = backend.take_profile_update(display_id) {
                            media.advance_track_profile(track_id);
                            info!(
                                track_id,
                                display_id,
                                codec = ?profile.codec,
                                chroma = ?profile.chroma,
                                actual_quality = ?profile.quality_mode,
                                "video track profile updated after fallback"
                            );
                            let _ = ctl_tx.send(ControlMessage::ConfigureVideoTrack(
                                VideoTrackConfig {
                                    track_id,
                                    target_id: u64::from(display_id),
                                    codec: profile.codec,
                                    chroma: profile.chroma,
                                    bit_depth: profile.bit_depth,
                                    quality_mode: profile.quality_mode,
                                    width: profile.width,
                                    height: profile.height,
                                    target_fps: profile.target_fps,
                                    max_bitrate_kbps: profile.max_bitrate_kbps,
                                    intra_refresh: profile.intra_refresh,
                                },
                            ));
                        }
                        if let Some(cursor) = backend.take_cursor(display_id) {
                            let _ = cursor_tx.try_send((epoch, cursor));
                        }
                        // Packetize every substream first, then commit one complete logical
                        // frame. Dual-NV12 therefore occupies one queue entry and cannot expire
                        // or be displaced independently between its luma/chroma halves.
                        let mut logical_frames: Vec<(u32, bool, bool, Vec<EncodedVideoShard>)> =
                            Vec::new();
                        for frame in frames {
                            let index = logical_frames
                                .iter()
                                .position(|(frame_id, _, _, _)| *frame_id == frame.frame_id)
                                .unwrap_or_else(|| {
                                    logical_frames.push((frame.frame_id, true, true, Vec::new()));
                                    logical_frames.len() - 1
                                });
                            let logical = &mut logical_frames[index];
                            logical.1 &= frame.is_keyframe;
                            match packetizer.packetize_frame_with_pts(
                                track_id,
                                frame.substream_id,
                                frame.frame_id,
                                frame.is_keyframe,
                                frame.is_intra_refresh,
                                frame.host_encode_us,
                                frame.format_tag,
                                capture_pts_us,
                                &frame.bitstream,
                            ) {
                                Ok(shards) => logical.3.extend(shards),
                                Err(err) => {
                                    logical.2 = false;
                                    warn!(track_id, "FEC packetization failed: {err}");
                                }
                            }
                        }
                        for (_, is_keyframe, valid, shards) in logical_frames {
                            if !valid || shards.is_empty() {
                                backend.force_keyframe(display_id);
                                continue;
                            }
                            if media.record(epoch, &shards) {
                                let bytes = shards.iter().map(|shard| shard.payload.len()).sum();
                                if !shard_tx.push(
                                    track_id,
                                    (epoch, shards),
                                    bytes,
                                    is_keyframe,
                                    Instant::now(),
                                ) {
                                    let stats = shard_tx.stats();
                                    debug!(
                                        track_id,
                                        display_id,
                                        queued_frames = stats.high_water_frames,
                                        queued_bytes = stats.high_water_bytes,
                                        dropped_frames = stats.dropped_frames,
                                        "video queue rejected a frame; requesting keyframe"
                                    );
                                    backend.force_keyframe(display_id);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        if backend.is_terminal_video_error(&err) {
                            backend.close_track(display_id);
                            terminal_displays.insert(display_id);
                            terminal_stopped.push((track_id, display_id, err));
                        } else {
                            let health =
                                track_health.record_failure(track_id, capture_started.elapsed());
                            let failures = health.consecutive_failures;
                            if failures == 1 || failures % 10 == 0 {
                                warn!(
                                    track_id,
                                    display_id,
                                    failures,
                                    failure_rate = health.failure_rate,
                                    capture_ms = health
                                        .last_capture
                                        .map_or(0, |elapsed| elapsed.as_millis()),
                                    "capture/encode failed: {err}"
                                );
                            }
                            if health.quarantined {
                                quarantined.push((track_id, display_id, err));
                            }
                        }
                    }
                }
            }
            let mut failed_this_tick: Vec<u16> = Vec::new();
            for (track_id, display_id, err) in quarantined {
                warn!(
                    track_id,
                    display_id, "video track quarantined after independent failure budget"
                );
                backend.close_track(display_id);
                media.record_quarantined_track(track_id, display_id, err.clone());
                failed_tracks.insert(track_id, (display_id, err));
                tracks.retain(|(candidate, _)| *candidate != track_id);
                failed_this_tick.push(track_id);
            }
            for (track_id, display_id, err) in terminal_stopped {
                warn!(
                    track_id,
                    display_id, "video track stopped after terminal encode failure: {err}"
                );
                media.record_terminal_track(track_id, display_id, err.clone());
                failed_tracks.insert(track_id, (display_id, err));
                tracks.retain(|(candidate, _)| *candidate != track_id);
                failed_this_tick.push(track_id);
            }
            if !failed_this_tick.is_empty() {
                if tracks.is_empty() {
                    streaming = false;
                    let failures = failed_tracks
                        .iter()
                        .map(|(track_id, (display_id, error))| {
                            format!("track {track_id} (display {display_id}): {error}")
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    let _ = ctl_tx.send(ControlMessage::AuthResult {
                        accepted: false,
                        reason: format!("host capture/encode failed: {failures}"),
                        host_gpu_name: String::new(),
                        topology: None,
                    });
                    // The control task remains the sole inbound receiver and pumps ACKs while
                    // this bounded reliable-control barrier completes.
                    match egress_flush.flush_blocking(EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE) {
                        Some(outcome) => {
                            if let Some(error) = outcome.send_error {
                                warn!(send_error = error, "terminal rejection control send failed");
                            }
                            if !outcome.acknowledged {
                                warn!(
                                    pending = outcome.pending_control,
                                    "terminal rejection flush timed out with pending reliable control"
                                );
                            }
                        }
                        None => warn!("terminal rejection flush did not return an outcome"),
                    }
                    backend_failed.store(true, Ordering::Relaxed);
                } else {
                    for track_id in failed_this_tick {
                        let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
                    }
                }
            }

            // Drain up to 16 queued 5ms host audio packets and lock their PTS to the shared monotonic clock.
            for _ in 0..16 {
                let Some(mut pkt) = backend.poll_audio() else {
                    break;
                };
                let session_pts_us = session_epoch.elapsed().as_micros() as u64;
                pkt.capture_pts_us = audio_pts.stamp(pkt.capture_pts_us, session_pts_us);
                let _ = audio_tx.try_send((epoch, pkt));
            }

            // Poll local host clipboard changes (echo-suppressed) and emit offer + payload.
            if let Some((sequence, formats, byte_len, payload)) = backend.poll_clipboard_change() {
                let _ = ctl_tx.send(ControlMessage::ClipboardOffer {
                    sequence,
                    formats,
                    byte_len,
                });
                let _ = ctl_tx.send(ControlMessage::Clipboard(payload));
            }
        }
    }
    info!(
        session_id,
        injected = backend.injected_input_count(),
        "media thread stopped"
    );
}

/// Constant-time 32-byte digest comparison (no data-dependent branches or early return).
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

/// Constant-time password proof verification. Only the **session-bound salted** proof
/// `SHA256(password || session_id_be)` is accepted; the unsalted `SHA256(password)` form is a
/// static, cross-session replayable value and is rejected unless `session_id == 0` (legacy peers
/// that cannot bind the session id).
fn verify_password(expected: Option<&str>, proof: &[u8; 32], session_id: u64) -> bool {
    // `None` or an empty string both mean the host is left open (passwordless access).
    let Some(password) = expected.filter(|password| !password.is_empty()) else {
        return true;
    };
    let salted = direct_lan_psk(password, session_id);
    let ok_salted = ct_eq_32(proof, &salted);
    if session_id == 0 {
        let unsalted: [u8; 32] = Sha256::digest(password.as_bytes()).into();
        return ok_salted | ct_eq_32(proof, &unsalted);
    }
    ok_salted
}

/// Computes `SHA256(password || session_id_be)`: the shared secret of a PSK direct-LAN session.
///
/// The same digest is the session-bound password proof sent in `Authenticate` and matches
/// `ClientSession::hash_password_proof` on the connecting side.
pub fn direct_lan_psk(password: &str, session_id: u64) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(password.as_bytes());
    hasher.update(session_id.to_be_bytes());
    hasher.finalize().into()
}

/// Returns the current Unix time in microseconds, or `0` if the clock is earlier than the
/// epoch.
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    use prismadesk_client_core::ClientSession;
    use prismadesk_net::{DeviceIdentity, SessionCipher};
    use prismadesk_proto::{
        AudioCodec, Chroma420Caps, ChromaFormat, ColorBitDepth, DisplayDescriptor,
        SeamlessWindowEvent, TransportTier, VideoCodec,
    };

    fn direct_ip(last: u8) -> AuthPeerSource {
        AuthPeerSource::Direct(IpAddr::V4(Ipv4Addr::new(10, 0, 0, last)))
    }

    #[test]
    fn password_check_matches_client_core_proofs_in_constant_time() {
        let session_id = 0x1234_5678_9abc_def0;
        let salted = ClientSession::hash_password_proof("s3cret", session_id);
        assert!(verify_password(Some("s3cret"), &salted, session_id));
        assert!(!verify_password(Some("other"), &salted, session_id));
        // A static unsalted proof must NOT authenticate a real session (cross-session replay).
        let unsalted: [u8; 32] = Sha256::digest(b"s3cret").into();
        assert!(!verify_password(Some("s3cret"), &unsalted, session_id));
        // Legacy peers that cannot bind a session id (session_id == 0) may still use it.
        assert!(verify_password(Some("s3cret"), &unsalted, 0));
        assert!(verify_password(None, &[0u8; 32], session_id));
        assert!(verify_password(Some(""), &[0u8; 32], session_id));
    }

    #[test]
    fn direct_lan_psk_is_the_salted_password_proof() {
        let session_id = 42;
        assert_eq!(
            direct_lan_psk("pw", session_id),
            ClientSession::hash_password_proof("pw", session_id)
        );
    }

    #[test]
    fn empty_active_display_ids_streams_all_non_sandbox_monitors_simultaneously() {
        let mk = |id: u32, primary: bool, sandbox: bool, x: i32| DisplayDescriptor {
            display_id: id,
            name: format!("DISPLAY{id}"),
            gpu_adapter_name: "RTX 5070 Ti".into(),
            is_primary: primary,
            is_virtual_idd: sandbox,
            is_seamless_sandbox: sandbox,
            desktop_x: x,
            desktop_y: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 160,
            dpi_scale_percent: 150,
            hdr_enabled: false,
        };
        let topo = DisplayTopology {
            displays: vec![
                mk(0, true, false, 0),
                mk(1, false, false, 3840),
                mk(2, false, false, 7680),
                mk(3, false, false, 11520),
                mk(100, false, true, 16384),
            ],
            privacy_blank_screen: false,
        };
        let wanted = select_wanted_displays(
            &topo,
            &SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
        );
        assert_eq!(wanted, vec![0, 1, 2, 3]);

        let removed_selection = select_wanted_displays(
            &topo,
            &SessionViewMode::FullDesktop {
                active_display_ids: vec![999],
            },
        );
        assert!(
            removed_selection.is_empty(),
            "an explicitly removed display must not fall back to streaming every monitor"
        );
    }

    #[test]
    fn seamless_app_mode_selects_no_displays() {
        let mk = |id: u32, primary: bool, sandbox: bool| DisplayDescriptor {
            display_id: id,
            name: format!("DISPLAY{id}"),
            gpu_adapter_name: "RTX 5070 Ti".into(),
            is_primary: primary,
            is_virtual_idd: sandbox,
            is_seamless_sandbox: sandbox,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let topo = DisplayTopology {
            displays: vec![mk(0, true, false), mk(100, false, true)],
            privacy_blank_screen: false,
        };
        for (sandbox, isolate_audio) in [(false, false), (true, true)] {
            let wanted = select_wanted_displays(
                &topo,
                &SessionViewMode::SeamlessApp {
                    app_id: "notepad.exe".into(),
                    use_virtual_display_sandbox: sandbox,
                    isolate_process_audio: isolate_audio,
                },
            );
            assert!(
                wanted.is_empty(),
                "unimplemented application capture must not fall back to a desktop or sandbox display: {wanted:?}"
            );
        }
    }

    #[test]
    fn auth_throttle_locks_after_threshold_with_exponential_backoff_and_expiry() {
        let mut throttle = AuthThrottle::new();
        let t0 = Instant::now();
        let source = direct_ip(7);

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
    fn auth_throttle_success_clears_failures_and_table_is_bounded() {
        let mut throttle = AuthThrottle::new();
        let t0 = Instant::now();
        let source = direct_ip(8);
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

        // Entries outside the failure window are pruned.
        let mut throttle = AuthThrottle::new();
        let stale_ip = IpAddr::V4(Ipv4Addr::new(10, 1, 0, 1));
        let fresh_ip = IpAddr::V4(Ipv4Addr::new(10, 1, 0, 2));
        throttle.record_failure(AuthPeerSource::Direct(stale_ip), t0);
        throttle.record_failure(
            AuthPeerSource::Direct(fresh_ip),
            t0 + AUTH_FAILURE_WINDOW + Duration::from_secs(1),
        );
        assert!(!throttle.sources.contains_key(&stale_ip));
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
        assert_eq!(throttle.sources.len(), AUTH_TRACKED_SOURCE_LIMIT);
        assert!(
            throttle.sources.contains_key(&locked_ip),
            "a throttled source must survive eviction pressure from new sources"
        );
        assert!(!throttle.sources.contains_key(&first_new_ip));
    }

    fn test_params(session_id: u64, password: &str) -> (SessionParams, BackendInfo) {
        let settings = Arc::new(HostSettings {
            device_id: "desktop-host-test".into(),
            device_name: "PrismaDesk Host Test".into(),
            password: Some(password.into()),
            quality: EncodeQualityMode::VisualLossless444,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            fec_overhead_percent: 20,
        });
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let backend: BackendFactory = Arc::new(|| Err("unused in auth tests".into()));
        let params = SessionParams {
            session_id,
            via: "lan",
            peer_hint: "127.0.0.1:0".into(),
            settings,
            backend,
            events: events_tx,
        };
        let info = BackendInfo {
            name: "Test Backend".into(),
            topology: DisplayTopology {
                displays: Vec::new(),
                privacy_blank_screen: false,
            },
            supports_display_reconciliation: false,
        };
        (params, info)
    }

    fn test_state(
        info: &BackendInfo,
        auth_peer: AuthPeerSource,
        throttle: Arc<Mutex<AuthThrottle>>,
    ) -> CtlState {
        CtlState {
            authenticated: false,
            auth_failures: 0,
            auth_peer,
            auth_throttle: throttle,
            peer_device_id: None,
            view_mode: SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
            topology: info.topology.clone(),
            privacy_updates: None,
            mapped_display_ids: None,
            caps: ClientCaps::default(),
            capabilities_ready: false,
            awaiting_v2: false,
            capability_negotiation_deadline: None,
            tracks: BTreeMap::new(),
            next_track_id: 1,
            track_failures: BTreeMap::new(),
            terminal_displays: BTreeSet::new(),
            streaming: false,
            media: Arc::new(MediaGate::new()),
            application_capture_rejected: false,
            audio_config: None,
        }
    }

    #[test]
    fn privacy_only_subscribes_for_privacy_commands_and_forwards_local_unlock() {
        for command in [
            VirtualDisplayCommand::MatchClientDisplays {
                specs: Vec::new(),
                restore_on_disconnect: false,
            },
            VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 42,
                displays: Vec::new(),
                restore_on_disconnect: false,
            },
        ] {
            assert!(!is_privacy_command(&command));
        }
        assert!(is_privacy_command(&VirtualDisplayCommand::SetPrivacyMode {
            blank_physical_monitors: true,
            block_physical_input: true,
            mute_local_speakers: false,
        }));
        assert!(is_privacy_command(
            &VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled: true }
        ));
        let (_, info) = test_params(41, "");
        let mut state = test_state(
            &info,
            direct_ip(1),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.topology.privacy_blank_screen = true;
        let (updates, rx) = std_mpsc::channel();
        state.privacy_updates = Some(rx);
        let (tx, mut ctl) = mpsc::unbounded_channel();
        let off = (
            false,
            prismadesk_proto::encode_privacy_curtain_coverage(0, 2),
            false,
            false,
        );
        updates.send((false, off)).unwrap();
        state.forward_privacy_updates(&tx);
        assert!(ctl.try_recv().is_err());
        state.authenticated = true;
        state.forward_privacy_updates(&tx);
        assert!(!state.topology.privacy_blank_screen);
        assert!(
            matches!(ctl.try_recv(), Ok(ControlMessage::DisplayTopologyChanged(t)) if !t.privacy_blank_screen)
        );
        assert_eq!(ctl.try_recv().unwrap(), privacy_status_message(off));
        assert!(ctl.try_recv().is_err());
    }

    fn authenticate_event(device_id: &str, proof: [u8; 32]) -> InboundMediaEvent {
        InboundMediaEvent::Control(ControlMessage::Authenticate {
            device_id: device_id.into(),
            password_proof_sha256: proof,
            requested_mode: SessionViewMode::FullDesktop {
                active_display_ids: Vec::new(),
            },
        })
    }

    #[tokio::test]
    async fn rejected_authenticate_returns_error_and_reports_lockout_to_peer() {
        let t0 = Instant::now();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        let session_id = 0x5151_5151;
        let attacker_source = direct_ip(20);
        let (params, info) = test_params(session_id, "Secret99");
        let mut state = test_state(&info, attacker_source, Arc::clone(&throttle));
        let (media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);

        // Wrong password: rejected AuthResult is queued and the handler returns Err so the
        // session loop tears the connection down instead of allowing more guesses.
        let result = handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            authenticate_event(
                "victim-desktop",
                direct_lan_psk("wrong-password", session_id),
            ),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0,
        )
        .await;
        assert!(result.is_err(), "rejected auth must end the session");
        assert!(!state.authenticated);
        assert_eq!(state.auth_failures, 1);
        match ctl_rx.try_recv().expect("AuthResult queued") {
            ControlMessage::AuthResult {
                accepted,
                reason,
                topology,
                ..
            } => {
                assert!(!accepted);
                assert_eq!(reason, "invalid access password");
                assert!(topology.is_none());
            }
            other => panic!("expected AuthResult, got {other:?}"),
        }
        // The failure is charged to the observed source IP, not the claimed device id.
        assert_eq!(
            throttle
                .lock()
                .sources
                .get(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 20)))
                .map(|entry| entry.failures),
            Some(1)
        );

        // Exhaust the attacker source's budget with failures still claiming the victim's id.
        for _ in 0..AUTH_FAILURE_THRESHOLD - 1 {
            throttle.lock().record_failure(attacker_source, t0);
        }
        assert!(
            throttle
                .lock()
                .gate_remaining(attacker_source, t0 + Duration::from_secs(1))
                .is_some(),
            "attacker source must be throttled"
        );

        // The victim on another source with the SAME device_id authenticates with the correct
        // password: spoofed device_id failures cannot lock out the real device.
        let victim_session = 0x5252_5252;
        let victim_source = direct_ip(21);
        let (victim_params, victim_info) = test_params(victim_session, "Secret99");
        let mut victim_state = test_state(&victim_info, victim_source, Arc::clone(&throttle));
        let (victim_media_tx, _victim_media_rx) = std_mpsc::channel::<MediaCmd>();
        let (victim_ctl_tx, mut victim_ctl_rx) = mpsc::unbounded_channel();
        let (victim_retx_tx, _victim_retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let victim_result = handle_event(
            &victim_params,
            &victim_params.settings,
            &victim_info,
            &mut victim_state,
            authenticate_event("victim-desktop", direct_lan_psk("Secret99", victim_session)),
            &victim_media_tx,
            &victim_ctl_tx,
            &victim_retx_tx,
            t0 + Duration::from_secs(1),
        )
        .await;
        assert!(
            victim_result.is_ok(),
            "victim with correct password must authenticate: {victim_result:?}"
        );
        assert!(victim_state.authenticated);
        assert_eq!(victim_state.auth_failures, 0);
        assert_eq!(
            victim_state.peer_device_id.as_deref(),
            Some("victim-desktop")
        );
        match victim_ctl_rx.try_recv().expect("victim AuthResult queued") {
            ControlMessage::AuthResult { accepted, .. } => assert!(accepted),
            other => panic!("expected AuthResult, got {other:?}"),
        }
        {
            let mut guard = throttle.lock();
            assert!(
                guard.global.is_none(),
                "successful auth must clear the global failure bucket"
            );
            assert!(
                !guard
                    .sources
                    .contains_key(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 21)))
            );
            assert!(
                guard
                    .gate_remaining(attacker_source, t0 + Duration::from_secs(1))
                    .is_some(),
                "another client's success must not clear the attacker's source backoff"
            );
        }
        unregister_session(victim_session);
    }

    #[tokio::test]
    async fn globally_throttled_correct_auth_recovers_with_injected_clock() {
        let t0 = Instant::now();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        for index in 0..AUTH_GLOBAL_FAILURE_THRESHOLD {
            let ip = IpAddr::V4(Ipv4Addr::new(
                10,
                2,
                (index / 250) as u8,
                (index % 250) as u8 + 1,
            ));
            throttle
                .lock()
                .record_failure(AuthPeerSource::Direct(ip), t0);
        }
        assert!(throttle.lock().gate_remaining(direct_ip(99), t0).is_some());

        let session_id = 0x6161_6161;
        let (params, info) = test_params(session_id, "Secret99");
        let mut state = test_state(&info, direct_ip(99), Arc::clone(&throttle));
        let (media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let correct = direct_lan_psk("Secret99", session_id);

        let blocked = handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            authenticate_event("rotated-device", correct),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0 + Duration::from_secs(1),
        )
        .await;
        assert!(blocked.is_err(), "throttled auth must end the session");
        assert!(!state.authenticated);
        assert_eq!(
            state.auth_failures, 0,
            "attempts rejected by the throttle gate must not count as password failures"
        );
        match ctl_rx.try_recv().expect("throttled AuthResult queued") {
            ControlMessage::AuthResult {
                accepted, reason, ..
            } => {
                assert!(!accepted);
                assert_eq!(reason, AUTH_LOCKED_REASON);
            }
            other => panic!("expected AuthResult, got {other:?}"),
        }
        assert!(
            throttle
                .lock()
                .gate_remaining(direct_ip(99), t0 + Duration::from_secs(1))
                .is_some(),
            "a rejected gate probe must not extend or clear the global backoff"
        );

        let retried = handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            authenticate_event("rotated-device", correct),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0 + AUTH_GLOBAL_BACKOFF_INITIAL,
        )
        .await;
        assert!(
            retried.is_ok(),
            "correct auth must succeed after the short global backoff: {retried:?}"
        );
        assert!(state.authenticated);
        assert_eq!(state.auth_failures, 0);
        match ctl_rx.try_recv().expect("recovered AuthResult queued") {
            ControlMessage::AuthResult { accepted, .. } => assert!(accepted),
            other => panic!("expected AuthResult, got {other:?}"),
        }
        assert!(throttle.lock().global.is_none());
        unregister_session(session_id);
    }

    #[test]
    fn auth_throttle_throttles_rotating_device_ids_and_isolates_sources() {
        let mut throttle = AuthThrottle::new();
        let t0 = Instant::now();
        let attacker = direct_ip(10);
        for _ in 0..AUTH_FAILURE_THRESHOLD {
            throttle.record_failure(attacker, t0);
        }
        // The source backoff rejects attempts while active; probing it does not extend it.
        assert_eq!(
            throttle.gate_remaining(attacker, t0 + Duration::from_secs(1)),
            Some(AUTH_SOURCE_BACKOFF_INITIAL - Duration::from_secs(1))
        );
        assert_eq!(
            throttle
                .sources
                .get(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 10)))
                .and_then(|entry| entry.backoff_until),
            Some(t0 + AUTH_SOURCE_BACKOFF_INITIAL)
        );
        // A different observed source IP is unaffected by the attacker's bucket.
        assert!(
            throttle
                .gate_remaining(direct_ip(11), t0 + Duration::from_secs(1))
                .is_none()
        );
        // Backoff expiry opens a fresh window for the attacker source.
        assert!(
            throttle
                .gate_remaining(attacker, t0 + AUTH_SOURCE_BACKOFF_INITIAL)
                .is_none()
        );
        // Success clears the source bucket.
        throttle.record_success(attacker);
        assert!(throttle.sources.is_empty());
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

        // Enough failures over the shared/rotating source exhaust the global budget, which
        // applies a short backoff to every source and recovers automatically.
        for _ in AUTH_FAILURE_THRESHOLD..AUTH_GLOBAL_FAILURE_THRESHOLD {
            throttle.record_failure(AuthPeerSource::SharedOrUnknown, t0);
        }
        assert!(throttle.sources.is_empty());
        assert_eq!(
            throttle.gate_remaining(AuthPeerSource::SharedOrUnknown, t0),
            Some(AUTH_GLOBAL_BACKOFF_INITIAL)
        );
        assert_eq!(
            throttle.gate_remaining(direct_ip(12), t0),
            Some(AUTH_GLOBAL_BACKOFF_INITIAL),
            "global backoff protects every source, including direct peers"
        );
        assert!(
            throttle
                .gate_remaining(direct_ip(12), t0 + AUTH_GLOBAL_BACKOFF_INITIAL)
                .is_none(),
            "global backoff is short and recoverable"
        );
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

    fn f05_info() -> BackendInfo {
        let mk = |id: u32, primary: bool, sandbox: bool, x: i32| DisplayDescriptor {
            display_id: id,
            name: format!("DISPLAY{id}"),
            gpu_adapter_name: "RTX 5070 Ti".into(),
            is_primary: primary,
            is_virtual_idd: sandbox,
            is_seamless_sandbox: sandbox,
            desktop_x: x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        BackendInfo {
            name: "Test Backend".into(),
            topology: DisplayTopology {
                displays: vec![mk(0, true, false, 0), mk(100, false, true, 1920)],
                privacy_blank_screen: false,
            },
            supports_display_reconciliation: false,
        }
    }

    fn two_display_info() -> BackendInfo {
        let mut info = f05_info();
        let mut second = info.topology.displays[0].clone();
        second.display_id = 1;
        second.name = "DISPLAY1".into();
        second.is_primary = false;
        second.desktop_x = 1920;
        info.topology.displays.push(second);
        info
    }

    fn f05_profile() -> TrackProfile {
        TrackProfile {
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            intra_refresh: false,
        }
    }

    fn f05_seamless_mode() -> SessionViewMode {
        SessionViewMode::SeamlessApp {
            app_id: "notepad.exe".into(),
            use_virtual_display_sandbox: true,
            isolate_process_audio: true,
        }
    }

    fn f05_desktop_mode() -> SessionViewMode {
        SessionViewMode::FullDesktop {
            active_display_ids: Vec::new(),
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum RecordedMediaCmd {
        Configure(u32),
        Close(u32),
        SetStreaming { on: bool, tracks: Vec<(u16, u32)> },
        AudioConfig { enabled: bool },
        Shutdown,
        Other,
    }

    /// Spawns a fake media thread that answers `Configure` so `handle_event` can finish,
    /// recording every command in order.
    fn spawn_fake_media_thread() -> (
        std_mpsc::Sender<MediaCmd>,
        Arc<Mutex<Vec<RecordedMediaCmd>>>,
        std::thread::JoinHandle<()>,
    ) {
        let (tx, rx) = std_mpsc::channel::<MediaCmd>();
        let log = Arc::new(Mutex::new(Vec::new()));
        let thread_log = Arc::clone(&log);
        let handle = std::thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    MediaCmd::Configure {
                        display_id, reply, ..
                    } => {
                        thread_log
                            .lock()
                            .push(RecordedMediaCmd::Configure(display_id));
                        let _ = reply.send(Ok(f05_profile()));
                    }
                    MediaCmd::Close { display_id } => {
                        thread_log.lock().push(RecordedMediaCmd::Close(display_id));
                    }
                    MediaCmd::SetStreaming { on, tracks, .. } => {
                        thread_log
                            .lock()
                            .push(RecordedMediaCmd::SetStreaming { on, tracks });
                    }
                    MediaCmd::AudioConfig { enabled, .. } => {
                        thread_log
                            .lock()
                            .push(RecordedMediaCmd::AudioConfig { enabled });
                    }
                    // Test-only FIFO barrier: all earlier queued commands are already handled.
                    MediaCmd::VirtualDisplay { reply, .. } => {
                        let _ = reply.send(Err("sync".to_string()));
                    }
                    MediaCmd::Shutdown => {
                        thread_log.lock().push(RecordedMediaCmd::Shutdown);
                        break;
                    }
                    _ => thread_log.lock().push(RecordedMediaCmd::Other),
                }
            }
        });
        (tx, log, handle)
    }

    /// Waits until the fake media thread has processed every earlier queued command.
    async fn flush_fake_media(media_tx: &std_mpsc::Sender<MediaCmd>) {
        let (reply, rx) = oneshot::channel();
        media_tx
            .send(MediaCmd::VirtualDisplay {
                privacy_updates: None,
                cmd: VirtualDisplayCommand::SetPrivacyMode {
                    blank_physical_monitors: false,
                    block_physical_input: false,
                    mute_local_speakers: false,
                },
                reply,
            })
            .expect("media channel open");
        let _ = rx.await;
    }

    fn f05_fixed_authenticate_event(
        device_id: &str,
        session_id: u64,
        requested_mode: SessionViewMode,
    ) -> InboundMediaEvent {
        InboundMediaEvent::Control(ControlMessage::Authenticate {
            device_id: device_id.into(),
            password_proof_sha256: direct_lan_psk("Secret99", session_id),
            requested_mode,
        })
    }

    fn f06_legacy_capabilities_event() -> InboundMediaEvent {
        InboundMediaEvent::Control(ControlMessage::VideoFeedback(
            VideoFeedback::ClientCodecCapabilities {
                supports_hevc_444_hw: true,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: false,
                supports_hdr10: false,
                max_refresh_hz: 60,
            },
        ))
    }

    fn f06_v2_capabilities_event(supports_420: Chroma420Caps) -> InboundMediaEvent {
        InboundMediaEvent::Control(ControlMessage::VideoFeedback(
            VideoFeedback::ClientCodecCapabilitiesV2 {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: false,
                supports_hdr10: false,
                max_refresh_hz: 60,
                supports_420,
            },
        ))
    }

    #[tokio::test]
    async fn f06_legacy_caps_wait_for_v2_grace_then_sync_and_advertise_420v2() {
        let session_id = 0xF06A_0001;
        let (params, _) = test_params(session_id, "Secret99");
        let mut info = f05_info();
        info.supports_display_reconciliation = true;
        let mut state = test_state(
            &info,
            direct_ip(60),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let now = Instant::now();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("caps-legacy", session_id, f05_desktop_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("authentication accepted before capability negotiation");
        assert!(!state.capabilities_ready);
        assert!(!state.streaming);
        assert!(state.tracks.is_empty());
        match ctl_rx.try_recv().expect("accepted AuthResult") {
            ControlMessage::AuthResult {
                accepted,
                host_gpu_name,
                ..
            } => {
                assert!(accepted);
                assert!(host_gpu_name.contains(CHROMA_420_V2_CAPABILITY));
                assert!(
                    host_gpu_name.ends_with(prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX),
                    "reconciliation suffix must remain last: {host_gpu_name}"
                );
            }
            other => panic!("expected accepted AuthResult, got {other:?}"),
        }
        assert!(ctl_rx.try_recv().is_err());
        flush_fake_media(&media_tx).await;
        assert!(
            !media_log
                .lock()
                .iter()
                .any(|cmd| matches!(cmd, RecordedMediaCmd::Configure(_)))
        );

        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_legacy_capabilities_event(),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("legacy capabilities enter the V2 grace window");
        assert!(!state.capabilities_ready);
        assert!(state.awaiting_v2);
        assert_eq!(
            state.capability_negotiation_deadline,
            Some(now + CAPABILITY_V2_GRACE)
        );
        assert_eq!(state.caps.supports_420, None);
        assert!(state.tracks.is_empty());
        assert!(!state.streaming);
        assert!(ctl_rx.try_recv().is_err());
        let early = sync_tracks_after_capability_timeout(
            &mut state,
            &params.settings,
            &media_tx,
            &ctl_tx,
            now + CAPABILITY_V2_GRACE - Duration::from_millis(1),
        )
        .await
        .expect("pre-grace deadline check");
        assert!(!early);
        assert!(state.tracks.is_empty());
        let expired = sync_tracks_after_capability_timeout(
            &mut state,
            &params.settings,
            &media_tx,
            &ctl_tx,
            now + CAPABILITY_V2_GRACE,
        )
        .await
        .expect("legacy grace fallback");
        assert!(expired);
        assert!(state.capabilities_ready);
        assert!(!state.awaiting_v2);
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        assert!(matches!(
            ctl_rx.try_recv(),
            Ok(ControlMessage::ConfigureVideoTrack(cfg)) if cfg.track_id == 1
        ));
        drop(media_tx);
        media_thread.join().expect("fake media thread");
        unregister_session(session_id);
    }

    #[tokio::test]
    async fn f06_legacy_then_v2_within_grace_reaches_backend_without_h264_420() {
        let session_id = 0xF06A_0002;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::Hevc,
            ChromaFormat::Yuv420,
        ))));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(61),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let now = Instant::now();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("caps-v2-only", session_id, f05_desktop_mode()),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("authentication accepted");
        assert!(state.tracks.is_empty());
        match ctl_rx.try_recv().expect("accepted AuthResult") {
            ControlMessage::AuthResult { host_gpu_name, .. } => {
                assert_eq!(host_gpu_name, "Test Backend;caps=420v2")
            }
            other => panic!("expected accepted AuthResult, got {other:?}"),
        }
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_legacy_capabilities_event(),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("legacy capabilities enter V2 grace");
        assert!(state.awaiting_v2);
        assert!(!state.capabilities_ready);
        assert!(state.tracks.is_empty());
        assert!(!state.streaming);
        assert!(ctl_rx.try_recv().is_err());
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_v2_capabilities_event(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            now + Duration::from_millis(100),
        )
        .await
        .expect("V2 capabilities complete negotiation within grace");
        let caps = *backend_state
            .lock()
            .configure_caps
            .last()
            .expect("V2 configure reached backend");
        assert_eq!(
            caps.supports_420,
            Some(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            })
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::ConfigureVideoTrack(cfg)
                if cfg.codec == VideoCodec::Hevc && cfg.chroma == ChromaFormat::Yuv420
        )));
        assert!(!messages.iter().any(|message| matches!(
            message,
            ControlMessage::ConfigureVideoTrack(cfg)
                if cfg.codec == VideoCodec::H264 && cfg.chroma == ChromaFormat::Yuv420
        )));
        unregister_session(session_id);
    }

    #[tokio::test]
    async fn f06_late_v2_and_legacy_reconfigure_after_grace() {
        let session_id = 0xF06A_0004;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let mut state = test_state(
            &info,
            direct_ip(63),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (media_tx, _media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let t0 = Instant::now();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("caps-late-v2", session_id, f05_desktop_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0,
        )
        .await
        .expect("authentication accepted");
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_legacy_capabilities_event(),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0,
        )
        .await
        .expect("legacy capabilities enter grace");
        sync_tracks_after_capability_timeout(
            &mut state,
            &params.settings,
            &media_tx,
            &ctl_tx,
            t0 + CAPABILITY_V2_GRACE,
        )
        .await
        .expect("legacy grace expires");
        assert!(state.capabilities_ready);
        let legacy_epoch = state.media.current();
        let _: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();

        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_v2_capabilities_event(Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0 + CAPABILITY_V2_GRACE + Duration::from_millis(100),
        )
        .await
        .expect("late V2 reconfigures immediately");
        assert!(state.media.current() > legacy_epoch);
        assert!(state.caps.supports_420.is_some_and(|caps| !caps.h264));
        assert!(matches!(
            ctl_rx.try_recv(),
            Ok(ControlMessage::ConfigureVideoTrack(_))
        ));
        let v2_epoch = state.media.current();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_legacy_capabilities_event(),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0 + CAPABILITY_V2_GRACE + Duration::from_millis(200),
        )
        .await
        .expect("later legacy feedback also reconfigures immediately");
        assert!(state.media.current() > v2_epoch);
        assert_eq!(state.caps.supports_420, None);
        assert!(matches!(
            ctl_rx.try_recv(),
            Ok(ControlMessage::ConfigureVideoTrack(_))
        ));
        drop(media_tx);
        media_thread.join().expect("fake media thread");
        unregister_session(session_id);
    }

    #[tokio::test]
    async fn f06_capability_timeout_syncs_default_caps_without_sleeping() {
        let session_id = 0xF06A_0003;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let mut state = test_state(
            &info,
            direct_ip(62),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let t0 = Instant::now();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("caps-timeout", session_id, f05_desktop_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            t0,
        )
        .await
        .expect("authentication accepted");
        let early = sync_tracks_after_capability_timeout(
            &mut state,
            &params.settings,
            &media_tx,
            &ctl_tx,
            t0 + CAPABILITY_NEGOTIATION_TIMEOUT - Duration::from_millis(1),
        )
        .await
        .expect("pre-deadline check");
        assert!(!early);
        assert!(state.tracks.is_empty());
        assert!(!state.streaming);
        let expired = sync_tracks_after_capability_timeout(
            &mut state,
            &params.settings,
            &media_tx,
            &ctl_tx,
            t0 + CAPABILITY_NEGOTIATION_TIMEOUT,
        )
        .await
        .expect("deadline fallback");
        assert!(expired);
        assert!(state.capabilities_ready);
        assert_eq!(state.caps, ClientCaps::default());
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        flush_fake_media(&media_tx).await;
        assert!(media_log.lock().contains(&RecordedMediaCmd::Configure(0)));
        drop(media_tx);
        media_thread.join().expect("fake media thread");
        unregister_session(session_id);
    }

    #[tokio::test]
    async fn seamless_app_authenticate_is_rejected_before_any_track_is_configured() {
        let session_id = 0x6001;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        let mut state = test_state(&info, direct_ip(30), throttle);
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let result = handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("legacy-seamless-client", session_id, f05_seamless_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await;
        assert!(
            result.is_err(),
            "an application-mode request must be rejected"
        );
        assert!(!state.authenticated);
        assert!(state.tracks.is_empty());
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages.iter().any(|m| matches!(
                m,
                ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                } if reason == SEAMLESS_APP_UNSUPPORTED_REASON
            )),
            "peer must receive a clear rejection reason: {messages:?}"
        );
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, ControlMessage::ConfigureVideoTrack(_))),
            "no track may be announced for a rejected application session: {messages:?}"
        );
        drop(media_tx);
        media_thread.join().expect("fake media thread");
        let recorded = media_log.lock();
        assert!(
            !recorded
                .iter()
                .any(|c| matches!(c, RecordedMediaCmd::Configure(_))),
            "no track may be configured: {recorded:?}"
        );
        assert!(
            !recorded.iter().any(|c| matches!(
                c,
                RecordedMediaCmd::SetStreaming { on: true, .. }
                    | RecordedMediaCmd::AudioConfig { enabled: true }
            )),
            "no video or audio may start: {recorded:?}"
        );
    }

    #[tokio::test]
    async fn seamless_reauthentication_stops_media_before_rejection_delay() {
        let (params, _) = test_params(0x6003, "Secret99");
        let info = f05_info();
        let mut state = test_state(
            &info,
            direct_ip(32),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.streaming = true;
        state.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        let media = Arc::clone(&state.media);
        let epoch = media.current();
        let (media_tx, media_rx) = std_mpsc::channel();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let event = f05_fixed_authenticate_event("peer", params.session_id, f05_seamless_mode());
        {
            let rejection = handle_event(
                &params,
                &params.settings,
                &info,
                &mut state,
                event,
                &media_tx,
                &ctl_tx,
                &retx_tx,
                Instant::now(),
            );
            tokio::pin!(rejection);
            // Poll through the first suspension (the 300 ms grace period), not teardown.
            tokio::select! { biased;
                result = &mut rejection => panic!("expected the rejection delay: {result:?}"),
                _ = std::future::ready(()) => {}
            }
            assert_ne!(epoch, media.current());
            assert!(matches!(
                media_rx.try_recv(),
                Ok(MediaCmd::AudioConfig { enabled: false, .. })
            ));
            for display_id in 0..2 {
                assert!(
                    matches!(media_rx.try_recv(), Ok(MediaCmd::Close { display_id: id }) if id == display_id)
                );
                assert!(matches!(
                    ctl_rx.try_recv(),
                    Ok(ControlMessage::RemoveVideoTrack { .. })
                ));
            }
            assert!(
                matches!(media_rx.try_recv(), Ok(MediaCmd::SetStreaming { on: false, tracks, .. }) if tracks.is_empty())
            );
            assert!(
                matches!(ctl_rx.try_recv(), Ok(ControlMessage::AuthResult { accepted: false, reason, .. }) if reason == SEAMLESS_APP_UNSUPPORTED_REASON)
            );
            assert!(
                media
                    .send_if_current(epoch, async { panic!("stale audio") })
                    .await
                    .is_none()
            );
            assert!(rejection.await.is_err());
        }
        assert!(state.application_capture_rejected && state.tracks.is_empty());
        assert!(!state.authenticated && !state.streaming);
    }

    #[tokio::test]
    async fn seamless_app_switch_stops_tracks_and_audio_until_explicit_desktop_switch() {
        let session_id = 0x6002;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        let mut state = test_state(&info, direct_ip(31), throttle);
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, mut retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let now = Instant::now();

        // Establish a full-desktop session with one active track and streaming enabled.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("desktop-client", session_id, f05_desktop_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("desktop auth accepted");
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_v2_capabilities_event(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: true,
            }),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("V2 negotiation establishes the initial track");
        assert!(state.authenticated);
        assert_eq!(state.tracks.values().copied().collect::<Vec<_>>(), vec![0]);
        state.streaming = true;
        let _: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        media_log.lock().clear();

        // Client enables audio while in desktop mode.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::AudioConfig {
                enabled: true,
                codec: AudioCodec::PcmI16Lossless,
                sample_rate_hz: 48_000,
                channels: 2,
            }),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("audio config");
        flush_fake_media(&media_tx).await;
        media_log.lock().clear();

        // Hold a partially sent burst, a queued retransmit and a drained audio packet.
        let epoch = state.media.current();
        let shards = FecVideoPacketizer::new(0)
            .packetize_frame(1, 0, 42, true, false, 0, 0, &[7; 2048])
            .unwrap();
        assert!(state.media.record(epoch, &shards));
        assert!(
            state
                .media
                .send_if_current(epoch, async { &shards[0] })
                .await
                .is_some()
        );
        let nack = || {
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::SelectiveNack {
                    track_id: 1,
                    frame_id: 42,
                    missing_shards: vec![0],
                },
            ))
        };
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            nack(),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .unwrap();
        let (retx_epoch, retx) = retx_rx.try_recv().expect("cached NACK reply");
        let media = Arc::clone(&state.media);
        let pending_audio = media.send_if_current(epoch, async { "audio" });

        // Requesting application capture must be rejected, stop old tracks and mute audio.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::SwitchViewMode(f05_seamless_mode())),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("rejected mode switch keeps the session alive");
        flush_fake_media(&media_tx).await;
        assert!(state.authenticated);
        assert!(
            state.tracks.is_empty(),
            "old desktop tracks must be stopped"
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, ControlMessage::RemoveVideoTrack { track_id: 1 })),
            "old track must be removed: {messages:?}"
        );
        assert!(
            messages.iter().any(|m| matches!(
                m,
                ControlMessage::SeamlessEvent(SeamlessWindowEvent::AppLaunchFailed {
                    app_id,
                    reason,
                }) if app_id == "notepad.exe" && reason == SEAMLESS_APP_UNSUPPORTED_REASON
            )),
            "peer must receive a clear rejection reason: {messages:?}"
        );
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, ControlMessage::ConfigureVideoTrack(_))),
            "no replacement track may be configured: {messages:?}"
        );
        {
            let recorded = media_log.lock();
            assert!(
                recorded.contains(&RecordedMediaCmd::Close(0)),
                "old track encoder must close: {recorded:?}"
            );
            assert!(
                recorded
                    .iter()
                    .any(|c| matches!(c, RecordedMediaCmd::AudioConfig { enabled: false })),
                "system audio must be disabled: {recorded:?}"
            );
            assert!(
                recorded.iter().any(|c| matches!(
                    c,
                    RecordedMediaCmd::SetStreaming { on: false, tracks } if tracks.is_empty()
                )),
                "streaming must stop with no tracks: {recorded:?}"
            );
            assert!(
                !recorded
                    .iter()
                    .any(|c| matches!(c, RecordedMediaCmd::Configure(_))),
                "no desktop track may be configured for an application request: {recorded:?}"
            );
        }
        media_log.lock().clear();

        assert!(pending_audio.await.is_none());
        assert!(
            media
                .send_if_current(epoch, async { &shards[1] })
                .await
                .is_none()
        );
        assert!(
            media
                .send_if_current(retx_epoch, async { retx })
                .await
                .is_none()
        );
        assert!(
            !media.record(epoch, &shards),
            "late FEC must not refill the cache"
        );

        // Control traffic while rejected must not revive tracks or system audio.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::AudioConfig {
                enabled: true,
                codec: AudioCodec::PcmI16Lossless,
                sample_rate_hz: 48_000,
                channels: 2,
            }),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("audio config while rejected");
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 160,
                },
            )),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("caps while rejected");
        flush_fake_media(&media_tx).await;
        assert!(state.tracks.is_empty());
        {
            let recorded = media_log.lock();
            assert!(
                !recorded
                    .iter()
                    .any(|c| matches!(c, RecordedMediaCmd::Configure(_))),
                "no track may be recreated while rejected: {recorded:?}"
            );
            assert!(
                !recorded.iter().any(|c| matches!(
                    c,
                    RecordedMediaCmd::SetStreaming { on: true, tracks } if !tracks.is_empty()
                )),
                "streaming must not restart with tracks while rejected: {recorded:?}"
            );
            assert!(
                !recorded
                    .iter()
                    .any(|c| matches!(c, RecordedMediaCmd::AudioConfig { enabled: true })),
                "audio must stay muted while rejected: {recorded:?}"
            );
        }
        media_log.lock().clear();
        let _: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();

        // Only an explicit full-desktop selection restores desktop video and audio.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::SwitchViewMode(f05_desktop_mode())),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("explicit desktop switch");
        flush_fake_media(&media_tx).await;
        assert_eq!(state.tracks.len(), 1);
        // Old packets stay revoked when the desktop reuses the same track ID.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            nack(),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .unwrap();
        assert!(retx_rx.try_recv().is_err());
        assert!(
            media
                .send_if_current(epoch, async { "old" })
                .await
                .is_none()
        );
        assert_eq!(
            media
                .send_if_current(media.current(), async { "new" })
                .await,
            Some("new")
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, ControlMessage::ConfigureVideoTrack(_))),
            "desktop track must be announced again: {messages:?}"
        );
        {
            let recorded = media_log.lock();
            assert!(
                recorded.contains(&RecordedMediaCmd::Configure(0)),
                "desktop track must be configured again: {recorded:?}"
            );
            assert!(
                recorded.iter().any(|c| matches!(
                    c,
                    RecordedMediaCmd::SetStreaming { on: true, tracks } if !tracks.is_empty()
                )),
                "desktop streaming must restart explicitly: {recorded:?}"
            );
            assert!(
                recorded
                    .iter()
                    .any(|c| matches!(c, RecordedMediaCmd::AudioConfig { enabled: true })),
                "audio preference must be restored on explicit desktop switch: {recorded:?}"
            );
        }
        drop(media_tx);
        media_thread.join().expect("fake media thread");
    }

    use super::super::backend::{EncodedFrame, format_tag};

    const E10_TERMINAL_PREFIX: &str = "terminal video encode failure";

    fn e10_profile(codec: VideoCodec, chroma: ChromaFormat) -> TrackProfile {
        TrackProfile {
            codec,
            chroma,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::VisualLossless444,
            width: 1920,
            height: 1080,
            target_fps: 15,
            max_bitrate_kbps: 20_000,
            intra_refresh: false,
        }
    }

    struct FakeMediaBackendState {
        profile: TrackProfile,
        topology: DisplayTopology,
        configure_calls: Vec<u32>,
        configure_caps: Vec<ClientCaps>,
        configure_errors: BTreeMap<u32, String>,
        close_calls: Vec<u32>,
        capture_calls: Vec<u32>,
        terminal_displays: BTreeSet<u32>,
        failing_displays: BTreeSet<u32>,
        fallback_display: Option<u32>,
        fallback_profile: Option<TrackProfile>,
        fallback_emitted: bool,
        dual_nv12: bool,
        pending_profile_updates: BTreeMap<u32, TrackProfile>,
        next_frame_id: u32,
    }

    impl FakeMediaBackendState {
        fn new(profile: TrackProfile) -> Self {
            Self {
                profile,
                topology: DisplayTopology {
                    displays: Vec::new(),
                    privacy_blank_screen: false,
                },
                configure_calls: Vec::new(),
                configure_caps: Vec::new(),
                configure_errors: BTreeMap::new(),
                close_calls: Vec::new(),
                capture_calls: Vec::new(),
                terminal_displays: BTreeSet::new(),
                failing_displays: BTreeSet::new(),
                fallback_display: None,
                fallback_profile: None,
                fallback_emitted: false,
                dual_nv12: false,
                pending_profile_updates: BTreeMap::new(),
                next_frame_id: 0,
            }
        }
    }

    struct FakeMediaBackend {
        state: Arc<Mutex<FakeMediaBackendState>>,
    }

    impl HostBackend for FakeMediaBackend {
        fn name(&self) -> String {
            "Fake E10 Backend".into()
        }

        fn topology(&self) -> DisplayTopology {
            self.state.lock().topology.clone()
        }

        fn configure_track(
            &mut self,
            display_id: u32,
            _caps: ClientCaps,
            _quality: EncodeQualityMode,
            _target_fps: u16,
            _max_bitrate_kbps: u32,
        ) -> Result<TrackProfile, String> {
            let mut state = self.state.lock();
            state.configure_calls.push(display_id);
            state.configure_caps.push(_caps);
            if let Some(err) = state.configure_errors.get(&display_id) {
                return Err(err.clone());
            }
            Ok(state.profile)
        }

        fn close_track(&mut self, display_id: u32) {
            self.state.lock().close_calls.push(display_id);
        }

        fn capture_and_encode(
            &mut self,
            display_id: u32,
            _timeout_ms: u32,
        ) -> Result<Vec<EncodedFrame>, String> {
            let mut state = self.state.lock();
            state.capture_calls.push(display_id);
            if state.terminal_displays.contains(&display_id) {
                return Err(format!(
                    "{E10_TERMINAL_PREFIX}: display {display_id} rejected the compatibility encode"
                ));
            }
            if state.failing_displays.contains(&display_id) {
                return Err(format!("simulated capture failure on display {display_id}"));
            }
            if state.fallback_display == Some(display_id) && !state.fallback_emitted {
                state.fallback_emitted = true;
                let profile = state
                    .fallback_profile
                    .expect("fallback test must configure a fallback profile");
                state.pending_profile_updates.insert(display_id, profile);
            }
            state.next_frame_id = state.next_frame_id.saturating_add(1);
            let frame_id = state.next_frame_id;
            let mut frames = vec![EncodedFrame {
                substream_id: 0,
                frame_id,
                is_keyframe: true,
                is_intra_refresh: false,
                host_encode_us: 100,
                format_tag: format_tag(VideoCodec::H264, ChromaFormat::Yuv420),
                bitstream: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00]),
            }];
            if state.dual_nv12 {
                let mut chroma = frames[0].clone();
                chroma.substream_id = 1;
                frames.push(chroma);
            }
            Ok(frames)
        }

        fn take_profile_update(&mut self, display_id: u32) -> Option<TrackProfile> {
            self.state
                .lock()
                .pending_profile_updates
                .remove(&display_id)
        }

        fn is_terminal_video_error(&self, message: &str) -> bool {
            message.starts_with(E10_TERMINAL_PREFIX)
        }

        fn force_keyframe(&mut self, _display_id: u32) {}

        fn invalidate_reference(
            &mut self,
            _display_id: u32,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) {
        }

        fn inject_input(&mut self, _events: &[InputEvent]) -> Result<(), String> {
            Ok(())
        }
    }

    struct FakeMediaLoop {
        media_tx: std_mpsc::Sender<MediaCmd>,
        ctl_rx: mpsc::UnboundedReceiver<ControlMessage>,
        flush_rx: mpsc::UnboundedReceiver<EgressFlushRequest>,
        shard_rx: media_flow::AsyncVideoReceiver<(u64, Vec<EncodedVideoShard>)>,
        media: Arc<MediaGate>,
        backend_failed: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeMediaLoop {
        async fn start(state: Arc<Mutex<FakeMediaBackendState>>) -> Self {
            let settings = Arc::new(HostSettings {
                device_id: "e10-test-host".into(),
                device_name: "E10 Test Host".into(),
                password: None,
                quality: EncodeQualityMode::VisualLossless444,
                target_fps: 15,
                max_bitrate_kbps: 20_000,
                fec_overhead_percent: 20,
            });
            let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
            let (shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
            let (cursor_tx, _cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
            let (audio_tx, _audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
            let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
            let (flush_tx, flush_rx) = mpsc::unbounded_channel();
            let media = Arc::new(MediaGate::new());
            let backend_failed = Arc::new(AtomicBool::new(false));
            let (init_tx, init_rx) = oneshot::channel();
            let factory: BackendFactory = {
                let state = Arc::clone(&state);
                Arc::new(move || {
                    Ok(Box::new(FakeMediaBackend {
                        state: Arc::clone(&state),
                    }) as Box<dyn HostBackend>)
                })
            };
            let thread = std::thread::spawn({
                let media = Arc::clone(&media);
                let backend_failed = Arc::clone(&backend_failed);
                let egress_flush = EgressFlush::direct(flush_tx);
                move || {
                    media_loop(
                        0xE10,
                        factory,
                        settings,
                        media_rx,
                        shard_tx,
                        cursor_tx,
                        audio_tx,
                        ctl_tx,
                        media,
                        backend_failed,
                        egress_flush,
                        init_tx,
                    );
                }
            });
            init_rx
                .await
                .expect("media loop should report backend info")
                .expect("fake backend should initialize");
            Self {
                media_tx,
                ctl_rx,
                flush_rx,
                shard_rx,
                media,
                backend_failed,
                thread: Some(thread),
            }
        }

        async fn configure_result(&self, display_id: u32) -> Result<TrackProfile, String> {
            let (reply, reply_rx) = oneshot::channel();
            self.media_tx
                .send(MediaCmd::Configure {
                    track_id: 1,
                    display_id,
                    caps: ClientCaps::default(),
                    quality: EncodeQualityMode::VisualLossless444,
                    target_fps: 15,
                    max_bitrate_kbps: 20_000,
                    reply,
                })
                .expect("media command channel open");
            reply_rx.await.expect("configure reply")
        }

        async fn configure(&self, display_id: u32) -> TrackProfile {
            self.configure_result(display_id)
                .await
                .expect("configure should succeed")
        }

        fn set_streaming(&self, tracks: Vec<(u16, u32)>) {
            self.set_streaming_at_fps(tracks, 15);
        }

        fn set_streaming_at_fps(&self, tracks: Vec<(u16, u32)>, fps: u16) {
            self.media_tx
                .send(MediaCmd::SetStreaming {
                    on: true,
                    epoch: 0,
                    tracks,
                    fps,
                })
                .expect("media command channel open");
        }
    }

    impl Drop for FakeMediaLoop {
        fn drop(&mut self) {
            let _ = self.media_tx.send(MediaCmd::Shutdown);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    async fn next_control(media: &mut FakeMediaLoop) -> ControlMessage {
        tokio::time::timeout(Duration::from_secs(2), media.ctl_rx.recv())
            .await
            .expect("control message within timeout")
            .expect("control channel open")
    }

    async fn wait_for_backend_failed(media: &FakeMediaLoop) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !media.backend_failed.load(Ordering::Relaxed) {
            assert!(
                Instant::now() < deadline,
                "backend_failed must be set after the egress flush is acknowledged"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn ack_flush_barrier(media: &mut FakeMediaLoop) {
        let request = tokio::time::timeout(Duration::from_secs(2), media.flush_rx.recv())
            .await
            .expect("flush barrier request within timeout")
            .expect("flush channel open");
        assert!(
            !media.backend_failed.load(Ordering::Relaxed),
            "media thread must wait for the flush acknowledgement before backend_failed"
        );
        request.ack();
        wait_for_backend_failed(media).await;
    }

    /// Builds two loopback transports sharing one E2EE session with direct paths installed.
    fn loopback_transports(
        session_id: u64,
    ) -> (Arc<HybridSessionTransport>, Arc<HybridSessionTransport>) {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let client_sock =
            Arc::new(HybridSessionTransport::bind_dual_stack_any().expect("client socket"));
        let host_sock =
            Arc::new(HybridSessionTransport::bind_dual_stack_any().expect("host socket"));
        let client_addr: SocketAddr = format!(
            "127.0.0.1:{}",
            client_sock.local_addr().expect("client addr").port()
        )
        .parse()
        .expect("client loopback addr");
        let host_addr: SocketAddr = format!(
            "127.0.0.1:{}",
            host_sock.local_addr().expect("host addr").port()
        )
        .parse()
        .expect("host loopback addr");
        let client_cipher = Arc::new(
            SessionCipher::from_ecdh(&client_key, &host_key.public_bytes(), session_id, true)
                .expect("client cipher"),
        );
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .expect("host cipher"),
        );
        let client_tx = Arc::new(HybridSessionTransport::new(
            client_sock,
            session_id,
            "e10-client",
            client_cipher,
            1,
        ));
        let host_tx = Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "e10-host",
            host_cipher,
            1,
        ));
        client_tx.set_direct_peer(host_addr, TransportTier::LanDirect);
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);
        (client_tx, host_tx)
    }

    async fn assert_backend_init_failure_delivered(fed: bool, session_id: u64) {
        let (client_tx, host_tx) = loopback_transports(session_id);
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let (mut params, _) = test_params(session_id, "Secret99");
        params.backend = Arc::new(|| Err("simulated backend factory failure".into()));
        params.events = events_tx;
        let (fed_tx, fed_rx) = mpsc::unbounded_channel();
        let source = if fed {
            DatagramSource::Fed(fed_rx)
        } else {
            DatagramSource::Socket
        };
        let router = fed.then(|| {
            let socket = Arc::clone(host_tx.socket());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65_536];
                loop {
                    let Ok((len, src)) = socket.recv_from(&mut buf).await else {
                        break;
                    };
                    if fed_tx
                        .send((Bytes::copy_from_slice(&buf[..len]), src))
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        let running = run(params, Arc::clone(&host_tx), source);
        let receiving = tokio::time::timeout(Duration::from_secs(3), client_tx.recv_event());
        let ((), received) = tokio::join!(running, receiving);
        if let Some(router) = router {
            router.abort();
        }
        let event = received
            .expect("initialization rejection within timeout")
            .expect("client receives initialization rejection");
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name,
                topology,
            }) => {
                assert!(!accepted);
                assert_eq!(
                    reason,
                    "host capture/encode failed: simulated backend factory failure"
                );
                assert!(host_gpu_name.is_empty());
                assert!(topology.is_none());
            }
            other => panic!("expected initialization AuthResult, got {other:?}"),
        }
        let events: Vec<HostEvent> = std::iter::from_fn(|| events_rx.try_recv().ok()).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            HostEvent::SessionEnded { reason, .. }
                if reason == "host capture/encode failed: simulated backend factory failure"
        )));
    }

    #[tokio::test]
    async fn f06_backend_init_failure_rejection_is_reliably_delivered_socket() {
        assert_backend_init_failure_delivered(false, 0xF06B_0001).await;
    }

    #[tokio::test]
    async fn f06_backend_init_failure_rejection_is_reliably_delivered_fed() {
        assert_backend_init_failure_delivered(true, 0xF06B_0002).await;
    }

    #[tokio::test]
    async fn e10_dual_nv12_substreams_share_one_production_queue_batch() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.dual_nv12 = true;
            state
        }));
        let media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.set_streaming(vec![(7, 0)]);
        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("Dual-NV12 batch within timeout")
            .expect("video queue open");
        let mut substreams: Vec<u8> = batch
            .1
            .iter()
            .map(|shard| shard.header.substream_id)
            .collect();
        substreams.sort_unstable();
        substreams.dedup();
        assert_eq!(substreams, vec![0, 1]);
        assert!(
            batch
                .1
                .iter()
                .all(|shard| shard.header.track_id == 7 && shard.header.frame_id == 1)
        );
    }

    #[tokio::test]
    async fn e10_fallback_configure_is_announced_before_the_same_tick_frame() {
        let initial = e10_profile(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
        let actual = TrackProfile {
            codec: VideoCodec::H264,
            chroma: ChromaFormat::Yuv420,
            bit_depth: ColorBitDepth::Bit8Sdr,
            quality_mode: EncodeQualityMode::AdaptiveWan,
            width: 1280,
            height: 720,
            target_fps: 15,
            max_bitrate_kbps: 8_000,
            intra_refresh: false,
        };
        let state = Arc::new(Mutex::new({
            let mut state = FakeMediaBackendState::new(initial);
            state.fallback_display = Some(0);
            state.fallback_profile = Some(actual);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.set_streaming(vec![(7, 0)]);

        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("frame batch within timeout")
            .expect("video queue open");
        assert_eq!(batch.0, 0);
        assert_eq!(batch.1[0].header.track_id, 7);

        // The media loop enqueues ConfigureVideoTrack before pushing the frame batch, so the
        // reliable control FIFO holds the announcement once the frame is observable.
        let control = media
            .ctl_rx
            .try_recv()
            .expect("ConfigureVideoTrack must already be queued when the frame arrives");
        match control {
            ControlMessage::ConfigureVideoTrack(cfg) => {
                assert_eq!(cfg.track_id, 7);
                assert_eq!(cfg.target_id, 0);
                assert_eq!(cfg.codec, VideoCodec::H264);
                assert_eq!(cfg.chroma, ChromaFormat::Yuv420);
                assert_eq!(cfg.bit_depth, ColorBitDepth::Bit8Sdr);
                assert_eq!(cfg.quality_mode, EncodeQualityMode::AdaptiveWan);
                assert_eq!(cfg.width, 1280);
                assert_eq!(cfg.height, 720);
                assert_eq!(cfg.target_fps, 15);
                assert_eq!(cfg.max_bitrate_kbps, 8_000);
                assert!(!cfg.intra_refresh);
            }
            other => panic!("expected ConfigureVideoTrack, got {other:?}"),
        }

        // The profile update is surfaced exactly once across subsequent ticks.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let later: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            !later
                .iter()
                .any(|msg| matches!(msg, ControlMessage::ConfigureVideoTrack(_))),
            "fallback profile must be announced exactly once: {later:?}"
        );
    }

    #[tokio::test]
    async fn e10_terminal_track_error_stops_only_the_failed_track() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.terminal_displays.insert(0);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.configure(1).await;
        media.set_streaming(vec![(1, 0), (2, 1)]);

        let control = tokio::time::timeout(Duration::from_secs(2), media.ctl_rx.recv())
            .await
            .expect("control message within timeout")
            .expect("control channel open");
        match control {
            ControlMessage::RemoveVideoTrack { track_id } => assert_eq!(track_id, 1),
            other => panic!("expected RemoveVideoTrack, got {other:?}"),
        }
        // The terminal error is delivered to the control layer with its reason intact.
        let failures = media.media.take_terminal_tracks();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, 1);
        assert_eq!(failures[0].1, 0);
        assert!(failures[0].2.starts_with(E10_TERMINAL_PREFIX));

        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("healthy track frame within timeout")
            .expect("video queue open");
        assert_eq!(batch.1[0].header.track_id, 2);

        // A later SetStreaming list that still mentions the failed display (stale control
        // state) must not resurrect it.
        media.set_streaming(vec![(1, 0), (2, 1)]);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let snapshot = state.lock();
        assert_eq!(
            snapshot.capture_calls.iter().filter(|id| **id == 0).count(),
            1
        );
        assert_eq!(
            snapshot
                .configure_calls
                .iter()
                .filter(|id| **id == 0)
                .count(),
            1
        );
        assert_eq!(
            snapshot.close_calls.iter().filter(|id| **id == 0).count(),
            1
        );
        assert!(snapshot.capture_calls.iter().any(|id| *id == 1));
        drop(snapshot);
        assert!(!media.backend_failed.load(Ordering::Relaxed));
        let pending: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            !pending.iter().any(|msg| matches!(
                msg,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "a healthy track must keep the session alive: {pending:?}"
        );
    }

    #[tokio::test]
    async fn e10_all_tracks_terminal_failure_ends_with_rejection() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.terminal_displays.insert(0);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.set_streaming(vec![(1, 0)]);

        let control = tokio::time::timeout(Duration::from_secs(2), media.ctl_rx.recv())
            .await
            .expect("rejection within timeout")
            .expect("control channel open");
        let expected_error =
            format!("{E10_TERMINAL_PREFIX}: display 0 rejected the compatibility encode");
        match control {
            ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name,
                topology,
            } => {
                assert!(!accepted);
                assert_eq!(
                    reason,
                    format!("host capture/encode failed: track 1 (display 0): {expected_error}")
                );
                assert!(host_gpu_name.is_empty());
                assert!(topology.is_none());
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        ack_flush_barrier(&mut media).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        let snapshot = state.lock();
        assert_eq!(snapshot.capture_calls, vec![0]);
        assert_eq!(snapshot.configure_calls, vec![0]);
        assert_eq!(snapshot.close_calls, vec![0]);
        drop(snapshot);
        let pending: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            pending.is_empty(),
            "session must terminate after one rejection: {pending:?}"
        );
    }

    #[tokio::test]
    async fn e10_terminal_display_configure_returns_error_without_profile_announcement() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.terminal_displays.insert(0);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        // Populate the old cached profile before capture marks the display terminal.
        media.configure(0).await;
        media.configure(1).await;
        media.set_streaming(vec![(1, 0), (2, 1)]);
        match next_control(&mut media).await {
            ControlMessage::RemoveVideoTrack { track_id: 1 } => {}
            other => panic!("expected terminal track removal, got {other:?}"),
        }
        let error = media
            .configure_result(0)
            .await
            .expect_err("terminal display must not return its cached profile");
        assert!(error.starts_with(TERMINAL_VIDEO_ENCODE_PREFIX));
        let controls: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            !controls
                .iter()
                .any(|message| matches!(message, ControlMessage::ConfigureVideoTrack(_))),
            "terminal Configure must not produce a new client announcement: {controls:?}"
        );
    }

    #[tokio::test]
    async fn s04_quarantined_track_is_removed_reported_and_retryable() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.failing_displays.insert(0);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.configure(1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 360);

        // The 60-failure budget quarantines only display 0 and still notifies peer + control.
        let control = next_control(&mut media).await;
        match control {
            ControlMessage::RemoveVideoTrack { track_id } => assert_eq!(track_id, 1),
            other => {
                panic!("expected RemoveVideoTrack for the quarantined track, got {other:?}")
            }
        }
        let quarantined = media.media.take_quarantined_tracks();
        assert_eq!(quarantined.len(), 1);
        assert_eq!((quarantined[0].0, quarantined[0].1), (1, 0));
        assert!(
            quarantined[0]
                .2
                .contains("simulated capture failure on display 0"),
            "quarantine report must keep the last error: {quarantined:?}"
        );
        assert!(media.media.take_terminal_tracks().is_empty());
        assert!(!media.backend_failed.load(Ordering::Relaxed));
        let pending: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            !pending.iter().any(|msg| matches!(
                msg,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "a healthy track must keep the session alive: {pending:?}"
        );

        // The healthy track keeps streaming without interruption.
        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("healthy track frame within timeout")
            .expect("video queue open");
        assert!(batch.1.iter().all(|shard| shard.header.track_id == 2));

        // Quarantine is not permanent: explicit reconfiguration retries display 0.
        state.lock().failing_displays.remove(&0);
        media.configure(0).await;
        // Both fake tracks emit keyframes, so the queue keeps the last track pushed each tick.
        media.set_streaming(vec![(2, 1), (3, 0)]);
        let retried = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let batch = media.shard_rx.recv().await.expect("video queue open");
                if batch.1.iter().any(|shard| shard.header.track_id == 3) {
                    break batch;
                }
            }
        })
        .await
        .expect("retried track frames within timeout");
        assert!(retried.1.iter().any(|shard| shard.header.track_id == 3));
        let snapshot = state.lock();
        assert_eq!(
            snapshot
                .configure_calls
                .iter()
                .filter(|id| **id == 0)
                .count(),
            2,
            "explicit reconfiguration must call configure_track again"
        );
        assert!(
            snapshot.close_calls.contains(&0),
            "quarantine must close the isolated backend track"
        );
        drop(snapshot);
        assert!(!media.backend_failed.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn s04_control_layer_absorbs_quarantined_track_without_permanent_terminal() {
        let info = f05_info();
        let (params, _) = test_params(0x6004, "Secret99");
        let mut state = test_state(
            &info,
            direct_ip(40),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.view_mode = f05_desktop_mode();
        state.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        state
            .media
            .record_quarantined_track(1, 0, "simulated capture failure on display 0".into());
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();

        state.absorb_terminal_track_failures(&ctl_tx);
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        assert!(
            !state.terminal_displays.contains(&0),
            "a quarantined display must stay retryable"
        );
        assert!(
            ctl_rx.try_recv().is_err(),
            "the media thread already sent RemoveVideoTrack for the reported track"
        );

        // A later explicit sync reconfigures the quarantined display under a fresh track.
        sync_tracks(&mut state, &params.settings, &media_tx, &ctl_tx)
            .await
            .expect("explicit reconfiguration must retry the quarantined display");
        flush_fake_media(&media_tx).await;
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages
                .iter()
                .any(|m| matches!(m, ControlMessage::RemoveVideoTrack { track_id: 2 })),
            "stale tracks must still be removed: {messages:?}"
        );
        assert!(
            messages.iter().any(|m| matches!(
                m,
                ControlMessage::ConfigureVideoTrack(cfg)
                    if cfg.track_id == 1 && cfg.target_id == 0
            )),
            "quarantined display must be announced again: {messages:?}"
        );
        {
            let recorded = media_log.lock();
            assert!(recorded.contains(&RecordedMediaCmd::Close(1)));
            assert!(recorded.contains(&RecordedMediaCmd::Configure(0)));
        }

        // Terminal failures remain permanently terminal for the control layer.
        state
            .media
            .record_terminal_track(2, 1, "terminal failure".into());
        state.absorb_terminal_track_failures(&ctl_tx);
        assert!(state.terminal_displays.contains(&1));
        drop(media_tx);
        media_thread.join().expect("fake media thread");
    }

    #[tokio::test]
    async fn s04_switch_to_only_terminal_display_rejects_instead_of_idling() {
        let session_id = 0x5040_0001;
        let (params, _) = test_params(session_id, "Secret99");
        let info = two_display_info();
        let terminal_error = format!("{E10_TERMINAL_PREFIX}: display 0 is terminal");
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        backend_state
            .lock()
            .configure_errors
            .insert(0, terminal_error.clone());
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(70),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("healthy display keeps the initial session alive");
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        let _: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();

        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        let failure = sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect_err("selecting only the terminal display must reject explicitly");
        assert!(failure.rejection_queued);
        assert!(failure.reason.contains("display 0"));
        assert!(failure.reason.contains(&terminal_error));
        assert!(!failure.reason.contains("display 1"));
        assert!(state.tracks.is_empty());
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult { accepted: false, reason, .. }
                if reason == &failure.reason
        )));
        assert!(
            backend_state.lock().close_calls.contains(&1),
            "the healthy display leaving the new selection must be closed"
        );
    }

    #[tokio::test]
    async fn s04_track_ids_never_reused_across_view_switches() {
        let session_id = 0x5040_0002;
        let (params, _) = test_params(session_id, "Secret99");
        let info = two_display_info();
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(71),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        for (display, expected_track) in [(0, 1), (1, 2), (0, 3), (1, 4)] {
            state.view_mode = SessionViewMode::FullDesktop {
                active_display_ids: vec![display],
            };
            sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
                .await
                .expect("view switch configures a fresh track");
            assert_eq!(state.tracks, BTreeMap::from([(expected_track, display)]));
        }
        assert_eq!(state.next_track_id, 5);
    }

    #[tokio::test]
    async fn e10_terminal_display_reentering_selection_gets_fresh_track() {
        let session_id = 0xE10C_7E14;
        let (params, _) = test_params(session_id, "Secret99");
        let info = two_display_info();
        let terminal_error = format!("{E10_TERMINAL_PREFIX}: display 0 is terminal");
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        backend_state
            .lock()
            .configure_errors
            .insert(0, terminal_error);
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(75),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("healthy display survives the terminal peer display");
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("terminal display leaves the selection");
        assert!(state.terminal_displays.is_empty());
        assert!(state.track_failures.is_empty());
        backend_state.lock().configure_errors.remove(&0);
        let _: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();

        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("re-entering display gets a fresh backend track");
        assert_eq!(state.tracks, BTreeMap::from([(3, 0)]));
        assert!(state.terminal_displays.is_empty());
        assert!(state.track_failures.is_empty());
        assert!(
            std::iter::from_fn(|| ctl_rx.try_recv().ok()).any(|message| matches!(
                message,
                ControlMessage::ConfigureVideoTrack(config)
                    if config.track_id == 3 && config.target_id == 0
            ))
        );
    }

    #[tokio::test]
    async fn s04_all_tracks_failure_rejection_aggregates_each_track_detail_and_waits_for_flush() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.terminal_displays.insert(1);
            state.failing_displays.insert(0);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.configure(1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 360);

        // The terminal track fails first while the failing track spends its budget.
        let control = next_control(&mut media).await;
        match control {
            ControlMessage::RemoveVideoTrack { track_id } => assert_eq!(track_id, 2),
            other => {
                panic!("expected RemoveVideoTrack for the terminal track, got {other:?}")
            }
        }
        // When the last active track is quarantined, one rejection lists both failures.
        let control = next_control(&mut media).await;
        match control {
            ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name,
                topology,
            } => {
                assert!(!accepted);
                let first = reason
                    .find("track 1 (display 0): simulated capture failure on display 0")
                    .unwrap_or_else(|| panic!("missing quarantined track detail: {reason}"));
                let second = reason
                    .find(
                        "track 2 (display 1): terminal video encode failure: display 1 rejected the compatibility encode",
                    )
                    .unwrap_or_else(|| panic!("missing terminal track detail: {reason}"));
                assert!(
                    first < second,
                    "details must be ordered by track id: {reason}"
                );
                assert!(reason.starts_with("host capture/encode failed: "));
                assert!(host_gpu_name.is_empty());
                assert!(topology.is_none());
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        let quarantined = media.media.take_quarantined_tracks();
        assert_eq!(quarantined.len(), 1);
        assert_eq!((quarantined[0].0, quarantined[0].1), (1, 0));
        let terminal = media.media.take_terminal_tracks();
        assert_eq!(terminal.len(), 1);
        assert_eq!((terminal[0].0, terminal[0].1), (2, 1));

        // The rejection waits for the egress flush barrier before backend_failed is flagged.
        ack_flush_barrier(&mut media).await;
        let snapshot = state.lock();
        assert_eq!(
            snapshot.capture_calls.iter().filter(|id| **id == 0).count(),
            60
        );
        assert_eq!(
            snapshot.capture_calls.iter().filter(|id| **id == 1).count(),
            1
        );
    }

    #[tokio::test]
    async fn s04_same_tick_terminal_failures_aggregate_both_tracks() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.terminal_displays.insert(0);
            state.terminal_displays.insert(1);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.configure(1).await;
        media.set_streaming(vec![(1, 0), (2, 1)]);

        let control = next_control(&mut media).await;
        match control {
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } => {
                assert!(
                    reason.contains(
                        "track 1 (display 0): terminal video encode failure: display 0 rejected the compatibility encode"
                    ),
                    "missing track 1 detail: {reason}"
                );
                assert!(
                    reason.contains(
                        "track 2 (display 1): terminal video encode failure: display 1 rejected the compatibility encode"
                    ),
                    "missing track 2 detail: {reason}"
                );
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        ack_flush_barrier(&mut media).await;
    }

    #[tokio::test]
    async fn s04_runtime_configure_failure_queues_explicit_rejection_with_reason() {
        let session_id = 0xE10C_0F16;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(41),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let now = Instant::now();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("runtime-client", session_id, f05_desktop_mode()),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("desktop authentication accepted");
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_v2_capabilities_event(Chroma420Caps {
                h264: true,
                hevc: true,
                av1: true,
            }),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("V2 negotiation configures the initial track");
        let initial: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            initial
                .iter()
                .any(|msg| matches!(msg, ControlMessage::AuthResult { accepted: true, .. }))
        );
        assert!(initial.iter().any(|msg| matches!(
            msg,
            ControlMessage::ConfigureVideoTrack(cfg)
                if cfg.track_id == 1 && cfg.target_id == 0
        )));

        backend_state
            .lock()
            .configure_errors
            .insert(0, "simulated encoder reconfigure failure".into());
        let failure = handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: false,
                    supports_hdr10: false,
                    max_refresh_hz: 60,
                },
            )),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect_err("runtime reconfigure failure must end the session");
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains("video track 1 (display 0) configuration failed"),
            "rejection must name the failed track: {}",
            failure.reason
        );
        assert!(
            failure
                .reason
                .contains("simulated encoder reconfigure failure"),
            "rejection must keep the concrete backend error: {}",
            failure.reason
        );
        let after: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            after.iter().any(|msg| matches!(
                msg,
                ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                } if reason == &failure.reason
            )),
            "peer must receive the explicit rejection: {after:?}"
        );
        assert!(
            !after
                .iter()
                .any(|msg| matches!(msg, ControlMessage::ConfigureVideoTrack(_))),
            "no track may be announced after the configuration failure: {after:?}"
        );
    }

    #[tokio::test]
    async fn e10_terminal_configure_reconfigure_error_stops_only_the_failed_track() {
        let session_id = 0xE10C_7E12;
        let (params, _) = test_params(session_id, "Secret99");
        let mut info = f05_info();
        let physical = |id: u32, x: i32| DisplayDescriptor {
            display_id: id,
            name: format!("DISPLAY{id}"),
            gpu_adapter_name: "RTX 5070 Ti".into(),
            is_primary: id == 0,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x: x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        info.topology.displays = vec![physical(0, 0), physical(1, 1920)];
        let mut state = test_state(
            &info,
            direct_ip(42),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        state.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        let terminal_error =
            format!("{E10_TERMINAL_PREFIX}: display 0 rejected the compatibility encode");
        backend_state
            .lock()
            .configure_errors
            .insert(0, terminal_error.clone());
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();

        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("terminal track reconfigure failure must not reject the session");

        assert_eq!(state.terminal_displays, BTreeSet::from([0]));
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        let recorded = state.media.take_terminal_tracks();
        assert_eq!(recorded.len(), 1);
        assert_eq!((recorded[0].0, recorded[0].1), (1, 0));
        assert_eq!(recorded[0].2, terminal_error);
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages
                .iter()
                .any(|msg| matches!(msg, ControlMessage::RemoveVideoTrack { track_id: 1 })),
            "failed track must be removed at the peer: {messages:?}"
        );
        assert!(
            messages.iter().any(|msg| matches!(
                msg,
                ControlMessage::ConfigureVideoTrack(cfg)
                    if cfg.track_id == 2 && cfg.target_id == 1
            )),
            "healthy track must still be announced: {messages:?}"
        );
        assert!(
            !messages.iter().any(|msg| matches!(
                msg,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                } | ControlMessage::RemoveVideoTrack { track_id: 2 }
            )),
            "terminal reconfigure must not reject the session or drop the healthy track: {messages:?}"
        );
        let snapshot = backend_state.lock();
        assert_eq!(snapshot.configure_calls, vec![0, 1]);
        assert_eq!(snapshot.close_calls, vec![0]);
    }

    #[tokio::test]
    async fn s04_egress_flush_drains_queued_rejection_before_abort() {
        let session_id = 0xE10F_1054;
        let (client_tx, host_tx) = loopback_transports(session_id);
        let (control_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
        let ctl_tx = EgressControlSender {
            tx: control_tx.clone(),
        };
        let flush = EgressFlush::ordered(control_tx);
        let (_cursor_tx, cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
        let (_audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        let (_retx_tx, retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let (_shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
        let media = Arc::new(MediaGate::new());
        ctl_tx
            .send(ControlMessage::AuthResult {
                accepted: false,
                reason: "delivered before teardown".into(),
                host_gpu_name: String::new(),
                topology: None,
            })
            .expect("queue the rejection before the egress task polls");
        let egress = tokio::spawn(run_egress_task(
            Arc::clone(&host_tx),
            ctl_rx,
            cursor_rx,
            audio_rx,
            retx_rx,
            shard_rx,
            media,
        ));
        let mut source = DatagramSource::Socket;
        let flushing = flush_egress_pumping_inbound(
            &host_tx,
            &mut source,
            &flush,
            EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
        );
        let receiving = tokio::time::timeout(Duration::from_secs(3), client_tx.recv_event());
        let (outcome, received) = tokio::join!(flushing, receiving);
        let outcome = outcome.expect("ordered flush outcome");
        assert!(outcome.acknowledged);
        assert_eq!(outcome.pending_control, 0);
        assert!(outcome.send_error.is_none());
        let event = received
            .expect("rejection must be delivered before the egress task is aborted")
            .expect("client recv_event");
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) => assert_eq!(reason, "delivered before teardown"),
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn s04_egress_flush_is_bounded_when_egress_never_acknowledges() {
        assert!(EGRESS_FLUSH_TIMEOUT <= Duration::from_secs(2));
        let (flush_tx, _flush_rx) = mpsc::unbounded_channel::<EgressFlushRequest>();
        let flush = EgressFlush::direct(flush_tx);
        let started = Instant::now();
        assert!(flush.flush_blocking(Duration::from_millis(30)).is_none());
        assert!(started.elapsed() >= Duration::from_millis(25));
        let (closed_tx, closed_rx) = mpsc::unbounded_channel::<EgressFlushRequest>();
        drop(closed_rx);
        let closed = EgressFlush::direct(closed_tx);
        assert!(closed.flush_blocking(Duration::from_secs(2)).is_none());
        assert!(closed.flush_async(Duration::from_secs(2)).await.is_none());
    }

    #[tokio::test]
    async fn s04_egress_flush_reports_pending_after_bounded_timeout() {
        let session_id = 0xE10F_1055;
        let (_client_tx, host_tx) = loopback_transports(session_id);
        let (control_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
        control_tx
            .send(EgressControlItem::Control(ControlMessage::AuthResult {
                accepted: false,
                reason: "never acknowledged".into(),
                host_gpu_name: String::new(),
                topology: None,
            }))
            .expect("queue reliable rejection");
        let flush = EgressFlush::ordered(control_tx);
        let (_cursor_tx, cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
        let (_audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        let (_retx_tx, retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let (_shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
        let egress = tokio::spawn(run_egress_task(
            Arc::clone(&host_tx),
            ctl_rx,
            cursor_rx,
            audio_rx,
            retx_rx,
            shard_rx,
            Arc::new(MediaGate::new()),
        ));
        let mut source = DatagramSource::Socket;
        let started = Instant::now();
        let outcome = flush_egress_pumping_inbound(
            &host_tx,
            &mut source,
            &flush,
            EGRESS_FLUSH_TIMEOUT + EGRESS_FLUSH_GRACE,
        )
        .await
        .expect("bounded flush must return its pending outcome");
        assert!(!outcome.acknowledged);
        assert!(outcome.pending_control > 0);
        assert!(outcome.send_error.is_none());
        assert!(started.elapsed() >= EGRESS_FLUSH_TIMEOUT - Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(3));
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn s04_view_switch_and_codec_update_invalidate_media_and_retransmit_cache() {
        let session_id = 0x5040_0003;
        let (params, _) = test_params(session_id, "Secret99");
        let info = two_display_info();
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(72),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial track");
        state.authenticated = true;
        state.capabilities_ready = true;
        let first_epoch = state.media.current();
        let first = FecVideoPacketizer::new(0)
            .packetize_frame(1, 0, 42, true, false, 0, 0, &[7; 256])
            .expect("first shards");
        assert!(state.media.record(first_epoch, &first));
        assert!(!state.media.cache.lock().lookup(1, 42, &[0]).is_empty());
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![1],
                },
            )),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .expect("ordinary view switch");
        assert!(state.media.current() > first_epoch);
        assert!(state.media.cache.lock().lookup(1, 42, &[0]).is_empty());
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        let second_epoch = state.media.current();
        let second = FecVideoPacketizer::new(0)
            .packetize_frame(2, 0, 43, true, false, 0, 0, &[8; 256])
            .expect("second shards");
        assert!(state.media.record(second_epoch, &second));
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_legacy_capabilities_event(),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .expect("codec reconfiguration after negotiation");
        assert!(state.media.current() > second_epoch);
        assert!(state.media.cache.lock().lookup(2, 43, &[0]).is_empty());
        assert!(
            state
                .media
                .send_if_current(second_epoch, async { "stale" })
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn e10_stale_configure_reply_does_not_overwrite_fallback_profile() {
        let session_id = 0xE10C_7E13;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let mut state = test_state(
            &info,
            direct_ip(73),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
        let media_gate = Arc::clone(&state.media);
        let media_ctl = ctl_tx.clone();
        let original = f05_profile();
        let fallback = e10_profile(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
        let thread = std::thread::spawn(move || {
            let Ok(MediaCmd::Configure {
                track_id,
                display_id,
                reply,
                ..
            }) = media_rx.recv()
            else {
                panic!("expected Configure command");
            };
            media_gate.advance_track_profile(track_id);
            media_ctl
                .send(ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
                    track_id,
                    target_id: u64::from(display_id),
                    codec: fallback.codec,
                    chroma: fallback.chroma,
                    bit_depth: fallback.bit_depth,
                    quality_mode: fallback.quality_mode,
                    width: fallback.width,
                    height: fallback.height,
                    target_fps: fallback.target_fps,
                    max_bitrate_kbps: fallback.max_bitrate_kbps,
                    intra_refresh: fallback.intra_refresh,
                }))
                .expect("fallback announcement");
            reply.send(Ok(original)).expect("stale configure reply");
        });
        sync_tracks(&mut state, &params.settings, &media_tx, &ctl_tx)
            .await
            .expect("stale original announcement is skipped, not a session failure");
        thread.join().expect("fake configure thread");
        let configs: Vec<VideoTrackConfig> = std::iter::from_fn(|| ctl_rx.try_recv().ok())
            .filter_map(|message| match message {
                ControlMessage::ConfigureVideoTrack(config) => Some(config),
                _ => None,
            })
            .collect();
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].codec, fallback.codec);
        assert_eq!(configs[0].chroma, fallback.chroma);
    }

    async fn assert_sync_tracks_rejection_prefixed(
        media_tx: std_mpsc::Sender<MediaCmd>,
        expected_detail: &str,
        session_id: u64,
    ) {
        let info = f05_info();
        let (params, _) = test_params(session_id, "Secret99");
        let mut state = test_state(
            &info,
            direct_ip(50),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.view_mode = f05_desktop_mode();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let failure = sync_tracks(&mut state, &params.settings, &media_tx, &ctl_tx)
            .await
            .expect_err("sync_tracks must reject when track configuration fails");
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.starts_with("host capture/encode failed: "),
            "rejection reason must carry the host failure prefix: {}",
            failure.reason
        );
        assert!(
            failure.reason.contains(expected_detail),
            "rejection reason must keep the concrete detail: {}",
            failure.reason
        );
        match ctl_rx.try_recv() {
            Ok(ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            }) => {
                assert_eq!(reason, failure.reason);
                assert!(reason.starts_with("host capture/encode failed: "));
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn f06_sync_tracks_closed_media_channel_rejection_has_host_failure_prefix() {
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        drop(media_rx);
        assert_sync_tracks_rejection_prefixed(
            media_tx,
            "media thread stopped while configuring video track 1 (display 0)",
            0xE10D1,
        )
        .await;
    }

    #[tokio::test]
    async fn f06_sync_tracks_configure_error_rejection_has_host_failure_prefix() {
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let thread = std::thread::spawn(move || {
            if let Ok(MediaCmd::Configure { reply, .. }) = media_rx.recv() {
                let _ = reply.send(Err("simulated encoder reconfigure failure".into()));
            }
        });
        assert_sync_tracks_rejection_prefixed(
            media_tx,
            "simulated encoder reconfigure failure",
            0xE10D2,
        )
        .await;
        thread.join().expect("fake media reply thread");
    }

    #[tokio::test]
    async fn f06_sync_tracks_dropped_configure_reply_rejection_has_host_failure_prefix() {
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let thread = std::thread::spawn(move || {
            if let Ok(MediaCmd::Configure { reply, .. }) = media_rx.recv() {
                drop(reply);
            }
        });
        assert_sync_tracks_rejection_prefixed(
            media_tx,
            "media thread stopped before replying for video track 1 (display 0)",
            0xE10D3,
        )
        .await;
        thread.join().expect("fake media drop thread");
    }

    #[tokio::test]
    async fn s04_closed_display_failures_are_dropped_from_all_track_summary() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.terminal_displays.insert(1);
            state.failing_displays.insert(0);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure(0).await;
        media.configure(1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 360);

        let control = next_control(&mut media).await;
        match control {
            ControlMessage::RemoveVideoTrack { track_id } => assert_eq!(track_id, 2),
            other => panic!("expected RemoveVideoTrack for terminal track, got {other:?}"),
        }
        // Drive the production selection path rather than injecting a Close command manually.
        // Leaving display 1 must close its already-failed backend track and discard its details.
        let (params, _) = test_params(0x5040_0004, "Secret99");
        let info = two_display_info();
        let mut control = test_state(
            &info,
            direct_ip(74),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        control.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        control.next_track_id = 3;
        control.streaming = true;
        control.media = Arc::clone(&media.media);
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut control, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("remaining selected display keeps streaming");
        assert!(!control.terminal_displays.contains(&1));
        assert!(!control.track_failures.contains_key(&1));
        assert!(
            state
                .lock()
                .close_calls
                .iter()
                .filter(|display| **display == 1)
                .count()
                >= 2,
            "terminal capture and selection cleanup must both close the backend track"
        );
        let control = next_control(&mut media).await;
        match control {
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } => {
                assert!(
                    reason.starts_with("host capture/encode failed: "),
                    "rejection must carry the host failure prefix: {reason}"
                );
                assert!(
                    reason.contains("track 1 (display 0): simulated capture failure on display 0"),
                    "active failing track must stay in the summary: {reason}"
                );
                assert!(
                    !reason.contains("track 2") && !reason.contains("display 1"),
                    "closed display failure must not leak into the summary: {reason}"
                );
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        ack_flush_barrier(&mut media).await;
    }
}
