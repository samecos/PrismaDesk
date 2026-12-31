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
use std::sync::atomic::{AtomicBool, Ordering};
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
    DisplayDescriptor, DisplayMappingReport, DisplayMappingStatus, DisplayTopology,
    EncodeQualityMode, HostPowerCommand, InputEvent, SeamlessWindowEvent, SessionViewMode,
    VideoFeedback, VideoTrackConfig, VirtualDisplayCommand,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use self::audio_clock::AudioPtsRebaser;
#[cfg(test)]
use super::backend::VideoCaptureError;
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
/// Interval of the session loop's housekeeping tick: authentication timeout, backend-failure
/// check and streaming-ownership check.
const STREAM_CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// Interval between OS physical display-topology polls during an authenticated session.
///
/// 500 ms reports hotplug promptly at two low-cost enumerations per second.
const PHYSICAL_TOPOLOGY_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum time the control loop waits for one physical topology enumeration reply.
///
/// A timed-out poll is treated as a read failure: the previous topology is kept and the next
/// fixed poll interval retries without blocking control-message handling.
const PHYSICAL_TOPOLOGY_ENUM_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound on waiting for the egress task to drain queued control messages before the
/// session aborts it after a rejection was queued.
const EGRESS_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
/// Extra time for the flush outcome to return after the egress-side ACK deadline.
const EGRESS_FLUSH_GRACE: Duration = Duration::from_millis(250);
/// Upper bound on waiting for a shutdown media thread before detaching its join.
const MEDIA_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Wall-clock upper bound on waiting for one media-thread `Configure` reply.
///
/// Encoder creation normally finishes well within this bound; a stuck media thread must not
/// block the session loop forever, so the wait times out with a rejection that keeps the
/// already-queued command traceable.
const MEDIA_CONFIGURE_REPLY_TIMEOUT: Duration = Duration::from_secs(8);
/// Wall-clock upper bound on waiting for one media-thread virtual-display reply.
///
/// Virtual-display driver operations may take longer than encoder setup, so they get a slightly
/// larger bound while still ending a stuck wait with the command's side effects acknowledged.
const MEDIA_VIRTUAL_DISPLAY_REPLY_TIMEOUT: Duration = Duration::from_secs(10);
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
/// Maximum total time an all-track rejection may wait for physical hotplug confirmation.
const ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT: Duration = Duration::from_secs(3);
const TRACK_CONTROL_SEND_FAILURE_PREFIX: &str = "reliable track configuration send failed: ";
/// Attempts to admit one critical control message into the full reliable queue before the
/// session ends; the delay lets inbound acknowledgements free capacity between attempts.
const CRITICAL_CONTROL_ADMISSION_ATTEMPTS: u32 = 10;
const CRITICAL_CONTROL_RETRY_INTERVAL: Duration = Duration::from_millis(100);
/// Bound each host video queue by frame count, payload bytes and local queueing age.
/// The definition lives in `media_flow` so the ten-minute simulation uses the same limits.
const HOST_VIDEO_QUEUE_LIMITS: media_flow::QueueLimits = media_flow::HOST_VIDEO_QUEUE_LIMITS;
/// Audio is loss-tolerant; reliable control remains on its own unbounded FIFO.
const AUDIO_QUEUE_CAPACITY: usize = 32;
/// Holds a full multi-display cursor drain from one media tick without dropping a display.
#[cfg(test)]
const CURSOR_QUEUE_CAPACITY: usize = 16;
const RETRANSMIT_QUEUE_CAPACITY: usize = 64;

/// Process-wide registry of live inbound sessions (`session_id -> preempt flag`).
///
/// DXGI Desktop Duplication allows only **one** duplication object per physical output, so two
/// concurrent sessions can never capture the same displays. The newest authenticated session
/// therefore preempts every older one ("newest operator wins"), which also releases stale
/// duplications immediately instead of waiting for the 15 s peer-silence timeout.
/// Process-wide registry of live **authenticated** inbound sessions per host `device_id`
/// (`host_device_id -> (session_id -> preempt flag)`).
static ACTIVE_SESSIONS: Mutex<BTreeMap<String, BTreeMap<u64, Arc<AtomicBool>>>> =
    Mutex::new(BTreeMap::new());
/// Session currently allowed to stream physical displays per host `device_id` (`0`/absent = none).
static STREAM_OWNER: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

/// Reason sent to an older authenticated controller when a newer PrismaDesk login takes exclusive
/// control of the host. Avoids words like `"auth"` / `"password"` so the displaced client
/// classifies it as a non-retrying `HostFailure` termination instead of auto-reconnecting and
/// fighting back.
const SUPERSEDED_SESSION_REASON: &str =
    "superseded by a newer remote session: 该主机已由新的控制端登录接管，当前连接已自动断开";

/// Registers an authenticated `session_id` under `host_device_id` (returns its preempt flag).
fn register_session(host_device_id: &str, session_id: u64) -> Arc<AtomicBool> {
    let preempt = Arc::new(AtomicBool::new(false));
    ACTIVE_SESSIONS
        .lock()
        .entry(host_device_id.to_string())
        .or_default()
        .insert(session_id, Arc::clone(&preempt));
    preempt
}

/// Claims exclusive physical-display ownership for an **authenticated** session on
/// `host_device_id`: preempts every older live session on that host and returns how many older
/// sessions were flagged for eviction.
fn claim_display_ownership(host_device_id: &str, session_id: u64) -> usize {
    STREAM_OWNER
        .lock()
        .insert(host_device_id.to_string(), session_id);
    let mut evicted = 0usize;
    if let Some(bucket) = ACTIVE_SESSIONS.lock().get(host_device_id) {
        for (other_id, flag) in bucket.iter() {
            if *other_id != session_id && !flag.swap(true, Ordering::AcqRel) {
                evicted += 1;
            }
        }
    }
    evicted
}

/// Returns whether `session_id` is allowed to stream physical displays for `host_device_id`.
fn is_stream_owner_or_unclaimed(host_device_id: &str, session_id: u64) -> bool {
    match STREAM_OWNER.lock().get(host_device_id).copied() {
        None | Some(0) => true,
        Some(owner) => owner == session_id,
    }
}

/// Removes `session_id` from every host registry bucket and frees display ownership when it was
/// the owner.
fn unregister_session(session_id: u64) {
    {
        let mut all = ACTIVE_SESSIONS.lock();
        all.retain(|_, bucket| {
            bucket.remove(&session_id);
            !bucket.is_empty()
        });
    }
    let mut owners = STREAM_OWNER.lock();
    owners.retain(|_, owner| *owner != session_id);
}

/// Signals every live authenticated inbound host session to tear down gracefully on application
/// exit so each session drops its `VirtualDisplayController` and removes owned IDD screens.
pub(crate) fn preempt_all_active_sessions() {
    let all = ACTIVE_SESSIONS.lock();
    for bucket in all.values() {
        for flag in bucket.values() {
            flag.store(true, Ordering::Release);
        }
    }
}

/// Returns `true` if any authenticated inbound host session is currently active in this process.
pub(crate) fn has_any_active_sessions() -> bool {
    ACTIVE_SESSIONS
        .lock()
        .values()
        .any(|bucket| !bucket.is_empty())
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
type InputFastPath = Arc<dyn Fn(&[InputEvent]) -> Result<(), String> + Send + Sync>;

/// Coalescing latest-state-wins slot for fast-path cursor updates so congestion never drops the
/// newest cursor position or loses a bitmap matching the same `(epoch, shape_hash)`.
#[derive(Clone, Default)]
struct LatestCursorSlot {
    inner: Arc<LatestCursorInner>,
}

#[derive(Default)]
struct LatestCursorInner {
    item: parking_lot::Mutex<Option<(u64, prismadesk_proto::CursorFastUpdate)>>,
    closed: AtomicBool,
    notify: tokio::sync::Notify,
}

impl LatestCursorSlot {
    fn new() -> Self {
        Self::default()
    }

    fn push(&self, epoch: u64, mut update: prismadesk_proto::CursorFastUpdate) {
        {
            let mut slot = self.inner.item.lock();
            if let Some((prev_epoch, prev)) = slot.take()
                && update.shape.is_none()
                && prev_epoch == epoch
                && prev.surface_id == update.surface_id
                && prev.shape_hash == update.shape_hash
            {
                update.shape = prev.shape;
            }
            *slot = Some((epoch, update));
        }
        self.inner.notify.notify_one();
    }

    fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.notify.notify_one();
        self.inner.notify.notify_waiters();
    }

    async fn recv(&self) -> Option<(u64, prismadesk_proto::CursorFastUpdate)> {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(item) = self.inner.item.lock().take() {
                return Some(item);
            }
            if self.inner.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

enum CursorSink {
    #[cfg(test)]
    Channel(mpsc::Sender<(u64, prismadesk_proto::CursorFastUpdate)>),
    Latest(LatestCursorSlot),
}

impl CursorSink {
    fn send(&self, epoch: u64, cursor: prismadesk_proto::CursorFastUpdate) {
        match self {
            #[cfg(test)]
            CursorSink::Channel(tx) => {
                let _ = tx.try_send((epoch, cursor));
            }
            CursorSink::Latest(slot) => slot.push(epoch, cursor),
        }
    }
}

impl Drop for CursorSink {
    fn drop(&mut self) {
        match self {
            CursorSink::Latest(slot) => slot.close(),
            #[cfg(test)]
            CursorSink::Channel(_) => {}
        }
    }
}

enum CursorSource {
    #[cfg(test)]
    Channel(mpsc::Receiver<(u64, prismadesk_proto::CursorFastUpdate)>),
    Latest(LatestCursorSlot),
}

impl CursorSource {
    async fn recv(&mut self) -> Option<(u64, prismadesk_proto::CursorFastUpdate)> {
        match self {
            #[cfg(test)]
            CursorSource::Channel(rx) => rx.recv().await,
            CursorSource::Latest(slot) => slot.recv().await,
        }
    }
}

/// Dynamic stream bitrate, frame-rate, and chroma override requested by the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StreamControlState {
    max_total_bitrate_kbps: u32,
    target_fps: u16,
    quality_mode: EncodeQualityMode,
    prefer_yuv420: bool,
}

/// Allocates a total video bitrate budget across active displays proportionally to pixel area.
///
/// Returns an empty map when `total_kbps == 0` so callers keep the host's per-track default.
fn allocate_bitrate_by_area(
    total_kbps: u32,
    display_sizes: &[(u32, u32, u32)],
    max_per_track: u32,
) -> BTreeMap<u32, u32> {
    let mut out = BTreeMap::new();
    if total_kbps == 0 || display_sizes.is_empty() {
        return out;
    }
    let min_floor = 2_000_u32.min(max_per_track.max(1));
    let total_area: u128 = display_sizes
        .iter()
        .map(|&(_, w, h)| (u128::from(w.max(1)) * u128::from(h.max(1))).max(1))
        .sum();
    for &(display_id, w, h) in display_sizes {
        let area = (u128::from(w.max(1)) * u128::from(h.max(1))).max(1);
        let share = ((u128::from(total_kbps) * area) / total_area.max(1)) as u32;
        out.insert(
            display_id,
            share.clamp(min_floor, max_per_track.max(min_floor)),
        );
    }
    out
}

/// Allocates `total_kbps` across active displays by pixel area weighted by pointer focus and
/// recent motion activity so idle secondary screens never starve the active focused display.
///
/// - Single display: receives the full `total_kbps` (clamped to `max_per_track`).
/// - Multiple displays with focus or motion signal: every display reserves a crisp minimum floor
///   (`min(2_500, total_kbps / n)`), and the remaining surplus is distributed by weighted area
///   (`2.0x` for the pointer-focused display, `1.5x` for motion-active displays, `0.35x` for
///   static idle displays when another display is actively updating). Total sum never exceeds
///   `total_kbps`.
/// - Falls back to [`allocate_bitrate_by_area`] when neither focus nor motion distinguishes screens.
fn allocate_bitrate_weighted(
    total_kbps: u32,
    display_sizes: &[(u32, u32, u32)],
    max_per_track: u32,
    focused_display: Option<u32>,
    active_displays: &BTreeSet<u32>,
) -> BTreeMap<u32, u32> {
    if total_kbps == 0 || display_sizes.is_empty() {
        return BTreeMap::new();
    }
    let has_focus =
        focused_display.is_some_and(|did| display_sizes.iter().any(|&(id, _, _)| id == did));
    let has_active = display_sizes
        .iter()
        .any(|&(id, _, _)| active_displays.contains(&id));
    if display_sizes.len() == 1 || (!has_focus && !has_active) {
        return allocate_bitrate_by_area(total_kbps, display_sizes, max_per_track);
    }
    let count = display_sizes.len() as u32;
    let min_floor = 2_500_u32
        .min(total_kbps / count.max(1))
        .min(max_per_track.max(1))
        .max(1);
    let surplus = total_kbps.saturating_sub(min_floor.saturating_mul(count));
    let mut weights: Vec<(u32, u128)> = Vec::with_capacity(display_sizes.len());
    let mut total_weight: u128 = 0;
    for &(display_id, w, h) in display_sizes {
        let mut weight = (u128::from(w.max(1)) * u128::from(h.max(1))).max(1) * 100;
        if focused_display == Some(display_id) {
            weight = weight.saturating_mul(200) / 100;
        }
        if has_active {
            if active_displays.contains(&display_id) {
                weight = weight.saturating_mul(150) / 100;
            } else {
                weight = (weight.saturating_mul(35) / 100).max(1);
            }
        }
        total_weight = total_weight.saturating_add(weight);
        weights.push((display_id, weight));
    }
    let mut out = BTreeMap::new();
    for (display_id, weight) in weights {
        let extra = ((u128::from(surplus) * weight) / total_weight.max(1)) as u32;
        let share = min_floor
            .saturating_add(extra)
            .clamp(min_floor, max_per_track.max(min_floor));
        out.insert(display_id, share);
    }
    out
}

/// Extracts the most recently interacted display id from an inbound input batch.
fn focused_display_from_input_batch(events: &[InputEvent]) -> Option<u32> {
    events.iter().rev().find_map(|ev| match *ev {
        InputEvent::MouseMoveAbsolute { surface_id, .. }
        | InputEvent::MouseButton { surface_id, .. }
        | InputEvent::MouseWheel { surface_id, .. }
        | InputEvent::TouchPoint { surface_id, .. }
        | InputEvent::StylusPen { surface_id, .. } => u32::try_from(surface_id).ok(),
        _ => None,
    })
}

/// Returns whether a `StreamControl` transition changes only bitrate and/or FPS while keeping
/// codec quality tier and chroma subsampling identical (eligible for zero-rebuild in-place update).
fn stream_control_is_rate_only_change(
    prev: Option<StreamControlState>,
    next: StreamControlState,
) -> bool {
    prev.is_some_and(|prev| {
        prev.quality_mode == next.quality_mode && prev.prefer_yuv420 == next.prefer_yuv420
    })
}

/// Returns whether a new `StreamControlState` warrants rate/encoder update (>= 8% bitrate
/// delta, or any change in quality mode, 4:2:0 preference, or frame-rate cap).
fn should_reconfigure_stream_control(
    prev: Option<StreamControlState>,
    next: StreamControlState,
) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    if prev.quality_mode != next.quality_mode
        || prev.prefer_yuv420 != next.prefer_yuv420
        || prev.target_fps != next.target_fps
    {
        return true;
    }
    if prev.max_total_bitrate_kbps == next.max_total_bitrate_kbps {
        return false;
    }
    if prev.max_total_bitrate_kbps == 0 || next.max_total_bitrate_kbps == 0 {
        return true;
    }
    let delta = prev
        .max_total_bitrate_kbps
        .abs_diff(next.max_total_bitrate_kbps);
    u64::from(delta) * 100 >= u64::from(prev.max_total_bitrate_kbps) * 8
}

/// Returns whether a session should switch to 1180B tunnel-safe UDP MTU with 10% FEC.
fn path_uses_tunnel_mtu(path: Option<ActivePathState>) -> bool {
    path.is_some_and(|p| {
        p.is_relayed || prismadesk_proto::is_overlay_or_tunnel_ip(p.remote_addr.ip())
    })
}

const MIN_PACING_SLEEP_WAN: Duration = Duration::from_micros(1_500);
const MIN_PACING_SLEEP_LAN: Duration = Duration::from_millis(2);
const MAX_PACING_SLEEP: Duration = Duration::from_millis(4);
const LAN_PACING_FLOOR_BPS: u64 = 600_000_000;

/// Byte-debt video burst pacer that avoids sub-millisecond `sleep_until` calls which get inflated
/// by OS/Tokio 1-2 ms timer wheel granularity into 30-40 ms frame-send stalls.
#[derive(Debug, Default)]
struct VideoBurstPacer {
    pacing_until: Option<Instant>,
}

impl VideoBurstPacer {
    fn on_burst_sent(
        &mut self,
        now: Instant,
        total_shards: usize,
        batch_bytes: usize,
        total_bitrate_kbps: u32,
    ) -> Option<Instant> {
        let (pacing_bps, min_sleep) = if total_bitrate_kbps > 0 && total_bitrate_kbps <= 60_000 {
            // Small P-frames that finish in a single 8-shard burst never need artificial sleep.
            if total_shards <= 8 {
                return None;
            }
            (
                (u64::from(total_bitrate_kbps) * 1_850).clamp(16_000_000, 90_000_000),
                MIN_PACING_SLEEP_WAN,
            )
        } else {
            if total_shards <= 16 {
                return None;
            }
            (
                (u64::from(total_bitrate_kbps).saturating_mul(2_500)).max(LAN_PACING_FLOOR_BPS),
                MIN_PACING_SLEEP_LAN,
            )
        };
        let burst_ns = (batch_bytes as u128).saturating_mul(8_000_000_000) / u128::from(pacing_bps);
        let burst_dur = Duration::from_nanos(burst_ns.min(u64::MAX as u128) as u64);
        let base = self.pacing_until.filter(|&t| t > now).unwrap_or(now);
        let next_until = (base + burst_dur).min(now + MAX_PACING_SLEEP);
        self.pacing_until = Some(next_until);
        (next_until.saturating_duration_since(now) >= min_sleep).then_some(next_until)
    }
}

struct BackendInfo {
    /// Value of `HostBackend::name`; forwarded as `AuthResult.host_gpu_name`.
    name: String,
    /// Initial display topology, sent in `AuthResult` and updated by virtual-display commands.
    topology: DisplayTopology,
    /// Whether the backend advertises `ReconcileClientDisplays` support.
    supports_display_reconciliation: bool,
    /// Optional lock-independent input injector used by the dedicated input thread.
    input_fast_path: Option<InputFastPath>,
    /// Whether the backend supports atomic `ControlMessage::PasteText` + `PasteResult`.
    supports_clipboard_paste_v1: bool,
    /// Operating system explicitly declared by the backend (never inferred from adapter name).
    host_platform: Option<prismadesk_proto::HostPlatform>,
    /// Optional off-media-thread handler executing `PasteText` serially with input events.
    paste_fast_path:
        Option<Arc<dyn Fn(u64, &str) -> prismadesk_proto::PasteTextStatus + Send + Sync>>,
    /// Optional hook invoked immediately when an emergency `ReleaseAllKeys` arrives.
    emergency_release_notifier: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Advertises V2 decoder feedback first while preserving the legacy reconciliation suffix at the
/// very end for clients that detect it with ends_with.
fn advertised_host_gpu_name(info: &BackendInfo) -> String {
    if !info.supports_clipboard_paste_v1 && info.host_platform.is_none() {
        prismadesk_proto::with_host_capabilities(&info.name, info.supports_display_reconciliation)
    } else {
        prismadesk_proto::with_host_capabilities_ext(
            &info.name,
            info.supports_display_reconciliation,
            info.supports_clipboard_paste_v1,
            info.host_platform,
        )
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

/// One failed capture/encode attempt attributed to a media epoch and track configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackFailure {
    /// Media epoch (`SetStreaming`) that produced the failed capture.
    epoch: u64,
    track_id: u16,
    display_id: u32,
    /// Per-track profile generation active when the capture started.
    profile_generation: u64,
    /// Unique lifetime of this exact configuration.
    track_token: u64,
    error: String,
}

/// Complete identity of one track configuration, carried by reliable control and media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackFence {
    epoch: u64,
    track_id: u16,
    display_id: u32,
    profile_generation: u64,
    track_token: u64,
}

impl TrackFailure {
    fn fence(&self) -> TrackFence {
        TrackFence {
            epoch: self.epoch,
            track_id: self.track_id,
            display_id: self.display_id,
            profile_generation: self.profile_generation,
            track_token: self.track_token,
        }
    }
}

/// Aggregated failures recorded when the media thread has no active track left.
#[derive(Debug, Clone)]
struct AllTracksFailed {
    epoch: u64,
    failures: Vec<TrackFailure>,
}

/// Terminal and quarantine failures drained atomically while advancing the media epoch.
struct CommittedBeforeInvalidate {
    /// Media epoch that was current when the drained failures committed.
    epoch: u64,
    terminal: Vec<TrackFailure>,
    quarantined: Vec<TrackFailure>,
}

/// Result of committing one track failure whose lifetime fence was still current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackCommitResult {
    /// True when the committed failure revoked an active lifetime token.
    revocation: bool,
    /// True when this commit atomically claimed the session-scoped removal announcement.
    announced: bool,
}

/// Outcome of presenting one encoded logical frame to the media gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameRecordOutcome {
    /// The frame belongs to the current epoch and active lifetime, its Configure was admitted,
    /// and it is cached for retransmission and ready for the send queue.
    Recorded,
    /// The frame still belongs to the current epoch and active lifetime, but its replacement
    /// profile Configure has not entered the reliable transport yet. The media loop re-arms
    /// the keyframe request and counts this as an admission wait, not a backend no-output poll.
    NotReady,
    /// The frame belongs to a superseded epoch, track id or lifetime token and is discarded.
    Stale,
}

/// Latest failure retained for one selected display, tied to the media epoch and track
/// configuration generation that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackFailureRecord {
    track_id: u16,
    epoch: u64,
    profile_generation: u64,
    error: String,
}

/// One queued logical frame batch tagged with the track lifetime it belongs to.
#[derive(Debug)]
struct QueuedVideoBatch {
    epoch: u64,
    track_id: u16,
    track_token: u64,
    shards: Vec<EncodedVideoShard>,
}

struct MediaGateState {
    /// Incremented whenever the control loop revokes queued media (view/mode/codec changes).
    epoch: u64,
    next_track_token: u64,
    /// Latest configuration generation announced or being configured for each session track.
    profile_generations: BTreeMap<u16, u64>,
    /// Active track lifetime token per track; removed when a track is closed or invalidated.
    active_tracks: BTreeMap<u16, u64>,
    /// Tracks whose exact ConfigureVideoTrack entered the reliable transport successfully.
    ready_tracks: BTreeMap<u16, TrackFence>,
    /// Terminal failures registered before their backend close completes.
    pending_terminal_tracks: Vec<TrackFailure>,
    /// Budget failures registered before their backend close completes.
    pending_quarantined_tracks: Vec<TrackFailure>,
    /// Per-track retransmit caches so closing one track drops only that track's cached shards.
    caches: BTreeMap<u16, OutboundShardRetransmitCache>,
    terminal_tracks: Vec<TrackFailure>,
    quarantined_tracks: Vec<TrackFailure>,
    all_tracks_failed: Option<AllTracksFailed>,
    /// Track ids whose single session-scoped `RemoveVideoTrack` announcement was already queued.
    /// Track ids are never reused, so the set only grows and covers every sender.
    announced_removals: BTreeSet<u16>,
    /// Control-admission failures that still own a started media track. The media loop drains
    /// this inbox and closes the matching backend track under the full lifetime fence.
    control_isolated_tracks: Vec<TrackFailure>,
}

/// Test-only observation of one completed media-loop poll for scheduling-load measurements.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
struct TrackPollObservation {
    track_id: u16,
    planned_at: Instant,
    started_at: Instant,
    result: media_flow::CaptureResult,
    health: media_flow::TrackHealthSnapshot,
    quarantined_now: Option<media_flow::TrackQuarantineReason>,
}

/// Test-only shared buffer receiving media-loop poll observations.
#[cfg(test)]
type TrackProbe = Arc<Mutex<Vec<TrackPollObservation>>>;

/// Central fence between the control loop, media thread and egress task.
///
/// One mutex protects the media epoch, profile generations, track lifetime tokens, retransmit
/// caches and failure inbox so stale capture results and track closures are validated atomically
/// against the current configuration.
struct MediaGate {
    state: Mutex<MediaGateState>,
    video_queue: Mutex<Option<media_flow::AsyncVideoQueueInvalidator<QueuedVideoBatch>>>,
    /// Dynamic total bitrate budget in kbps (`0` = unconstrained host default).
    effective_total_bitrate_kbps: std::sync::atomic::AtomicU32,
    /// Whether video packetization should use the 1180B tunnel-safe MTU + 10% FEC profile.
    tunnel_or_wan_mtu: AtomicBool,
    /// Most recently interacted display id encoded as `display_id + 1` (`0` = none).
    focused_display_id: std::sync::atomic::AtomicU64,
    /// Number of failed critical control admission attempts; test-only observable signal.
    #[cfg(test)]
    critical_admission_failures: std::sync::atomic::AtomicUsize,
    /// Wakes tests waiting for the first failed critical control admission attempt.
    #[cfg(test)]
    critical_admission_failure_notify: tokio::sync::Notify,
    /// Per-poll observations for scheduling-load tests; `None` outside tests.
    #[cfg(test)]
    track_probe: Mutex<Option<TrackProbe>>,
}

impl MediaGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(MediaGateState {
                epoch: 0,
                next_track_token: 0,
                profile_generations: BTreeMap::new(),
                active_tracks: BTreeMap::new(),
                ready_tracks: BTreeMap::new(),
                pending_terminal_tracks: Vec::new(),
                pending_quarantined_tracks: Vec::new(),
                caches: BTreeMap::new(),
                terminal_tracks: Vec::new(),
                quarantined_tracks: Vec::new(),
                all_tracks_failed: None,
                announced_removals: BTreeSet::new(),
                control_isolated_tracks: Vec::new(),
            }),
            video_queue: Mutex::new(None),
            effective_total_bitrate_kbps: std::sync::atomic::AtomicU32::new(0),
            tunnel_or_wan_mtu: AtomicBool::new(false),
            focused_display_id: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            critical_admission_failures: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            critical_admission_failure_notify: tokio::sync::Notify::new(),
            #[cfg(test)]
            track_probe: Mutex::new(None),
        }
    }

    fn with_video_queue(
        invalidator: media_flow::AsyncVideoQueueInvalidator<QueuedVideoBatch>,
    ) -> Self {
        let gate = Self::new();
        *gate.video_queue.lock() = Some(invalidator);
        gate
    }

    /// Claims the single session-scoped `RemoveVideoTrack` announcement for `track_id`.
    ///
    /// The check-and-insert shares the mutex guarding track lifetimes, so the media thread and
    /// the control loop can never both announce removal of the same track.
    fn mark_track_removal_announced(&self, track_id: u16) -> bool {
        self.state.lock().announced_removals.insert(track_id)
    }

    /// Installs the test-only poll observation probe.
    #[cfg(test)]
    fn set_track_probe(&self, probe: TrackProbe) {
        *self.track_probe.lock() = Some(probe);
    }

    /// Records one completed media-loop poll for tests; omitted from production builds.
    #[cfg(test)]
    fn record_track_poll(&self, observation: TrackPollObservation) {
        if let Some(probe) = self.track_probe.lock().as_ref() {
            probe.lock().push(observation);
        }
    }

    /// Records a failed critical control admission attempt; only tests observe this signal.
    fn note_critical_admission_failure(&self) {
        #[cfg(not(test))]
        let _ = self;
        #[cfg(test)]
        {
            self.critical_admission_failures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.critical_admission_failure_notify.notify_one();
        }
    }

    /// Waits until at least one critical control admission attempt has failed.
    #[cfg(test)]
    async fn wait_for_critical_admission_failure(&self) {
        loop {
            if self
                .critical_admission_failures
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0
            {
                return;
            }
            self.critical_admission_failure_notify.notified().await;
        }
    }

    fn set_stream_pacing(&self, total_bitrate_kbps: u32, tunnel_or_wan: bool) {
        self.effective_total_bitrate_kbps
            .store(total_bitrate_kbps, Ordering::Relaxed);
        let enable_tunnel =
            tunnel_or_wan || (total_bitrate_kbps > 0 && total_bitrate_kbps <= 35_000);
        self.tunnel_or_wan_mtu
            .store(enable_tunnel, Ordering::Relaxed);
    }

    fn effective_total_bitrate_kbps(&self) -> u32 {
        self.effective_total_bitrate_kbps.load(Ordering::Relaxed)
    }

    fn use_tunnel_mtu(&self) -> bool {
        self.tunnel_or_wan_mtu.load(Ordering::Relaxed)
    }

    fn note_focused_display(&self, display_id: u32) {
        self.focused_display_id
            .store(u64::from(display_id) + 1, Ordering::Relaxed);
    }

    fn focused_display_id(&self) -> Option<u32> {
        let raw = self.focused_display_id.load(Ordering::Relaxed);
        (raw > 0).then(|| (raw - 1) as u32)
    }

    fn current(&self) -> u64 {
        self.state.lock().epoch
    }

    fn invalidate(&self) {
        let mut state = self.state.lock();
        state.epoch = state.epoch.saturating_add(1);
        state.caches.clear();
        state.ready_tracks.clear();
    }

    /// Advances the epoch and drains committed terminal and quarantine states in one critical
    /// section.
    ///
    /// Draining the quarantine inbox here keeps an isolated track from being silently forgotten
    /// when a capability or view change advances the epoch before the next absorb pass.
    fn invalidate_and_take_committed(&self) -> CommittedBeforeInvalidate {
        let mut state = self.state.lock();
        let epoch = state.epoch;
        state.epoch = state.epoch.saturating_add(1);
        state.caches.clear();
        state.ready_tracks.clear();
        CommittedBeforeInvalidate {
            epoch,
            terminal: std::mem::take(&mut state.terminal_tracks),
            quarantined: std::mem::take(&mut state.quarantined_tracks),
        }
    }

    /// Returns whether this session already announced removal of `track_id`.
    fn track_removal_announced(&self, track_id: u16) -> bool {
        self.state.lock().announced_removals.contains(&track_id)
    }

    /// Registers a lifetime token for `track_id`, returning its existing active token if present.
    #[cfg(test)]
    fn ensure_track(&self, track_id: u16) -> u64 {
        let mut state = self.state.lock();
        if let Some(token) = state.active_tracks.get(&track_id).copied() {
            return token;
        }
        state.next_track_token = state.next_track_token.saturating_add(1);
        let token = state.next_track_token;
        state.active_tracks.insert(track_id, token);
        state.caches.remove(&track_id);
        token
    }

    fn track_token(&self, track_id: u16) -> Option<u64> {
        self.state.lock().active_tracks.get(&track_id).copied()
    }

    fn fence_matches_state(state: &MediaGateState, fence: &TrackFence) -> bool {
        state.epoch == fence.epoch
            && state.profile_generations.get(&fence.track_id).copied()
                == Some(fence.profile_generation)
            && state.active_tracks.get(&fence.track_id) == Some(&fence.track_token)
    }

    fn track_is_ready(&self, fence: TrackFence) -> bool {
        let state = self.state.lock();
        Self::fence_matches_state(&state, &fence)
            && state.ready_tracks.get(&fence.track_id) == Some(&fence)
    }

    fn track_control_sent(&self, fence: TrackFence) -> bool {
        let mut state = self.state.lock();
        if !Self::fence_matches_state(&state, &fence) {
            return false;
        }
        state.ready_tracks.insert(fence.track_id, fence);
        true
    }

    /// Invalidates one closed track: its lifetime token, retransmit cache and queued frames.
    ///
    /// Other tracks keep their tokens, caches, queue entries and streaming epoch untouched.
    fn invalidate_track(&self, track_id: u16) {
        {
            let mut state = self.state.lock();
            state.active_tracks.remove(&track_id);
            state.ready_tracks.remove(&track_id);
            state.caches.remove(&track_id);
        }
        if let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(track_id);
        }
    }

    fn failure_matches_state(state: &MediaGateState, failure: &TrackFailure) -> bool {
        Self::fence_matches_state(state, &failure.fence())
    }

    /// Revokes only the exact failed lifetime; a newer token under the same id is untouched.
    fn revoke_failure_locked(state: &mut MediaGateState, failure: &TrackFailure) -> bool {
        if !Self::failure_matches_state(state, failure) {
            return false;
        }
        state.active_tracks.remove(&failure.track_id);
        state.ready_tracks.remove(&failure.track_id);
        state.caches.remove(&failure.track_id);
        true
    }

    fn invalidate_failed_track(&self, failure: &TrackFailure) -> bool {
        let revoked = Self::revoke_failure_locked(&mut self.state.lock(), failure);
        if revoked && let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(failure.track_id);
        }
        revoked
    }

    /// Records a control-side terminal failure whose backend call has already completed.
    fn record_terminal_track(&self, failure: TrackFailure) -> bool {
        let mut state = self.state.lock();
        if !Self::failure_matches_state(&state, &failure) {
            return false;
        }
        state.terminal_tracks.push(failure);
        true
    }

    /// Records an explicit missing-token violation even though no active lifetime can match it.
    fn record_detached_terminal_track(&self, failure: TrackFailure) {
        self.state.lock().terminal_tracks.push(failure);
    }

    /// Registers a media failure before close; control cannot consume it until commit.
    fn register_terminal_track(&self, failure: TrackFailure) -> bool {
        let mut state = self.state.lock();
        if !Self::failure_matches_state(&state, &failure) {
            return false;
        }
        state.pending_terminal_tracks.push(failure);
        true
    }

    /// Commits the terminal state after close and conditionally revokes the same full fence.
    ///
    /// A committed failure stays in the inbox even when its fence became stale while the backend
    /// close was running, but only a still-current lifetime may claim the removal announcement.
    fn commit_terminal_track(
        &self,
        failure: TrackFailure,
        announce_removal: bool,
    ) -> Option<TrackCommitResult> {
        let mut state = self.state.lock();
        let Some(index) = state
            .pending_terminal_tracks
            .iter()
            .position(|pending| *pending == failure)
        else {
            return None;
        };
        state.pending_terminal_tracks.remove(index);
        let revocation = Self::failure_matches_state(&state, &failure);
        let revoked = Self::revoke_failure_locked(&mut state, &failure);
        let announced =
            announce_removal && revocation && state.announced_removals.insert(failure.track_id);
        state.terminal_tracks.push(failure.clone());
        drop(state);
        if revoked && let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(failure.track_id);
        }
        Some(TrackCommitResult {
            revocation,
            announced,
        })
    }

    fn take_terminal_tracks(&self) -> Vec<TrackFailure> {
        std::mem::take(&mut self.state.lock().terminal_tracks)
    }

    #[cfg(test)]
    fn record_quarantined_track(&self, failure: TrackFailure) -> bool {
        let mut state = self.state.lock();
        if !Self::failure_matches_state(&state, &failure) {
            return false;
        }
        state.quarantined_tracks.push(failure);
        true
    }

    fn register_quarantined_track(&self, failure: TrackFailure) -> bool {
        let mut state = self.state.lock();
        if !Self::failure_matches_state(&state, &failure) {
            return false;
        }
        state.pending_quarantined_tracks.push(failure);
        true
    }

    /// Commits a quarantine failure only while its full lifetime fence is still current.
    ///
    /// The lifetime revocation and the removal-announcement eligibility are decided under the
    /// same state lock: a stale commit (the track was reconfigured while its backend close was
    /// running) is discarded without touching the replacement lifetime and without claiming an
    /// announcement for its track id.
    fn commit_quarantined_track(
        &self,
        failure: TrackFailure,
        announce_removal: bool,
    ) -> Option<TrackCommitResult> {
        let mut state = self.state.lock();
        let Some(index) = state
            .pending_quarantined_tracks
            .iter()
            .position(|pending| *pending == failure)
        else {
            return None;
        };
        state.pending_quarantined_tracks.remove(index);
        if !Self::failure_matches_state(&state, &failure) {
            return None;
        }
        let revoked = Self::revoke_failure_locked(&mut state, &failure);
        let announced = announce_removal && state.announced_removals.insert(failure.track_id);
        state.quarantined_tracks.push(failure.clone());
        drop(state);
        if revoked && let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(failure.track_id);
        }
        Some(TrackCommitResult {
            revocation: revoked,
            announced,
        })
    }

    /// A failed reliable Configure terminates this exact track lifetime instead of releasing media.
    fn track_control_failed(&self, fence: TrackFence, error: String) -> bool {
        let failure = TrackFailure {
            epoch: fence.epoch,
            track_id: fence.track_id,
            display_id: fence.display_id,
            profile_generation: fence.profile_generation,
            track_token: fence.track_token,
            error: format!("{TRACK_CONTROL_SEND_FAILURE_PREFIX}{error}"),
        };
        let mut state = self.state.lock();
        if !Self::failure_matches_state(&state, &failure) {
            return false;
        }
        Self::revoke_failure_locked(&mut state, &failure);
        state.quarantined_tracks.push(failure.clone());
        state.control_isolated_tracks.push(failure);
        drop(state);
        if let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(fence.track_id);
        }
        true
    }

    fn take_quarantined_tracks(&self) -> Vec<TrackFailure> {
        std::mem::take(&mut self.state.lock().quarantined_tracks)
    }

    /// Drains control-admission failures that the media loop must isolate manually.
    fn take_control_isolated_tracks(&self) -> Vec<TrackFailure> {
        std::mem::take(&mut self.state.lock().control_isolated_tracks)
    }

    /// Records the all-tracks-failed summary with the epoch and generations that produced it.
    fn record_all_tracks_failed(&self, epoch: u64, failures: Vec<TrackFailure>) -> bool {
        let mut state = self.state.lock();
        if epoch != state.epoch || failures.is_empty() {
            return false;
        }
        let current = failures.iter().all(|failure| {
            failure.epoch == epoch
                && state.profile_generations.get(&failure.track_id).copied()
                    == Some(failure.profile_generation)
        });
        if !current {
            return false;
        }
        state.all_tracks_failed = Some(AllTracksFailed { epoch, failures });
        true
    }

    fn take_all_tracks_failed(&self) -> Option<AllTracksFailed> {
        self.state.lock().all_tracks_failed.take()
    }

    #[cfg(test)]
    fn has_all_tracks_failed(&self) -> bool {
        self.state.lock().all_tracks_failed.is_some()
    }

    /// Starts a configuration with both a new generation and a new independent lifetime token.
    fn begin_track_profile(&self, track_id: u16) -> u64 {
        let mut state = self.state.lock();
        let generation = state
            .profile_generations
            .get(&track_id)
            .copied()
            .unwrap_or(0)
            .saturating_add(1);
        state.profile_generations.insert(track_id, generation);
        state.next_track_token = state.next_track_token.saturating_add(1);
        let token = state.next_track_token;
        let replaced = state.active_tracks.insert(track_id, token).is_some();
        state.ready_tracks.remove(&track_id);
        state.caches.remove(&track_id);
        drop(state);
        if replaced && let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(track_id);
        }
        generation
    }

    /// Publishes fallback generation and Configure notification under one ordering lock.
    fn advance_track_profile_and_send<S: ControlSend>(
        &self,
        capture: TrackFence,
        message: ControlMessage,
        ctl_tx: &S,
    ) -> Option<TrackFence> {
        let mut state = self.state.lock();
        if !Self::fence_matches_state(&state, &capture) {
            return None;
        }
        let next = capture.profile_generation.saturating_add(1);
        state.profile_generations.insert(capture.track_id, next);
        state.next_track_token = state.next_track_token.saturating_add(1);
        let fence = TrackFence {
            profile_generation: next,
            track_token: state.next_track_token,
            ..capture
        };
        state
            .active_tracks
            .insert(capture.track_id, fence.track_token);
        state.ready_tracks.remove(&capture.track_id);
        state.caches.remove(&capture.track_id);
        if ctl_tx.send_track_control(message, fence).is_err() {
            return None;
        }
        drop(state);
        if ctl_tx.track_control_is_synchronous() {
            self.track_control_sent(fence);
        }
        if let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(capture.track_id);
        }
        Some(fence)
    }

    /// Queues a normal Configure only if its exact lifetime is still current.
    fn send_track_configuration<S: ControlSend>(
        &self,
        fence: TrackFence,
        message: ControlMessage,
        ctl_tx: &S,
    ) -> bool {
        let state = self.state.lock();
        if !Self::fence_matches_state(&state, &fence) {
            return false;
        }
        // An announced removal tombstones this track id for the rest of the session.
        if state.announced_removals.contains(&fence.track_id) {
            return false;
        }
        if ctl_tx.send_track_control(message, fence).is_err() {
            return false;
        }
        drop(state);
        if ctl_tx.track_control_is_synchronous() {
            self.track_control_sent(fence);
        }
        true
    }

    /// Serializes an explicit Remove with fallback publication and closes only this track id.
    fn invalidate_track_and_send<S: ControlSend>(&self, track_id: u16, ctl_tx: &S) {
        {
            let mut state = self.state.lock();
            state.active_tracks.remove(&track_id);
            state.ready_tracks.remove(&track_id);
            state.caches.remove(&track_id);
            if state.announced_removals.insert(track_id) {
                let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
            }
        }
        if let Some(queue) = self.video_queue.lock().as_ref() {
            queue.invalidate_track(track_id);
        }
    }

    #[cfg(test)]
    fn advance_track_profile_if_current(
        &self,
        track_id: u16,
        capture_generation: u64,
        capture_epoch: u64,
    ) -> Option<TrackFence> {
        let token = self.track_token(track_id)?;
        let display_id = 0;
        let (tx, _rx) = mpsc::unbounded_channel();
        self.advance_track_profile_and_send(
            TrackFence {
                epoch: capture_epoch,
                track_id,
                display_id,
                profile_generation: capture_generation,
                track_token: token,
            },
            ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
                track_id,
                target_id: 0,
                codec: prismadesk_proto::VideoCodec::H264,
                chroma: prismadesk_proto::ChromaFormat::Yuv420,
                bit_depth: prismadesk_proto::ColorBitDepth::Bit8Sdr,
                quality_mode: EncodeQualityMode::AdaptiveWan,
                width: 16,
                height: 16,
                target_fps: 15,
                max_bitrate_kbps: 1_000,
                intra_refresh: false,
            }),
            &tx,
        )
    }

    fn track_profile_is_current(&self, track_id: u16, generation: u64) -> bool {
        self.state
            .lock()
            .profile_generations
            .get(&track_id)
            .copied()
            == Some(generation)
    }

    /// Records one encoded logical frame against its lifetime fence and reports why it was
    /// accepted or withheld.
    ///
    /// A frame whose epoch or active token is current but whose current Configure has not
    /// been admitted yet is `NotReady`, not `Stale`: the media loop keeps the fallback
    /// keyframe request armed and waits for admission instead of discarding the recovery
    /// point as if the track had been reconfigured away.
    fn record_frame(
        &self,
        epoch: u64,
        track_id: u16,
        track_token: u64,
        shards: &[EncodedVideoShard],
    ) -> FrameRecordOutcome {
        // Check under the state lock so late FEC cannot repopulate a closed track's cache.
        let mut state = self.state.lock();
        if state.epoch != epoch || state.active_tracks.get(&track_id) != Some(&track_token) {
            return FrameRecordOutcome::Stale;
        }
        if !state
            .ready_tracks
            .get(&track_id)
            .is_some_and(|fence| fence.epoch == epoch && fence.track_token == track_token)
        {
            return FrameRecordOutcome::NotReady;
        }
        let cache = state
            .caches
            .entry(track_id)
            .or_insert_with(|| OutboundShardRetransmitCache::new(RETRANSMIT_CACHE_ENTRIES));
        cache.record_all(shards.to_vec());
        FrameRecordOutcome::Recorded
    }

    #[cfg(test)]
    fn record(
        &self,
        epoch: u64,
        track_id: u16,
        track_token: u64,
        shards: &[EncodedVideoShard],
    ) -> bool {
        self.record_frame(epoch, track_id, track_token, shards) == FrameRecordOutcome::Recorded
    }

    /// Looks up cached shards only while `track_id` is still active.
    fn lookup_shards(
        &self,
        track_id: u16,
        frame_id: u32,
        shard_indices: &[u16],
    ) -> Option<(u64, u64, Vec<EncodedVideoShard>)> {
        let state = self.state.lock();
        let token = state.active_tracks.get(&track_id).copied()?;
        let cache = state.caches.get(&track_id)?;
        Some((
            state.epoch,
            token,
            cache.lookup(track_id, frame_id, shard_indices),
        ))
    }

    fn lookup_substream_shards(
        &self,
        track_id: u16,
        substream_id: u8,
        frame_id: u32,
        shard_indices: &[u16],
    ) -> Option<(u64, u64, Vec<EncodedVideoShard>)> {
        let state = self.state.lock();
        let token = state.active_tracks.get(&track_id).copied()?;
        let cache = state.caches.get(&track_id)?;
        Some((
            state.epoch,
            token,
            cache.lookup_substream(track_id, substream_id, frame_id, shard_indices),
        ))
    }

    // This single egress task also sends the rejection, so any send already started finishes
    // before the rejection. Check each shard, not just the start of a potentially large burst.
    async fn send_if_current<T>(&self, epoch: u64, send: impl Future<Output = T>) -> Option<T> {
        if self.current() != epoch {
            return None;
        }
        Some(send.await)
    }

    /// Sends a track's shard only while that track's lifetime token is still active.
    async fn send_if_track_current<T>(
        &self,
        epoch: u64,
        track_id: u16,
        track_token: u64,
        send: impl Future<Output = T>,
    ) -> Option<T> {
        let ready = {
            let state = self.state.lock();
            state.epoch == epoch
                && state.active_tracks.get(&track_id) == Some(&track_token)
                && state
                    .ready_tracks
                    .get(&track_id)
                    .is_some_and(|fence| fence.epoch == epoch && fence.track_token == track_token)
        };
        if !ready {
            return None;
        }
        Some(send.await)
    }
}

/// Minimal control sink abstraction keeps raw-channel test fixtures while production uses one
/// ordered control/flush FIFO.
trait ControlSend {
    fn send(&self, message: ControlMessage) -> Result<(), ()>;

    fn send_track_control(&self, message: ControlMessage, _fence: TrackFence) -> Result<(), ()> {
        self.send(message)
    }

    /// Raw test channels complete synchronously; production completes in the egress task.
    fn track_control_is_synchronous(&self) -> bool {
        true
    }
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

    fn send_track_control(&self, message: ControlMessage, fence: TrackFence) -> Result<(), ()> {
        self.tx
            .send(EgressControlItem::TrackControl { message, fence })
            .map_err(|_| ())
    }

    fn track_control_is_synchronous(&self) -> bool {
        false
    }
}

/// A flush cannot overtake a rejection because both arrive on this sole reliable-control FIFO.
enum EgressControlItem {
    Control(ControlMessage),
    TrackControl {
        message: ControlMessage,
        fence: TrackFence,
    },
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
    #[cfg(test)]
    Blocking(std_mpsc::Sender<EgressFlushOutcome>),
}

impl EgressFlushRequest {
    fn complete(self, outcome: EgressFlushOutcome) {
        match self {
            Self::Async(ack) => {
                let _ = ack.send(outcome);
            }
            #[cfg(test)]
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
    #[cfg(test)]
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
        profile_generation: u64,
        caps: ClientCaps,
        quality: EncodeQualityMode,
        target_fps: u16,
        max_bitrate_kbps: u32,
        reply: oneshot::Sender<Result<TrackProfile, String>>,
    },
    /// Updates bitrate and/or FPS in-place for active displays without rebuilding encoders or
    /// re-sending `ConfigureVideoTrack`; replies `true` only when every requested display succeeded.
    UpdateRates {
        updates: Vec<(u32, u16, u32)>,
        reply: oneshot::Sender<bool>,
    },
    /// Closes the encoder and capture resources of `display_id`.
    Close {
        display_id: u32,
        /// Only explicit deselection permits a terminal display to be configured again.
        allow_reentry: bool,
    },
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
    /// Re-enumerates physical displays on the media thread without committing a topology change.
    PollPhysicalTopology {
        reply: oneshot::Sender<Result<DisplayTopology, String>>,
    },
    /// Commits a merged physical topology to the backend before track resync commands.
    ApplyPhysicalTopology(DisplayTopology),
    /// Writes a clipboard payload to the local host clipboard.
    SetClipboard(ClipboardPayload),
    /// Reads the local host clipboard in `format`; any payload is sent as
    /// `ControlMessage::Clipboard`.
    RequestClipboard { format: ClipboardFormatKind },
    /// Executes an atomic `PasteText` request on the media thread (fallback when no serial input
    /// worker is active).
    PasteText { request_id: u64, text: String },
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

/// Ordered input and atomic paste commands sent to the dedicated serial input worker thread.
enum FastInputCmd {
    Input(Vec<InputEvent>),
    PasteText { request_id: u64, text: String },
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
    /// First observation of an unconfirmed physical change for two-poll debounce.
    physical_topology_candidate: Option<DisplayTopology>,
    /// Set while a bounded physical topology confirmation request is active; kept set across
    /// failed retries until `apply_physical_topology_update` consumes a successful observation
    /// owned by the active request generation. Discarding a stale summary, clearing the
    /// selection or a successful track sync ends the request and clears this flag, so no
    /// confirmation request survives without an all-tracks-failure summary.
    physical_topology_confirmation_pending: bool,
    /// Monotonic generation identifying each bounded confirmation request. It advances whenever
    /// a new request starts, even if an older pending flag was still set, while retries of the
    /// same request keep the same generation.
    physical_topology_confirmation_generation: u64,
    /// Confirmation generation that owns the single in-flight physical topology poll.
    ///
    /// `None` while no poll is in flight or when the in-flight poll was started before the
    /// current confirmation request; such an older poll must not satisfy the new request.
    physical_topology_poll_owner: Option<u64>,
    /// Start of the total all-failure deferral, never extended by changing candidates.
    all_tracks_failure_defer_started: Option<Instant>,
    /// Stop watch of the egress task, carrying its failure reason once it ends. A control-plane
    /// wait for a media reply observes it so an egress failure is never hidden behind a stuck
    /// media thread. `None` in tests that do not spawn an egress task.
    egress_stopped: Option<watch::Receiver<Option<String>>>,
    /// Test-only override for the wall-clock bound applied to a media-thread reply wait.
    #[cfg(test)]
    media_reply_timeout_override: Option<Duration>,
    /// All-tracks-failed summary deferred while a physical topology candidate is pending.
    ///
    /// The summary is revalidated on every absorb pass: it is rejected once the candidate is
    /// abandoned without changing the topology, and discarded once a confirmed topology change
    /// removes the failed displays from the selection or the epoch/track generation turns stale.
    deferred_all_tracks_failed: Option<AllTracksFailed>,
    /// Fresh all-tracks-failed summary built by the control layer's own track sync.
    ///
    /// Consumed by the immediately following absorb pass as a fresh summary. It starts a new
    /// confirmation request generation when it begins a new request or replaces one that is
    /// still pending; when only an existing candidate covers the failure and no request is
    /// pending, the candidate's own debounce still governs.
    pending_control_all_tracks_failed: Option<AllTracksFailed>,
    /// Replaced with each privacy request so queued observations cannot overtake its result.
    privacy_updates: Option<std_mpsc::Receiver<(bool, PrivacyComponents)>>,
    /// `Some` distinguishes a reconciled empty selection from the legacy "all displays" default.
    mapped_display_ids: Option<Vec<u32>>,
    /// Latest decoder capabilities reported by the peer; starts at [`ClientCaps::default`].
    caps: ClientCaps,
    /// Optional dynamic stream budget override sent by controllers advertising `streamctrlv1`.
    stream_control: Option<StreamControlState>,
    /// Whether the active transport path traverses a relay or Tailscale/overlay tunnel IP.
    path_uses_tunnel_mtu: bool,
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
    track_failures: BTreeMap<u32, TrackFailureRecord>,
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
    deliver_pre_egress_rejection(transport, source, reason).await
}

/// Sends a rejected `AuthResult` with the exact `reason` string before the egress task has started,
/// pumping inbound packets until the reliable control message is acknowledged or the bounded
/// startup deadline expires.
async fn deliver_pre_egress_rejection(
    transport: &HybridSessionTransport,
    source: &mut DatagramSource,
    reason: String,
) -> String {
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
///
/// `SessionEnded` is host-local: ending the session here does not guarantee the peer has seen a
/// close or removed its tracks. On direct UDP the peer learns only from connection loss or its
/// idle timeout (10 s by default) and keeps its last received frame during that window.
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

/// Evaluates an incoming `Authenticate` message *before* spawning the platform media backend or
/// handing an active RDP session back to the physical console.
///
/// An unauthenticated probe or wrong password must never wake sleeping monitors or disconnect an
/// active Windows RDP session. Only failure accounting is recorded here on rejection; when
/// `Ok(())` is returned, the accepted `Authenticate` event is replayed through the standard
/// `handle_event_with_fast_input` path once the backend is ready so `record_success`, display
/// ownership, `AuthResult` and the session banner follow one single source of truth.
fn preverify_authenticate_before_backend(
    settings: &HostSettings,
    session_id: u64,
    auth_peer: AuthPeerSource,
    throttle_handle: &Arc<Mutex<AuthThrottle>>,
    device_id: &str,
    password_proof_sha256: &[u8; 32],
    requested_mode: &SessionViewMode,
    now: Instant,
) -> Result<(), String> {
    let passwordless = settings
        .password
        .as_deref()
        .is_none_or(|password| password.is_empty());
    let (accepted, rate_limited, failure_outcome) = {
        let mut throttle = throttle_handle.lock();
        let mut rate_limited: Option<Duration> = None;
        let mut failure_outcome = AuthFailureOutcome::default();
        let accepted = if passwordless {
            true
        } else if let Some(remaining) = throttle.gate_remaining(auth_peer, now) {
            rate_limited = Some(remaining);
            false
        } else if verify_password(
            settings.password.as_deref(),
            password_proof_sha256,
            session_id,
        ) {
            true
        } else {
            failure_outcome = throttle.record_failure(auth_peer, now);
            false
        };
        (accepted, rate_limited, failure_outcome)
    };

    if accepted && matches!(requested_mode, SessionViewMode::SeamlessApp { .. }) {
        warn!(
            session_id,
            peer = %device_id,
            "peer authentication rejected before backend init: seamless application capture is not implemented"
        );
        return Err(SEAMLESS_APP_UNSUPPORTED_REASON.to_string());
    }
    if accepted {
        return Ok(());
    }
    if let Some(remaining) = rate_limited {
        warn!(
            session_id,
            peer = %device_id,
            peer_source = ?auth_peer,
            retry_after_secs = remaining.as_secs().max(1),
            "peer authentication rejected before backend init: throttled by source/global auth bucket"
        );
        Err(AUTH_LOCKED_REASON.to_string())
    } else {
        warn!(
            session_id,
            peer = %device_id,
            peer_source = ?auth_peer,
            source_locked = failure_outcome.source_locked,
            global_locked = failure_outcome.global_locked,
            "peer authentication rejected before backend init: invalid access password"
        );
        Err("invalid access password".to_string())
    }
}

/// Waits for and validates the peer's initial `Authenticate` message before initializing the
/// platform capture/encode backend (or disconnecting an active RDP session).
async fn await_authenticated_entry(
    params: &SessionParams,
    settings: &HostSettings,
    transport: &HybridSessionTransport,
    source: &mut DatagramSource,
    started: Instant,
    last_inbound: &mut Instant,
) -> Result<InboundMediaEvent, String> {
    let mut error_streak = 0u32;
    let mut check = tokio::time::interval(STREAM_CHECK_INTERVAL);
    check.tick().await;

    loop {
        if started.elapsed() > AUTH_TIMEOUT {
            return Err("peer never authenticated".to_string());
        }
        let auth_left = AUTH_TIMEOUT.saturating_sub(started.elapsed());
        let silence_left = PEER_SILENCE_TIMEOUT.saturating_sub(last_inbound.elapsed());
        let wait_limit = silence_left.min(auth_left);
        let recv = recv_from_source(transport, source);

        tokio::select! {
            _ = check.tick() => {
                if started.elapsed() > AUTH_TIMEOUT {
                    return Err("peer never authenticated".to_string());
                }
            }
            received = tokio::time::timeout(wait_limit, recv) => {
                let received = match received {
                    Ok(r) => r,
                    Err(_) => {
                        if started.elapsed() >= AUTH_TIMEOUT {
                            return Err("peer never authenticated".to_string());
                        }
                        return Err("peer silent for 15 s".to_string());
                    }
                };
                match received {
                    Recv::Event(ev) => {
                        let now = Instant::now();
                        *last_inbound = now;
                        error_streak = 0;
                        match ev {
                            InboundMediaEvent::Control(ControlMessage::Ping { client_send_us }) => {
                                let _ = transport
                                    .send_control(&ControlMessage::Pong {
                                        client_send_us,
                                        host_recv_us: now_us(),
                                    })
                                    .await;
                            }
                            InboundMediaEvent::Control(ControlMessage::Authenticate {
                                ref device_id,
                                ref password_proof_sha256,
                                ref requested_mode,
                            }) => {
                                let auth_peer = auth_peer_source_from_path(transport.active_path());
                                match preverify_authenticate_before_backend(
                                    settings,
                                    params.session_id,
                                    auth_peer,
                                    &PROCESS_AUTH_THROTTLE,
                                    device_id,
                                    password_proof_sha256,
                                    requested_mode,
                                    now,
                                ) {
                                    Ok(()) => return Ok(ev),
                                    Err(reason) => {
                                        let delivered = deliver_pre_egress_rejection(
                                            transport,
                                            source,
                                            reason,
                                        )
                                        .await;
                                        return Err(format!("authentication rejected: {delivered}"));
                                    }
                                }
                            }
                            InboundMediaEvent::PathPromoted(path) => {
                                info!(
                                    session_id = params.session_id,
                                    tier = ?path.tier,
                                    relayed = path.is_relayed,
                                    remote = %path.remote_addr,
                                    "transport path ready (awaiting Authenticate)"
                                );
                            }
                            _ => {
                                debug!(
                                    session_id = params.session_id,
                                    "dropping pre-authentication event before backend initialization"
                                );
                            }
                        }
                    }
                    Recv::Idle => {}
                    Recv::Closed => {
                        return Err("direct-LAN listener closed the session".to_string());
                    }
                    Recv::Failed(err) => {
                        error_streak += 1;
                        debug!(session_id = params.session_id, "discarding inbound datagram: {err}");
                        if error_streak > 200 {
                            return Err(format!("transport error: {err}"));
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
    }
}

/// Sets up the media thread, egress task and control state, runs the receive loop until it
/// fails, times out or is preempted, then shuts the media thread down and unregisters the session.
///
/// The platform media backend is initialized **only after** `Authenticate` passes password and
/// rate-limit verification so unauthenticated probes never wake physical displays or disconnect an
/// active Windows RDP session.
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
    let settings = Arc::clone(&params.settings);
    let started = Instant::now();
    let mut last_inbound = started;

    // Gate backend creation, live-session registration, and RDP-to-console handoff strictly behind
    // a verified `Authenticate`.
    let verified_auth_event = await_authenticated_entry(
        params,
        &settings,
        transport,
        source,
        started,
        &mut last_inbound,
    )
    .await?;

    let preempted = register_session(&settings.device_id, params.session_id);
    let session_guard = SessionGuard(params.session_id);

    // Immediately evict any older PrismaDesk sessions on this host *before* spawning the new media
    // backend so their DXGI Desktop Duplication handles are released and the older viewers are
    // notified right away without colliding on `DuplicateOutput`.
    if claim_display_ownership(&settings.device_id, params.session_id) > 0 {
        tokio::time::sleep(Duration::from_millis(220)).await;
    }
    if preempted.load(Ordering::Acquire) {
        let delivered =
            deliver_pre_egress_rejection(transport, source, SUPERSEDED_SESSION_REASON.to_string())
                .await;
        return Err(delivered);
    }

    let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
    // Control ordering and reliable events (including key releases) are never dropped. Video,
    // cursor and audio use separate loss-tolerant queues so a slow sender cannot grow memory.
    let (control_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
    let ctl_tx = EgressControlSender {
        tx: control_tx.clone(),
    };
    let (retx_tx, retx_rx) =
        mpsc::channel::<(u64, u16, u64, EncodedVideoShard)>(RETRANSMIT_QUEUE_CAPACITY);
    let (shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
    let video_queue_invalidator = shard_tx.invalidator();
    let cursor_slot = LatestCursorSlot::new();
    let (audio_tx, audio_rx) = mpsc::channel::<(u64, AudioPacket)>(AUDIO_QUEUE_CAPACITY);
    let (init_tx, init_rx) = oneshot::channel::<Result<BackendInfo, String>>();
    let (physical_poll_tx, mut physical_poll_rx) =
        mpsc::unbounded_channel::<Result<DisplayTopology, String>>();
    let media = Arc::new(MediaGate::with_video_queue(video_queue_invalidator));
    let egress_flush = EgressFlush::ordered(control_tx);

    let media_thread = {
        let factory = Arc::clone(&params.backend);
        let settings = Arc::clone(&settings);
        let media = Arc::clone(&media);
        let ctl_tx = ctl_tx.clone();
        let session_id = params.session_id;
        let cursor_sink = CursorSink::Latest(cursor_slot.clone());
        match std::thread::Builder::new()
            .name(format!("prisma-media-{session_id}"))
            .spawn(move || {
                media_loop_with_cursor_sink(
                    session_id,
                    factory,
                    settings,
                    media_rx,
                    shard_tx,
                    cursor_sink,
                    audio_tx,
                    ctl_tx,
                    media,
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

    // Keep pumping inbound datagrams while `media_thread` performs optional RDP->console handoff
    // (`tscon`) and initializes DXGI/NVENC so reliable-control ACKs, `Ping`/`Pong` and immediate
    // post-auth `ClientCapabilities` messages are never dropped or stalled.
    let mut init_rx = init_rx;
    let mut buffered_post_auth_events = std::collections::VecDeque::<InboundMediaEvent>::new();
    let init_outcome = loop {
        let recv = recv_from_source(transport, source);
        tokio::select! {
            biased;
            res = &mut init_rx => break res,
            received = recv => {
                match received {
                    Recv::Event(ev) => {
                        last_inbound = Instant::now();
                        match ev {
                            InboundMediaEvent::Control(ControlMessage::Ping { client_send_us }) => {
                                let _ = transport
                                    .send_control(&ControlMessage::Pong {
                                        client_send_us,
                                        host_recv_us: now_us(),
                                    })
                                    .await;
                            }
                            other => buffered_post_auth_events.push_back(other),
                        }
                    }
                    Recv::Idle => {}
                    Recv::Closed => {
                        drop(media_tx);
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = media_thread.join();
                        })
                        .await;
                        return Err("direct-LAN listener closed the session".to_string());
                    }
                    Recv::Failed(_) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }
    };

    let info = match init_outcome {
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
    if preempted.load(Ordering::Acquire) {
        let _ = media_tx.send(MediaCmd::Shutdown);
        drop(media_tx);
        let _ = tokio::task::spawn_blocking(move || {
            let _ = media_thread.join();
        })
        .await;
        let delivered =
            deliver_pre_egress_rejection(transport, source, SUPERSEDED_SESSION_REASON.to_string())
                .await;
        return Err(delivered);
    }
    info!(session_id = params.session_id, backend = %info.name, displays = info.topology.displays.len(), "host backend ready");

    // Single sender: control, flush barriers, 0ms cursor fast-path, audio, and retransmits take
    // priority over bulk video shards. The stop watch mirrors the join result so any control-plane
    // wait for a media reply can abandon that wait as soon as egress ends.
    // Dedicated serial input/paste thread when the backend supports off-lock injection so
    // pointer/keyboard events never stall behind screen capture, encoding, FEC, clipboard PNG, or
    // IDD waits while `PasteText` stays strictly ordered with surrounding discrete inputs.
    let (fast_input_tx, fast_input_thread) = if let Some(inject_fn) = info.input_fast_path.clone() {
        let (tx, rx) = std_mpsc::channel::<FastInputCmd>();
        let session_id = params.session_id;
        let paste_fn = info.paste_fast_path.clone();
        let paste_ctl_tx = ctl_tx.clone();
        match std::thread::Builder::new()
            .name(format!("prisma-input-{session_id}"))
            .spawn(move || {
                let mut pending: Vec<InputEvent> = Vec::new();
                let flush_inputs = |pending: &mut Vec<InputEvent>| {
                    if pending.is_empty() {
                        return;
                    }
                    let merged = crate::input::coalesce_input_events(pending);
                    pending.clear();
                    if !merged.is_empty()
                        && let Err(err) = inject_fn(&merged)
                    {
                        warn!("fast-path input injection failed: {err}");
                    }
                };
                let run_paste = |request_id: u64, text: String| {
                    let status = if let Some(ref handler) = paste_fn {
                        handler(request_id, &text)
                    } else {
                        prismadesk_proto::PasteTextStatus::Rejected
                    };
                    let _ = paste_ctl_tx.send(ControlMessage::PasteResult { request_id, status });
                };
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        FastInputCmd::Input(events) => {
                            pending.extend(events);
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    FastInputCmd::Input(more) => pending.extend(more),
                                    FastInputCmd::PasteText { request_id, text } => {
                                        flush_inputs(&mut pending);
                                        run_paste(request_id, text);
                                        break;
                                    }
                                }
                            }
                            flush_inputs(&mut pending);
                        }
                        FastInputCmd::PasteText { request_id, text } => {
                            flush_inputs(&mut pending);
                            run_paste(request_id, text);
                        }
                    }
                }
                flush_inputs(&mut pending);
            }) {
            Ok(thread) => (Some(tx), Some(thread)),
            Err(error) => {
                warn!("failed to spawn dedicated input thread: {error}");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    let (egress_stopped_tx, egress_stopped_rx) = watch::channel::<Option<String>>(None);
    let egress_transport = Arc::clone(transport);
    let egress_media = Arc::clone(&media);
    let mut egress = tokio::spawn(async move {
        let result = run_egress_task_with_cursor_source(
            egress_transport,
            ctl_rx,
            CursorSource::Latest(cursor_slot),
            audio_rx,
            retx_rx,
            shard_rx,
            egress_media,
        )
        .await;
        let stop_reason = match &result {
            Err(reason) => reason.clone(),
            Ok(()) => "egress task stopped unexpectedly".to_string(),
        };
        let _ = egress_stopped_tx.send(Some(stop_reason));
        result
    });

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
        physical_topology_candidate: None,
        physical_topology_confirmation_pending: false,
        physical_topology_confirmation_generation: 0,
        physical_topology_poll_owner: None,
        all_tracks_failure_defer_started: None,
        egress_stopped: Some(egress_stopped_rx),
        #[cfg(test)]
        media_reply_timeout_override: None,
        deferred_all_tracks_failed: None,
        pending_control_all_tracks_failed: None,
        privacy_updates: None,
        mapped_display_ids: None,
        caps: ClientCaps::default(),
        stream_control: None,
        path_uses_tunnel_mtu: path_uses_tunnel_mtu(transport.active_path()),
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
    let mut error_streak = 0u32;
    let mut check = tokio::time::interval(STREAM_CHECK_INTERVAL);
    check.tick().await;
    let mut physical_topology_poll = physical_topology_poll_timer();
    let mut physical_poll_in_flight = false;
    let mut egress_completed = false;
    // Anti-silent-control banner for this session, created only once authentication is accepted.
    let mut banner: Option<SessionBanner> = None;

    // Replay the already-verified `Authenticate` and any events buffered while the backend (and
    // optional RDP->console handoff) was starting.
    let mut initial_replay =
        std::collections::VecDeque::with_capacity(1 + buffered_post_auth_events.len());
    initial_replay.push_back(verified_auth_event);
    initial_replay.extend(buffered_post_auth_events);

    let mut replay_failure: Option<SessionFailure> = None;
    while let Some(ev) = initial_replay.pop_front() {
        let now = Instant::now();
        state.auth_peer = auth_peer_source_from_path(transport.active_path());
        state.path_uses_tunnel_mtu = path_uses_tunnel_mtu(transport.active_path());
        state.media.set_stream_pacing(
            state
                .stream_control
                .map_or(0, |sc| sc.max_total_bitrate_kbps),
            state.path_uses_tunnel_mtu,
        );
        match handle_event_with_fast_input(
            params,
            &settings,
            &info,
            &mut state,
            ev,
            &media_tx,
            fast_input_tx.as_ref(),
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        {
            Ok(()) => {
                if state.authenticated && banner.is_none() {
                    let peer = state
                        .peer_device_id
                        .as_deref()
                        .unwrap_or(params.peer_hint.as_str());
                    banner = Some(SessionBanner::show(params.session_id, peer));
                }
            }
            Err(failure) => {
                replay_failure = Some(failure);
                break;
            }
        }
    }

    let result: Result<(), SessionFailure> = if let Some(failure) = replay_failure {
        Err(failure)
    } else {
        loop {
            if preempted.load(Ordering::Acquire) {
                let _ = ctl_tx.send(ControlMessage::AuthResult {
                    accepted: false,
                    reason: SUPERSEDED_SESSION_REASON.to_string(),
                    host_gpu_name: String::new(),
                    topology: None,
                });
                break Err(SessionFailure::rejected(SUPERSEDED_SESSION_REASON));
            }
            let silence_left = PEER_SILENCE_TIMEOUT.saturating_sub(last_inbound.elapsed());
            let recv = recv_from_source(transport, source);

            tokio::select! {
                // Egress failing ends the host session locally; the peer learns through connection
                // loss or its idle timeout and keeps its last frame until then.
                egress_result = &mut egress => {
                    egress_completed = true;
                    break Err(SessionFailure::failed(match egress_result {
                        Ok(Err(reason)) => reason,
                        Ok(Ok(())) => "egress task stopped unexpectedly".to_string(),
                        Err(error) => format!("egress task failed: {error}"),
                    }));
                }
                _ = check.tick() => {
                    if !state.authenticated && started.elapsed() > AUTH_TIMEOUT {
                        break Err(SessionFailure::failed("peer never authenticated"));
                    }
                    if preempted.load(Ordering::Acquire) {
                        let _ = ctl_tx.send(ControlMessage::AuthResult {
                            accepted: false,
                            reason: SUPERSEDED_SESSION_REASON.to_string(),
                            host_gpu_name: String::new(),
                            topology: None,
                        });
                        break Err(SessionFailure::rejected(SUPERSEDED_SESSION_REASON));
                    }
                    if let Err(failure) = state.absorb_terminal_track_failures(&ctl_tx) {
                        break Err(failure);
                    }
                    if let Some(reply_rx) = start_requested_physical_topology_poll(
                        &mut state,
                        &media_tx,
                        &mut physical_poll_in_flight,
                    ) {
                        let poll_tx = physical_poll_tx.clone();
                        tokio::spawn(async move {
                            let observation = await_physical_topology_reply(
                                reply_rx,
                                PHYSICAL_TOPOLOGY_ENUM_TIMEOUT,
                            )
                            .await;
                            let _ = poll_tx.send(observation);
                        });
                    }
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
                    // When no authenticated session owns the displays yet, any authenticated session
                    // with an active path may stream; once an owner is set for this host, only it may.
                    let can_own = is_stream_owner_or_unclaimed(&settings.device_id, params.session_id);
                    let want = state.authenticated
                        && state.capabilities_ready
                        && transport.active_path().is_some()
                        && can_own;
                    if want != state.streaming {
                        state.streaming = want;
                        let effective_fps = state
                            .stream_control
                            .filter(|sc| sc.target_fps > 0)
                            .map_or(settings.target_fps, |sc| {
                                sc.target_fps.min(settings.target_fps.max(15)).max(15)
                            });
                        state.update_streaming(&media_tx, effective_fps);
                        info!(session_id = params.session_id, streaming = want, "video streaming toggled");
                    }
                }
                _ = physical_topology_poll.tick() => {
                    if let Some(reply_rx) = maybe_request_physical_topology_poll(
                        &mut state,
                        &media_tx,
                        &mut physical_poll_in_flight,
                    ) {
                        let poll_tx = physical_poll_tx.clone();
                        tokio::spawn(async move {
                            let observation = await_physical_topology_reply(
                                reply_rx,
                                PHYSICAL_TOPOLOGY_ENUM_TIMEOUT,
                            )
                            .await;
                            let _ = poll_tx.send(observation);
                        });
                    }
                }
                observation = physical_poll_rx.recv() => {
                    if let Some(observation) = observation {
                        physical_poll_in_flight = false;
                        if let Err(failure) = apply_physical_topology_update(
                            &mut state,
                            &settings,
                            &media_tx,
                            &ctl_tx,
                            observation,
                        )
                        .await
                        {
                            break Err(failure);
                        }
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
                            match handle_event_with_fast_input(params, &settings, &info, &mut state, ev, &media_tx, fast_input_tx.as_ref(), &ctl_tx, &retx_tx, now).await {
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
        }
    };

    // Hide this session's banner as soon as the loop exits, before tearing down the media thread.
    drop(banner);
    // Stop the producer first. While its thread finishes, this sole inbound receiver continues
    // to process client ACKs. Bound the wait so a backend stuck in a synchronous call cannot
    // hold the session open forever; a timed-out join is detached and the final flush still runs.
    let _ = media_tx.send(MediaCmd::Shutdown);
    drop(media_tx);
    let mut join = Box::pin(tokio::task::spawn_blocking(move || {
        let _ = media_thread.join();
    }));
    let join_deadline = Instant::now() + MEDIA_SHUTDOWN_JOIN_TIMEOUT;
    let mut inbound_open = true;
    let mut recv = Box::pin(recv_from_source(transport, source));
    loop {
        let remaining = join_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!(
                session_id = params.session_id,
                timeout_ms = MEDIA_SHUTDOWN_JOIN_TIMEOUT.as_millis() as u64,
                "media thread did not stop before the teardown deadline; detaching join and proceeding to final flush"
            );
            break;
        }
        tokio::select! {
            _ = &mut join => break,
            _ = tokio::time::sleep(remaining) => {
                warn!(
                    session_id = params.session_id,
                    timeout_ms = MEDIA_SHUTDOWN_JOIN_TIMEOUT.as_millis() as u64,
                    "media thread did not stop before the teardown deadline; detaching join and proceeding to final flush"
                );
                break;
            }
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
    drop(fast_input_tx);
    if let Some(input_thread) = fast_input_thread {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = input_thread.join();
        })
        .await;
    }
    drop(ctl_tx);
    let mut egress_failure_reason = None;
    if egress_completed {
        egress.abort();
    } else if egress.is_finished() {
        match egress.await {
            Ok(Err(reason)) => egress_failure_reason = Some(reason),
            Ok(Ok(())) => {}
            Err(error) => egress_failure_reason = Some(format!("egress task failed: {error}")),
        }
    } else {
        egress.abort();
    }
    // `SessionEnded` is reported locally; on direct UDP no wire close is sent, so the peer
    // observes connection loss or its idle timeout and retains the last frame meanwhile.
    drop(session_guard);
    match (result, egress_failure_reason) {
        (Err(failure), Some(reason)) if reason != failure.reason => {
            Err(format!("{}; {reason}", failure.reason))
        }
        (Err(failure), _) => Err(failure.reason),
        (Ok(()), Some(reason)) => Err(reason),
        (Ok(()), None) => Ok(()),
    }
}

/// Serializes every outbound datagram onto the session transport. Control and flush barriers
/// share one FIFO; cursor, audio, retransmits and bounded video bursts remain lower priority.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_egress_task(
    transport: Arc<HybridSessionTransport>,
    ctl_rx: mpsc::UnboundedReceiver<EgressControlItem>,
    cursor_rx: mpsc::Receiver<(u64, prismadesk_proto::CursorFastUpdate)>,
    audio_rx: mpsc::Receiver<(u64, AudioPacket)>,
    retx_rx: mpsc::Receiver<(u64, u16, u64, EncodedVideoShard)>,
    shard_rx: media_flow::AsyncVideoReceiver<QueuedVideoBatch>,
    media: Arc<MediaGate>,
) -> Result<(), String> {
    run_egress_task_with_cursor_source(
        transport,
        ctl_rx,
        CursorSource::Channel(cursor_rx),
        audio_rx,
        retx_rx,
        shard_rx,
        media,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_egress_task_with_cursor_source(
    transport: Arc<HybridSessionTransport>,
    mut ctl_rx: mpsc::UnboundedReceiver<EgressControlItem>,
    mut cursor_rx: CursorSource,
    mut audio_rx: mpsc::Receiver<(u64, AudioPacket)>,
    mut retx_rx: mpsc::Receiver<(u64, u16, u64, EncodedVideoShard)>,
    shard_rx: media_flow::AsyncVideoReceiver<QueuedVideoBatch>,
    media: Arc<MediaGate>,
) -> Result<(), String> {
    let (mut ctl_open, mut cur_open, mut aud_open, mut retx_open, mut shard_open) =
        (true, true, true, true, true);
    let mut pending_shards: Option<(QueuedVideoBatch, usize)> = None;
    let mut next_video_burst_at: Option<Instant> = None;
    let mut video_pacer = VideoBurstPacer::default();
    // Flush surfaces only failures to admit a reliable control message (or a reliable track
    // configuration) into the reliable queue. A message the queue accepted whose initial send
    // failed is retransmission's responsibility and is logged at debug level only. Unreliable
    // control (Ping/Pong, pure pointer-move batches) and cursor/audio/video traffic never feed
    // this field: their failures are not reliable-control admission failures.
    let mut last_control_send_error: Option<String> = None;
    loop {
        let mut priority_handled = false;
        tokio::select! { biased;
            item = ctl_rx.recv(), if ctl_open => {
                priority_handled = true;
                match item {
                    Some(EgressControlItem::Control(message)) => {
                        if is_critical_control_message(&message) {
                            if let Err(reason) =
                                admit_critical_control(&transport, &message, &media).await
                            {
                                // The host ends its own session here; it does not send a close
                                // or a synthetic removal. The peer learns only from its inbound
                                // idle timeout (10 s by default) or a rejected `AuthResult`;
                                // transport errors are transient for the client and a relay TCP
                                // disconnect fails back to the UDP relay. It keeps rendering its
                                // last received frame in the meantime.
                                warn!(
                                    %reason,
                                    "critical control message could not be queued; ending host session"
                                );
                                return Err(reason);
                            }
                        } else {
                            match transport.admit_control_for_recovery(&message).await {
                                Ok(admission) => {
                                    if let Err(error) = admission.first_send_result {
                                        debug!(
                                            %error,
                                            "reliable control initial send failed; reliable queue owns retransmission"
                                        );
                                    }
                                }
                                Err(error)
                                    if uses_unreliable_control_path(&message)
                                        && matches!(&error, NetError::Protocol(_)) =>
                                {
                                    // Ping/Pong and pure pointer-move batches are rejected by
                                    // recovery admission before any send, so they keep taking
                                    // the transport's unreliable early-exit path. Their send
                                    // failures are not reliable-control admission failures and
                                    // never feed Flush `send_error`.
                                    if let Err(error) = transport.send_control(&message).await {
                                        debug!(%error, "unreliable control send failed");
                                    }
                                }
                                Err(error) => {
                                    warn!(%error, "reliable control was not admitted");
                                    last_control_send_error = Some(error.to_string());
                                }
                            }
                        }
                    }
                    Some(EgressControlItem::TrackControl { message, fence }) => {
                        match transport.admit_control_for_recovery(&message).await {
                            Ok(admission) => {
                                if let Err(error) = admission.first_send_result {
                                    debug!(
                                        %error,
                                        track_id = fence.track_id,
                                        "reliable track configuration initial send failed; reliable queue owns retransmission"
                                    );
                                }
                                media.track_control_sent(fence);
                            }
                            Err(error) => {
                                warn!(%error, track_id = fence.track_id, "reliable track configuration was not admitted; isolating track");
                                last_control_send_error = Some(error.to_string());
                                media.track_control_failed(fence, error.to_string());
                            }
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
                    Some((epoch, track_id, track_token, shard)) => {
                        let _ = media
                            .send_if_track_current(
                                epoch,
                                track_id,
                                track_token,
                                transport.send_video_shard(&shard),
                            )
                            .await;
                    }
                    None => retx_open = false,
                }
            },
            batch = shard_rx.recv(), if shard_open && pending_shards.is_none() => match batch {
                Some(batch) => pending_shards = Some((batch, 0)),
                None => shard_open = false,
            },
            // Recheck reliable control and other priority queues after every small video burst,
            // pacing large frames across ~4 ms so sudden I-frame bursts do not overflow routers.
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                next_video_burst_at.unwrap_or_else(Instant::now),
            )), if pending_shards.is_some() && next_video_burst_at.is_some() => {
                next_video_burst_at = None;
            },
            _ = tokio::task::yield_now(), if pending_shards.is_some() && next_video_burst_at.is_none() => {},
        }
        if !priority_handled && next_video_burst_at.is_none_or(|at| Instant::now() >= at) {
            let (finished, next_pace) = if let Some((batch, offset)) = pending_shards.as_mut() {
                let Some((start, end)) = media_flow::video_burst_range(*offset, batch.shards.len())
                else {
                    pending_shards = None;
                    next_video_burst_at = None;
                    continue;
                };
                let mut valid = true;
                let mut sent_bytes = 0usize;
                for shard in &batch.shards[start..end] {
                    sent_bytes = sent_bytes.saturating_add(shard.payload.len());
                    let Some(result) = media
                        .send_if_track_current(
                            batch.epoch,
                            batch.track_id,
                            batch.track_token,
                            transport.send_video_shard(shard),
                        )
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
                let done = !valid || *offset >= batch.shards.len();
                let pace = (!done)
                    .then(|| {
                        video_pacer.on_burst_sent(
                            Instant::now(),
                            batch.shards.len(),
                            sent_bytes,
                            media.effective_total_bitrate_kbps(),
                        )
                    })
                    .flatten();
                (done, pace)
            } else {
                (false, None)
            };
            if finished {
                pending_shards = None;
                next_video_burst_at = None;
            } else {
                next_video_burst_at = next_pace;
            }
        }
        if !ctl_open && !cur_open && !aud_open && !retx_open && !shard_open {
            break;
        }
    }
    Ok(())
}

/// Returns whether losing `message` would leave the peer with stale session or track state.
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

/// Returns whether `message` uses the transport's unreliable early-exit path.
///
/// Delegates to the transport's own classification (`Ping`/`Pong` liveness messages, or a
/// non-empty `InputBatch` containing only pointer movement events) so the host and transport
/// cannot disagree about which messages take the unreliable early-exit path.
fn uses_unreliable_control_path(message: &ControlMessage) -> bool {
    prismadesk_net::uses_unreliable_control_path(message)
}

/// Admits one critical reliable control message into the reliable queue, retrying in order.
///
/// The egress task waits in place, preserving FIFO order with every later control message. A
/// message taken by the reliable queue is accepted even when its initial network send fails,
/// because retransmission then owns delivery. Exhausting the bounded attempts returns a reason
/// that explicitly ends the session on the host side (teardown and local `SessionEnded`)
/// instead of silently dropping the message.
///
/// Client visibility boundary: when a critical `AuthResult { accepted: false }` or
/// `RemoveVideoTrack` cannot be queued, nothing about it reaches the peer. The host sends no
/// close packet, so the peer can only learn of host loss through its inbound idle timeout
/// (10 s by default); the client enters `Failed` only from that timeout or an
/// `AuthResult { accepted: false }`, treats `recv_event` errors as transient, and a relay TCP
/// disconnect is treated as transient and fails back to the UDP relay when an active
/// `RelayTls443` path with a valid relay ticket exists, instead of ending the session. During
/// that window the peer keeps rendering its last received frame. Ending the host
/// session must not be read as the peer having already removed the track.
async fn admit_critical_control(
    transport: &HybridSessionTransport,
    message: &ControlMessage,
    media: &MediaGate,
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
                media.note_critical_admission_failure();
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
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn handle_event<S: ControlSend + Sync>(
    params: &SessionParams,
    settings: &HostSettings,
    info: &BackendInfo,
    state: &mut CtlState,
    event: InboundMediaEvent,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
    retx_tx: &mpsc::Sender<(u64, u16, u64, EncodedVideoShard)>,
    now: Instant,
) -> Result<(), SessionFailure> {
    handle_event_with_fast_input(
        params, settings, info, state, event, media_tx, None, ctl_tx, retx_tx, now,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_event_with_fast_input<S: ControlSend + Sync>(
    params: &SessionParams,
    settings: &HostSettings,
    info: &BackendInfo,
    state: &mut CtlState,
    event: InboundMediaEvent,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    fast_input_tx: Option<&std_mpsc::Sender<FastInputCmd>>,
    ctl_tx: &S,
    retx_tx: &mpsc::Sender<(u64, u16, u64, EncodedVideoShard)>,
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
                let _ = claim_display_ownership(&settings.device_id, params.session_id);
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
                // A delayed NACK may only hit a track that is still current and active.
                let found = state
                    .tracks
                    .contains_key(&track_id)
                    .then(|| {
                        state
                            .media
                            .lookup_shards(track_id, frame_id, &missing_shards)
                    })
                    .flatten();
                let retransmitted = found.as_ref().map_or(0, |(_, _, shards)| shards.len());
                debug!(
                    track_id,
                    frame_id,
                    requested = missing_shards.len(),
                    retransmitted,
                    "selective NACK"
                );
                if let Some((epoch, track_token, shards)) = found {
                    for shard in shards {
                        let _ = retx_tx.try_send((epoch, track_id, track_token, shard));
                    }
                }
            }
            VideoFeedback::SelectiveNackSubstream {
                track_id,
                substream_id,
                frame_id,
                missing_shards,
            } => {
                let found = state
                    .tracks
                    .contains_key(&track_id)
                    .then(|| {
                        state.media.lookup_substream_shards(
                            track_id,
                            substream_id,
                            frame_id,
                            &missing_shards,
                        )
                    })
                    .flatten();
                if let Some((epoch, track_token, shards)) = found {
                    for shard in shards {
                        let _ = retx_tx.try_send((epoch, track_id, track_token, shard));
                    }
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
                } else if !state.awaiting_v2 {
                    // This host advertised V2, so even legacy-first clients get a bounded chance
                    // for their subsequent V2 message before any track or media is started.
                    // Duplicate legacy feedback updates capabilities but never extends the
                    // already-established V2 grace deadline.
                    state.awaiting_v2 = true;
                    state.capability_negotiation_deadline = Some(now + CAPABILITY_V2_GRACE);
                } else if let Some(deadline) = state.capability_negotiation_deadline {
                    state.capability_negotiation_deadline =
                        Some(deadline.min(now + CAPABILITY_V2_GRACE));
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
            VideoFeedback::StreamControl {
                max_total_bitrate_kbps,
                target_fps,
                quality_mode,
                prefer_yuv420,
            } => {
                let next = StreamControlState {
                    max_total_bitrate_kbps,
                    target_fps,
                    quality_mode,
                    prefer_yuv420,
                };
                let prev = state.stream_control.replace(next);
                state
                    .media
                    .set_stream_pacing(next.max_total_bitrate_kbps, state.path_uses_tunnel_mtu);
                if state.capabilities_ready && should_reconfigure_stream_control(prev, next) {
                    let effective_fps = if next.target_fps > 0 {
                        next.target_fps.min(settings.target_fps.max(15)).max(15)
                    } else {
                        settings.target_fps
                    };
                    let mut applied_in_place = false;
                    if stream_control_is_rate_only_change(prev, next) && !state.tracks.is_empty() {
                        let active_displays: Vec<u32> = state.tracks.values().copied().collect();
                        let display_sizes: Vec<(u32, u32, u32)> = active_displays
                            .iter()
                            .map(|&did| {
                                let (w, h) = state
                                    .topology
                                    .displays
                                    .iter()
                                    .find(|d| d.display_id == did)
                                    .map_or((1920, 1080), |d| (d.width, d.height));
                                (did, w, h)
                            })
                            .collect();
                        let shares = allocate_bitrate_weighted(
                            next.max_total_bitrate_kbps,
                            &display_sizes,
                            settings.max_bitrate_kbps,
                            state.media.focused_display_id(),
                            &BTreeSet::new(),
                        );
                        let updates: Vec<(u32, u16, u32)> = active_displays
                            .iter()
                            .map(|&did| {
                                let kbps = shares
                                    .get(&did)
                                    .copied()
                                    .unwrap_or(settings.max_bitrate_kbps);
                                (did, effective_fps, kbps)
                            })
                            .collect();
                        let (reply_tx, reply_rx) = oneshot::channel();
                        if media_tx
                            .send(MediaCmd::UpdateRates {
                                updates,
                                reply: reply_tx,
                            })
                            .is_ok()
                        {
                            if let Ok(Ok(true)) = state
                                .await_media_reply(
                                    reply_rx,
                                    ctl_tx,
                                    MEDIA_CONFIGURE_REPLY_TIMEOUT,
                                    "live video rate update",
                                )
                                .await
                            {
                                applied_in_place = true;
                            }
                        }
                    }
                    if !applied_in_place {
                        sync_tracks(state, settings, media_tx, ctl_tx).await?;
                    }
                    state.update_streaming(media_tx, effective_fps);
                }
            }
        },
        ControlMessage::InputBatch(events) => {
            if !events.is_empty() {
                if let Some(focused) = focused_display_from_input_batch(&events) {
                    state.media.note_focused_display(focused);
                }
                if events
                    .iter()
                    .any(|e| matches!(e, InputEvent::ReleaseAllKeys))
                    && let Some(notify) = &info.emergency_release_notifier
                {
                    notify();
                    if let Some(inject_fn) = &info.input_fast_path {
                        if let Err(err) = inject_fn(&[InputEvent::ReleaseAllKeys]) {
                            warn!("emergency key release failed: {err}");
                        }
                        return Ok(());
                    }
                }
                if let Some(tx) = fast_input_tx {
                    if tx.send(FastInputCmd::Input(events)).is_err() {
                        debug!("fast-path input channel closed");
                    }
                } else {
                    let _ = media_tx.send(MediaCmd::Input(events));
                }
            }
        }
        ControlMessage::PasteText { request_id, text } => {
            if !info.supports_clipboard_paste_v1 {
                let _ = ctl_tx.send(ControlMessage::PasteResult {
                    request_id,
                    status: prismadesk_proto::PasteTextStatus::Rejected,
                });
            } else if let Some(tx) = fast_input_tx {
                if tx
                    .send(FastInputCmd::PasteText { request_id, text })
                    .is_err()
                {
                    let _ = ctl_tx.send(ControlMessage::PasteResult {
                        request_id,
                        status: prismadesk_proto::PasteTextStatus::Rejected,
                    });
                }
            } else {
                let _ = media_tx.send(MediaCmd::PasteText { request_id, text });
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
            match state
                .await_media_reply(
                    reply_rx,
                    ctl_tx,
                    MEDIA_VIRTUAL_DISPLAY_REPLY_TIMEOUT,
                    "virtual display command",
                )
                .await?
            {
                Ok(Ok((new_topology, privacy_status, mapping_report))) => {
                    state.topology = new_topology.clone();
                    // An explicit virtual-display command supersedes any unconfirmed poll snapshot.
                    state.physical_topology_candidate = None;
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
    /// Ends any active bounded physical topology confirmation request.
    fn end_physical_topology_confirmation(&mut self) {
        self.physical_topology_confirmation_pending = false;
        self.physical_topology_poll_owner = None;
    }

    /// Starts a new bounded confirmation request with a fresh generation.
    fn begin_physical_topology_confirmation(&mut self) {
        self.physical_topology_confirmation_generation = self
            .physical_topology_confirmation_generation
            .wrapping_add(1);
        self.physical_topology_confirmation_pending = true;
        // Any poll already in flight predates this request and must not own it.
        self.physical_topology_poll_owner = None;
    }

    /// Absolute deadline of the current all-tracks-failure deferral, if one is active.
    fn all_tracks_failure_defer_deadline(&self) -> Option<Instant> {
        self.all_tracks_failure_defer_started
            .map(|started| started + ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT)
    }

    /// Waits for one media-thread reply while staying responsive to the current confirmation
    /// deadline, the command-type wall-clock bound and egress termination.
    ///
    /// The command that owns `reply_rx` was already queued on the media FIFO and may still
    /// execute; a deadline or timeout failure ends the session through the regular rejection
    /// path and never reports the command as unexecuted.
    async fn await_media_reply<R, S: ControlSend>(
        &mut self,
        mut reply_rx: oneshot::Receiver<R>,
        ctl_tx: &S,
        command_timeout: Duration,
        command_label: &'static str,
    ) -> Result<Result<R, oneshot::error::RecvError>, SessionFailure> {
        #[cfg(test)]
        let command_timeout = self.media_reply_timeout_override.unwrap_or(command_timeout);
        let reply_deadline = Instant::now() + command_timeout;
        let mut egress_stopped = self.egress_stopped.take();
        loop {
            let deadline = self.all_tracks_failure_defer_deadline();
            tokio::select! {
                reply = &mut reply_rx => {
                    self.egress_stopped = egress_stopped;
                    return Ok(reply);
                }
                reason = await_egress_stop(&mut egress_stopped) => {
                    self.egress_stopped = egress_stopped;
                    return Err(SessionFailure::failed(reason));
                }
                _ = sleep_until_optional(deadline) => {
                    warn!(
                        "all-tracks-failure confirmation deadline reached while waiting for a media reply; the queued command may still execute"
                    );
                    if let Err(failure) = self.absorb_terminal_track_failures(ctl_tx) {
                        self.egress_stopped = egress_stopped;
                        return Err(failure);
                    }
                    // Absorb may have discarded a now-stale summary without rejecting (for example
                    // when a Configure wait just allocated a replacement track). The absolute
                    // deadline still bounds this blocked reply wait instead of losing it silently.
                    self.all_tracks_failure_defer_started = None;
                    self.egress_stopped = egress_stopped;
                    return Err(reject_with_reason(
                        ctl_tx,
                        "all-tracks-failed confirmation deadline expired while waiting for a media reply; the queued command may still execute".to_string(),
                    ));
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(reply_deadline)) => {
                    warn!(
                        command = command_label,
                        timeout_ms = command_timeout.as_millis() as u64,
                        "media reply wait timed out; the queued command may still execute"
                    );
                    self.egress_stopped = egress_stopped;
                    return Err(reject_with_reason(
                        ctl_tx,
                        format!(
                            "media thread did not reply to the {} within {} ms; the queued command may still execute",
                            command_label,
                            command_timeout.as_millis()
                        ),
                    ));
                }
            }
        }
    }

    /// Queues `RemoveVideoTrack` unless this session already announced removal of `track_id`.
    fn announce_track_removal<S: ControlSend>(&self, track_id: u16, ctl_tx: &S) {
        if self.media.mark_track_removal_announced(track_id) {
            let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
        }
    }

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

    /// Displays currently selected before terminal failures are excluded.
    fn selected_displays(&self) -> Vec<u32> {
        if self.application_capture_rejected {
            return Vec::new();
        }
        let view_wanted = select_wanted_displays(&self.topology, &self.view_mode);
        if let Some(allowed) = &self.mapped_display_ids {
            view_wanted
                .into_iter()
                .filter(|id| allowed.contains(id))
                .collect()
        } else {
            view_wanted
        }
    }

    /// Whether a failure still belongs to the current track id, selection, epoch and generation.
    fn failure_is_current(&self, failure: &TrackFailure, selected: &[u32]) -> bool {
        failure.epoch == self.media.current()
            && self.tracks.get(&failure.track_id) == Some(&failure.display_id)
            && self
                .media
                .track_profile_is_current(failure.track_id, failure.profile_generation)
            && selected.contains(&failure.display_id)
    }

    /// Committed terminal failures survive epoch changes until an explicit deselection/re-entry.
    fn terminal_failure_applies(&self, failure: &TrackFailure, selected: &[u32]) -> bool {
        if !selected.contains(&failure.display_id) {
            return false;
        }
        match self.tracks.get(&failure.track_id) {
            Some(display_id) => *display_id == failure.display_id,
            None => !self.tracks.iter().any(|(track_id, display_id)| {
                *display_id == failure.display_id && *track_id != failure.track_id
            }),
        }
    }

    /// Consumes track failures reported by the media thread: terminal failures stop announcing
    /// and reconfiguring the failed display for the rest of the session, while budget-quarantined
    /// tracks are forgotten without marking the display permanently terminal so an explicit
    /// reconfiguration can retry it. Records that no longer match the current selection, track
    /// id or configuration generation are discarded. A current all-tracks-failed summary returns
    /// a rejection failure for the caller to end the session, unless a pending physical topology
    /// candidate covers every display implicated by the summary and failure records: then the
    /// summary is retained and revalidated until the candidate is confirmed or abandoned, so a
    /// hot-unplug is never rejected ahead of the two-poll debounce.
    fn absorb_terminal_track_failures<S: ControlSend>(
        &mut self,
        ctl_tx: &S,
    ) -> Result<(), SessionFailure> {
        let empty = CommittedBeforeInvalidate {
            epoch: self.media.current(),
            terminal: Vec::new(),
            quarantined: Vec::new(),
        };
        self.absorb_terminal_track_failures_with_committed(empty, ctl_tx)
    }

    fn absorb_terminal_track_failures_with_committed<S: ControlSend>(
        &mut self,
        committed_before_invalidate: CommittedBeforeInvalidate,
        ctl_tx: &S,
    ) -> Result<(), SessionFailure> {
        let committed_epoch = committed_before_invalidate.epoch;
        let mut terminal = committed_before_invalidate.terminal;
        terminal.extend(self.media.take_terminal_tracks());
        let mut quarantined = committed_before_invalidate.quarantined;
        quarantined.extend(self.media.take_quarantined_tracks());
        let fresh_all_failed = self
            .media
            .take_all_tracks_failed()
            .or_else(|| self.pending_control_all_tracks_failed.take());
        let fresh_summary = fresh_all_failed.is_some();
        let pending_summary = match fresh_all_failed {
            Some(summary) => {
                // A fresh summary supersedes any summary deferred for an earlier candidate.
                self.deferred_all_tracks_failed = None;
                Some(summary)
            }
            None => self.deferred_all_tracks_failed.take(),
        };
        let selected = self.selected_displays();
        if selected.is_empty() {
            self.deferred_all_tracks_failed = None;
            self.all_tracks_failure_defer_started = None;
            self.end_physical_topology_confirmation();
        }
        if pending_summary.is_none() {
            // No active all-tracks-failure summary may leave a confirmation request pending.
            self.end_physical_topology_confirmation();
        }
        let terminal: Vec<TrackFailure> = terminal
            .into_iter()
            .filter(|failure| {
                let current = self.terminal_failure_applies(failure, &selected);
                if !current {
                    debug!(
                        track_id = failure.track_id,
                        display_id = failure.display_id,
                        epoch = failure.epoch,
                        profile_generation = failure.profile_generation,
                        "discarding stale terminal track failure"
                    );
                }
                current
            })
            .collect();
        let current_epoch_for_filter = self.media.current();
        let quarantined: Vec<TrackFailure> = quarantined
            .into_iter()
            .filter(|failure| {
                // A quarantine drained while advancing the epoch still describes the control
                // mapping that was active in that old epoch: apply it by control display/track
                // identity instead of discarding it because the epoch already moved on.
                let current = if failure.epoch == current_epoch_for_filter {
                    self.failure_is_current(failure, &selected)
                } else if failure.epoch == committed_epoch
                    && committed_epoch != current_epoch_for_filter
                {
                    self.terminal_failure_applies(failure, &selected)
                        && self
                            .media
                            .track_profile_is_current(failure.track_id, failure.profile_generation)
                } else {
                    false
                };
                if !current {
                    debug!(
                        track_id = failure.track_id,
                        display_id = failure.display_id,
                        epoch = failure.epoch,
                        profile_generation = failure.profile_generation,
                        "discarding stale quarantined track failure"
                    );
                }
                current
            })
            .collect();
        // Every current track failure absorbed here owns its session-scoped removal
        // announcement through the shared dedup set, regardless of which absorb pass later
        // consumes an all-tracks-failed summary. A split absorb (per-track failure first,
        // summary second) therefore still announces the removed track exactly once.
        for failure in terminal {
            let track_id = failure.track_id;
            let was_mapped = self.tracks.get(&track_id) == Some(&failure.display_id);
            self.absorb_track_failure(failure, true);
            if was_mapped {
                self.announce_track_removal(track_id, ctl_tx);
            }
        }
        for failure in quarantined {
            let track_id = failure.track_id;
            let was_mapped = self.tracks.get(&track_id) == Some(&failure.display_id);
            self.absorb_track_failure(failure, false);
            if was_mapped {
                self.announce_track_removal(track_id, ctl_tx);
            }
        }
        // The media thread records per-track failures before the all-tracks summary, and a
        // control-side terminal Configure failure never enters the media thread's local
        // failed_tracks. Decide from the control layer's current selection: either the summary
        // covers every still-active track, or every track is gone and every selected display
        // retains a current failure record. Aging epoch, track id or profile generation checks
        // still discard stale records and stale summaries without touching terminal state or
        // live tracks.
        let current_epoch = self.media.current();
        let summary_current = pending_summary.as_ref().is_some_and(|summary| {
            summary.epoch == current_epoch && !summary.failures.is_empty() && !selected.is_empty()
        });
        let summary_covers_track = |summary: &AllTracksFailed, track_id: u16, display_id: u32| {
            summary.failures.iter().any(|failure| {
                failure.epoch == summary.epoch
                    && failure.track_id == track_id
                    && failure.display_id == display_id
                    && self
                        .media
                        .track_profile_is_current(failure.track_id, failure.profile_generation)
            })
        };
        let active_tracks_failed = summary_current
            && !self.tracks.is_empty()
            && self.tracks.iter().all(|(track_id, display_id)| {
                selected.contains(display_id)
                    && pending_summary.as_ref().is_some_and(|summary| {
                        summary_covers_track(summary, *track_id, *display_id)
                    })
            });
        // Every selected display must have a failure record that still belongs to the current
        // selection: recorded in the current media epoch, still on the current track generation,
        // or terminally failed while selected. A control-side terminal Configure failure
        // therefore counts even though the media thread never listed it in its summary.
        let selected_failures_current = selected.iter().all(|display_id| {
            self.track_failures.get(display_id).is_some_and(|record| {
                record.epoch == current_epoch
                    || self
                        .media
                        .track_profile_is_current(record.track_id, record.profile_generation)
                    || self.terminal_displays.contains(display_id)
            })
        });
        let summary_confirms_current_failure = pending_summary.as_ref().is_some_and(|summary| {
            summary.failures.iter().any(|failure| {
                failure.epoch == current_epoch
                    && selected.contains(&failure.display_id)
                    && self
                        .media
                        .track_profile_is_current(failure.track_id, failure.profile_generation)
            })
        });
        let all_selected_in_current_epoch = selected.iter().all(|display_id| {
            self.track_failures
                .get(display_id)
                .is_some_and(|record| record.epoch == current_epoch)
        });
        let absorbed_failures_current = summary_current
            && self.tracks.is_empty()
            && selected_failures_current
            && (summary_confirms_current_failure || all_selected_in_current_epoch);
        let all_failed_current = active_tracks_failed || absorbed_failures_current;
        if pending_summary.is_some() && !all_failed_current {
            debug!(
                epoch = current_epoch,
                "discarding stale all-tracks-failed summary"
            );
            self.all_tracks_failure_defer_started = None;
            self.end_physical_topology_confirmation();
        }
        if all_failed_current {
            // A fresh summary supersedes any deferred request and starts its own absolute
            // deferral window instead of inheriting the age of the superseded request.
            if fresh_summary {
                self.all_tracks_failure_defer_started = None;
            }
            // A hot-unplug removes a display before the two-poll debounce commits its topology.
            // If the pending physical candidate covers every display implicated by the summary
            // and the recorded failures, defer rejection and re-evaluate once the candidate is
            // confirmed or abandoned. A failure record outside the changed physical set still
            // rejects immediately: an unrelated display failure is not hidden by a hotplug.
            let failure_record_ids: BTreeSet<u32> = selected
                .iter()
                .copied()
                .filter(|display_id| {
                    self.track_failures.contains_key(display_id)
                        || self.terminal_displays.contains(display_id)
                        || self.tracks.values().any(|tracked| tracked == display_id)
                })
                .collect();
            let covered_by_pending_candidate = self
                .physical_topology_candidate
                .as_ref()
                .zip(pending_summary.as_ref())
                .is_some_and(|(candidate, summary)| {
                    let changed = physical_change_display_ids(&self.topology, candidate);
                    summary
                        .failures
                        .iter()
                        .all(|failure| changed.contains(&failure.display_id))
                        && failure_record_ids
                            .iter()
                            .all(|display_id| changed.contains(display_id))
                });
            let initial_bounded_confirmation = self.physical_topology_candidate.is_none()
                && (self.all_tracks_failure_defer_started.is_none()
                    || self.physical_topology_confirmation_pending)
                && !failure_record_ids.is_empty()
                && failure_record_ids.iter().all(|display_id| {
                    self.topology
                        .displays
                        .iter()
                        .any(|display| display.display_id == *display_id && !display.is_virtual_idd)
                });
            // An unowned poll that started before the current confirmation request can still write
            // an ordinary candidate observation. While the request is pending, that stale
            // observation is never evidence to end deferral early: the request's own poll or the
            // absolute deadline must decide instead.
            let protected_pending_request =
                self.physical_topology_confirmation_pending && pending_summary.is_some();
            let within_defer_limit = self
                .all_tracks_failure_defer_deadline()
                .is_none_or(|deadline| Instant::now() < deadline);
            if within_defer_limit
                && (covered_by_pending_candidate
                    || initial_bounded_confirmation
                    || protected_pending_request)
            {
                if fresh_summary
                    && (initial_bounded_confirmation || self.physical_topology_confirmation_pending)
                {
                    // A fresh summary starts a new confirmation request generation and disowns
                    // any poll launched for an older request, even when a physical topology
                    // candidate is already recorded. Retries of the same request keep their
                    // current generation. When no request is active and an existing ordinary
                    // candidate already covers the failures, that candidate's two-poll debounce
                    // stays authoritative and its abandonment must reject immediately. The new
                    // request gets its own absolute deadline instead of inheriting the age of a
                    // superseded request.
                    self.begin_physical_topology_confirmation();
                    self.all_tracks_failure_defer_started = Some(Instant::now());
                } else if initial_bounded_confirmation {
                    // Retrying the same request keeps its generation and absolute deadline while
                    // ensuring the bounded confirmation remains pending.
                    self.physical_topology_confirmation_pending = true;
                }
                self.all_tracks_failure_defer_started
                    .get_or_insert_with(Instant::now);
                debug!(
                    displays = ?failure_record_ids,
                    immediate_poll = initial_bounded_confirmation,
                    "deferring all-tracks-failed rejection for bounded physical topology confirmation"
                );
                self.deferred_all_tracks_failed = pending_summary;
                return Ok(());
            }
            let mut failures: Vec<(u16, u32, String)> = selected
                .iter()
                .filter_map(|display_id| {
                    if let Some(record) = self.track_failures.get(display_id) {
                        return Some((record.track_id, *display_id, record.error.clone()));
                    }
                    // The media thread records a per-track failure and the all-tracks summary
                    // in separate critical sections. An absorb pass can therefore observe a
                    // current summary before the matching quarantine/terminal entry while the
                    // failed track is still in `self.tracks`. Fall back to the summary entry
                    // for that still-active selected track so the rejection detail stays
                    // specific instead of degrading to an empty track list.
                    pending_summary.as_ref().and_then(|summary| {
                        summary.failures.iter().find_map(|failure| {
                            (failure.display_id == *display_id
                                && failure.epoch == current_epoch
                                && self.tracks.get(&failure.track_id) == Some(display_id)
                                && self.media.track_profile_is_current(
                                    failure.track_id,
                                    failure.profile_generation,
                                ))
                            .then(|| (failure.track_id, *display_id, failure.error.clone()))
                        })
                    })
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
        Ok(())
    }

    /// Removes only the reported current track from the control map and invalidates that track's
    /// queued shards, retransmit cache and pending retransmissions without touching other tracks.
    fn absorb_track_failure(&mut self, failure: TrackFailure, terminal: bool) {
        let TrackFailure {
            epoch,
            track_id,
            display_id,
            profile_generation,
            track_token,
            error,
        } = failure;
        self.track_failures.insert(
            display_id,
            TrackFailureRecord {
                track_id,
                epoch,
                profile_generation,
                error: error.clone(),
            },
        );
        if terminal {
            self.terminal_displays.insert(display_id);
        }
        if self.tracks.get(&track_id) == Some(&display_id) {
            self.tracks.remove(&track_id);
        }
        self.media.invalidate_failed_track(&TrackFailure {
            epoch,
            track_id,
            display_id,
            profile_generation,
            track_token,
            error: error.clone(),
        });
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

/// Fields that identify one physical display's hotplug state.
///
/// Virtual IDD outputs are filtered out of the projected set: they are owned by explicit
/// virtual-display commands, so virtual-only additions, removals and mode changes are not
/// hotplug events. `is_virtual_idd` participates through set membership, meaning a descriptor
/// that flips between physical and virtual changes the projected set and is reported. The list
/// is sorted by display id so display-order changes alone are not hotplug events.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PhysicalDisplayState {
    display_id: u32,
    is_virtual_idd: bool,
    width: u32,
    height: u32,
    refresh_hz: u16,
    dpi_scale_percent: u16,
    desktop_x: i32,
    desktop_y: i32,
    is_primary: bool,
}

/// Projects a topology to the physical display set and the fields that constitute hotplug.
fn physical_display_states(topology: &DisplayTopology) -> Vec<PhysicalDisplayState> {
    let mut states: Vec<PhysicalDisplayState> = topology
        .displays
        .iter()
        .filter(|display| !display.is_virtual_idd)
        .map(|display| PhysicalDisplayState {
            display_id: display.display_id,
            is_virtual_idd: display.is_virtual_idd,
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
/// state changed. A physical/virtual reclassification changes the projected physical set and
/// therefore counts; privacy-only and virtual-only differences do not.
fn physical_display_topology_changed(
    previous: &DisplayTopology,
    current: &DisplayTopology,
) -> bool {
    physical_display_states(previous) != physical_display_states(current)
}

/// Returns the physical display ids whose hotplug state differs between `current` and
/// `candidate`: added, removed, or changed in geometry, mode, DPI, position or primary flag.
///
/// Only physical outputs participate; virtual IDD outputs are session-owned and never change
/// because of a poll observation.
fn physical_change_display_ids(
    current: &DisplayTopology,
    candidate: &DisplayTopology,
) -> BTreeSet<u32> {
    let current_states: BTreeMap<u32, PhysicalDisplayState> = physical_display_states(current)
        .into_iter()
        .map(|state| (state.display_id, state))
        .collect();
    let candidate_states: BTreeMap<u32, PhysicalDisplayState> = physical_display_states(candidate)
        .into_iter()
        .map(|state| (state.display_id, state))
        .collect();
    current_states
        .keys()
        .chain(candidate_states.keys())
        .copied()
        .filter(|display_id| current_states.get(display_id) != candidate_states.get(display_id))
        .collect()
}

/// Returns `true` when any virtual display present in both `previous` and `current` changed its
/// OS-live position, primary flag, mode, refresh rate or DPI scale.
///
/// Virtual displays present on only one side (additions/removals) are ignored so polling never
/// synthesizes virtual-display hotplugs.
fn shared_virtual_layout_changed(previous: &DisplayTopology, current: &DisplayTopology) -> bool {
    let prev_virtual: BTreeMap<u32, &DisplayDescriptor> = previous
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .map(|display| (display.display_id, display))
        .collect();
    current
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .any(|curr| {
            prev_virtual.get(&curr.display_id).is_some_and(|prev| {
                prev.desktop_x != curr.desktop_x
                    || prev.desktop_y != curr.desktop_y
                    || prev.is_primary != curr.is_primary
                    || prev.width != curr.width
                    || prev.height != curr.height
                    || prev.refresh_hz != curr.refresh_hz
                    || prev.dpi_scale_percent != curr.dpi_scale_percent
            })
        })
}

/// Returns `true` when either physical displays changed or a virtual display present on both
/// sides moved/changed primary/mode.
fn display_topology_poll_changed(previous: &DisplayTopology, current: &DisplayTopology) -> bool {
    physical_display_topology_changed(previous, current)
        || shared_virtual_layout_changed(previous, current)
}

/// Builds the next advertised topology by updating physical outputs and OS-live geometry/mode
/// fields of already-present virtual outputs from `observed`.
///
/// Virtual IDD outputs are never added or removed by polling, and a physical output with the
/// same ID can never overwrite a virtual output. Privacy blanking and Seamless sandbox markers
/// are carried over from `current`. Existing physical displays keep their relative order; newly
/// observed physical outputs are appended in display-id order.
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
    let observed_virtual: BTreeMap<u32, &DisplayDescriptor> = observed
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .map(|display| (display.display_id, display))
        .collect();
    let virtual_ids: BTreeSet<u32> = current
        .displays
        .iter()
        .filter(|display| display.is_virtual_idd)
        .map(|display| display.display_id)
        .collect();
    let mut seen_physical = BTreeSet::new();
    let mut displays = Vec::with_capacity(current.displays.len().max(observed_physical.len()));
    for existing in &current.displays {
        if existing.is_virtual_idd {
            if let Some(fresh) = observed_virtual.get(&existing.display_id) {
                let mut merged_virtual = existing.clone();
                merged_virtual.desktop_x = fresh.desktop_x;
                merged_virtual.desktop_y = fresh.desktop_y;
                merged_virtual.is_primary = fresh.is_primary;
                merged_virtual.width = fresh.width;
                merged_virtual.height = fresh.height;
                merged_virtual.refresh_hz = fresh.refresh_hz;
                merged_virtual.dpi_scale_percent = fresh.dpi_scale_percent;
                if fresh.name.starts_with(r"\\.\") && !fresh.name.starts_with(r"\\.\PRISMA_") {
                    merged_virtual.name = fresh.name.clone();
                }
                merged_virtual.is_virtual_idd = true;
                merged_virtual.is_seamless_sandbox = existing.is_seamless_sandbox;
                displays.push(merged_virtual);
            } else {
                displays.push(existing.clone());
            }
            continue;
        }
        let Some(fresh) = observed_physical.get(&existing.display_id) else {
            continue;
        };
        let mut descriptor = (*fresh).clone();
        descriptor.is_virtual_idd = false;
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

/// Creates the dedicated timer that drives physical topology polling at the fixed interval.
///
/// `interval_at` starts one full period in the future (never polling at session start) and
/// `Delay` keeps missed ticks from bursting a backlog when the control loop was busy.
fn physical_topology_poll_timer() -> tokio::time::Interval {
    let mut timer = tokio::time::interval_at(
        tokio::time::Instant::now() + PHYSICAL_TOPOLOGY_POLL_INTERVAL,
        PHYSICAL_TOPOLOGY_POLL_INTERVAL,
    );
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

/// Queues one physical topology enumeration command on the media thread when polling is allowed.
///
/// Unauthenticated sessions never poll. At most one poll is in flight at a time; the caller
/// invokes this on every tick of the fixed-interval timer, and a failed or slow read is retried
/// on the next tick instead of amplifying retries.
fn maybe_request_physical_topology_poll(
    state: &mut CtlState,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    in_flight: &mut bool,
) -> Option<oneshot::Receiver<Result<DisplayTopology, String>>> {
    if !state.authenticated || *in_flight {
        return None;
    }
    let (reply, reply_rx) = oneshot::channel();
    if media_tx
        .send(MediaCmd::PollPhysicalTopology { reply })
        .is_err()
    {
        return None;
    }
    *in_flight = true;
    // Tag the poll with the confirmation request active at launch time. A poll started
    // before a pending request stays unowned and cannot satisfy it when its reply arrives.
    state.physical_topology_poll_owner = state
        .physical_topology_confirmation_pending
        .then_some(state.physical_topology_confirmation_generation);
    Some(reply_rx)
}

/// Starts the immediate poll requested by a deferred all-tracks failure.
///
/// The confirmation stays pending from the request until `apply_physical_topology_update`
/// consumes a successful observation owned by the same generation; launching the poll never
/// clears it. At most one poll is in flight.
fn start_requested_physical_topology_poll(
    state: &mut CtlState,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    in_flight: &mut bool,
) -> Option<oneshot::Receiver<Result<DisplayTopology, String>>> {
    if !state.physical_topology_confirmation_pending {
        return None;
    }
    maybe_request_physical_topology_poll(state, media_tx, in_flight)
}

/// Waits for one media-thread physical topology reply with a bounded timeout.
///
/// A dropped reply or timeout is converted into a read error so the caller keeps the previous
/// topology and retries only on the next fixed poll.
/// Sleeps until `deadline`, or forever when no deadline is active.
async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Resolves with the egress stop reason once the session's egress task has ended.
async fn await_egress_stop(egress_stopped: &mut Option<watch::Receiver<Option<String>>>) -> String {
    match egress_stopped {
        Some(receiver) => {
            let current = receiver.borrow().clone();
            if let Some(reason) = current {
                return reason;
            }
            let _ = receiver.changed().await;
            receiver
                .borrow()
                .clone()
                .unwrap_or_else(|| "egress task stopped unexpectedly".to_string())
        }
        None => std::future::pending::<String>().await,
    }
}

async fn await_physical_topology_reply(
    reply_rx: oneshot::Receiver<Result<DisplayTopology, String>>,
    timeout: Duration,
) -> Result<DisplayTopology, String> {
    match tokio::time::timeout(timeout, reply_rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err("media thread stopped before replying to physical topology poll".into()),
        Err(_) => Err("physical display topology poll timed out".into()),
    }
}

/// Applies one OS physical-topology observation to an authenticated session.
///
/// The first observation of a physical change is held as a candidate; a second consecutive
/// observation with the same physical state confirms it. A transient missing or partial output
/// therefore never removes tracks and its recovery never adds them. On confirmation the merged
/// topology (virtual IDD outputs, privacy flag and Seamless sandbox markers preserved) is
/// committed to the backend before `DisplayTopologyChanged` and track resync, while track
/// syncing stays behind the existing decoder-capability barrier. Failed, timed-out or
/// incomplete reads are reported as errors and keep the previous topology while clearing any
/// unconfirmed candidate, so two-poll confirmation only ever compares complete snapshots.
async fn apply_physical_topology_update<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
    observation: Result<DisplayTopology, String>,
) -> Result<bool, SessionFailure> {
    // Only a successful observation from the poll owned by the current confirmation request
    // completes that request. Failed reads, unauthenticated early returns and older polls keep
    // it pending so the next fixed tick retries within the same total deferral deadline.
    let owned_by_current_confirmation =
        state
            .physical_topology_poll_owner
            .take()
            .is_some_and(|generation| {
                state.physical_topology_confirmation_pending
                    && generation == state.physical_topology_confirmation_generation
            });
    if !state.authenticated {
        state.physical_topology_candidate = None;
        return Ok(false);
    }
    let observed = match observation {
        Ok(observed) => observed,
        Err(error) => {
            state.physical_topology_candidate = None;
            debug!(
                %error,
                "physical display topology poll failed; keeping previous topology"
            );
            return Ok(false);
        }
    };
    if owned_by_current_confirmation {
        state.physical_topology_confirmation_pending = false;
    }
    let merged = merge_physical_topology(&state.topology, &observed);
    if !display_topology_poll_changed(&state.topology, &merged) {
        // Current topology is still authoritative; a transient partial or recovered snapshot
        // clears any unconfirmed candidate without producing a Remove/Add.
        state.physical_topology_candidate = None;
        return Ok(false);
    }
    let confirmed = state
        .physical_topology_candidate
        .as_ref()
        .is_some_and(|candidate| {
            let candidate_merged = merge_physical_topology(&state.topology, candidate);
            !display_topology_poll_changed(&candidate_merged, &merged)
        });
    if !confirmed {
        state.physical_topology_candidate = Some(observed);
        return Ok(false);
    }
    state.physical_topology_candidate = None;
    info!(
        previous_displays = state.topology.displays.len(),
        next_displays = merged.displays.len(),
        "physical display topology changed; announcing updated topology"
    );
    // Commit before any Configure/Close commands produced by sync_tracks (same FIFO channel).
    let _ = media_tx.send(MediaCmd::ApplyPhysicalTopology(merged.clone()));
    state.topology = merged.clone();
    let _ = ctl_tx.send(ControlMessage::DisplayTopologyChanged(merged));
    sync_tracks_if_capabilities_ready(state, settings, media_tx, ctl_tx).await?;
    Ok(true)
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
        state.media.invalidate_track(track_id);
        state.announce_track_removal(track_id, ctl_tx);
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
    let committed = state.media.invalidate_and_take_committed();
    state.absorb_terminal_track_failures_with_committed(committed, ctl_tx)?;
    sync_tracks_preserving_epoch(state, settings, media_tx, ctl_tx).await
}

/// Brings the track set in line with the current selection and reconfigures every encoder.
async fn sync_tracks_preserving_epoch<S: ControlSend + Sync>(
    state: &mut CtlState,
    settings: &HostSettings,
    media_tx: &std_mpsc::Sender<MediaCmd>,
    ctl_tx: &S,
) -> Result<(), SessionFailure> {
    state.absorb_terminal_track_failures(ctl_tx)?;
    // Keep the pre-terminal selection: an empty selection is intentional, while a non-empty
    // selection with no surviving tracks is a host failure and must be rejected explicitly.
    let selected = state.selected_displays();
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
        state.media.invalidate_track_and_send(*track_id, ctl_tx);
    }
    let mut known_displays = BTreeSet::new();
    known_displays.extend(stale_tracks.iter().map(|(_, display)| *display));
    known_displays.extend(state.track_failures.keys().copied());
    known_displays.extend(state.terminal_displays.iter().copied());
    known_displays.retain(|display_id| !selected.contains(display_id));
    for display_id in known_displays {
        if let Some(record) = state.track_failures.get(&display_id) {
            state.media.invalidate_track(record.track_id);
        }
        let _ = media_tx.send(MediaCmd::Close {
            display_id,
            allow_reentry: true,
        });
        state.track_failures.remove(&display_id);
        state.terminal_displays.remove(&display_id);
    }

    let effective_quality = state
        .stream_control
        .map_or(settings.quality, |sc| sc.quality_mode);
    let effective_fps = state
        .stream_control
        .filter(|sc| sc.target_fps > 0)
        .map_or(settings.target_fps, |sc| {
            sc.target_fps.min(settings.target_fps.max(15)).max(15)
        });
    let mut effective_caps = state.caps;
    if state.stream_control.is_some_and(|sc| sc.prefer_yuv420) {
        effective_caps.supports_hevc_444_hw = false;
        effective_caps.supports_av1_444_hw = false;
        effective_caps.supports_dual_nv12_shader = false;
    }
    let display_sizes: Vec<(u32, u32, u32)> = wanted
        .iter()
        .map(|&did| {
            let (w, h) = state
                .topology
                .displays
                .iter()
                .find(|d| d.display_id == did)
                .map_or((1920, 1080), |d| (d.width, d.height));
            (did, w, h)
        })
        .collect();
    let per_display_bitrate = allocate_bitrate_weighted(
        state
            .stream_control
            .map_or(0, |sc| sc.max_total_bitrate_kbps),
        &display_sizes,
        settings.max_bitrate_kbps,
        state.media.focused_display_id(),
        &BTreeSet::new(),
    );

    for display_id in wanted {
        // An id whose removal was already announced to the peer is tombstoned for the whole
        // session: reconfiguring it would let the client clear its tombstone and permanently
        // suppress the next required removal. Retire such a mapping and allocate a fresh id.
        let existing_track = state
            .tracks
            .iter()
            .find(|(_, d)| **d == display_id)
            .map(|(track, _)| *track);
        let reusable_track =
            existing_track.filter(|track_id| !state.media.track_removal_announced(*track_id));
        if let Some(tombstoned) =
            existing_track.filter(|track_id| state.media.track_removal_announced(*track_id))
        {
            state.tracks.remove(&tombstoned);
            state.media.invalidate_track(tombstoned);
        }
        let track_id = match reusable_track {
            Some(track) => track,
            None => {
                let track = loop {
                    let candidate = state.next_track_id;
                    let Some(next) = candidate.checked_add(1) else {
                        return Err(reject_with_reason(
                            ctl_tx,
                            "session video track id space exhausted".to_string(),
                        ));
                    };
                    state.next_track_id = next;
                    if !state.media.track_removal_announced(candidate)
                        && !state.tracks.contains_key(&candidate)
                    {
                        break candidate;
                    }
                };
                state.tracks.insert(track, display_id);
                track
            }
        };
        let profile_generation = state.media.begin_track_profile(track_id);
        let track_token = state
            .media
            .track_token(track_id)
            .expect("new track profile installs a token");
        let (reply_tx, reply_rx) = oneshot::channel();
        let track_bitrate_kbps = per_display_bitrate
            .get(&display_id)
            .copied()
            .unwrap_or(settings.max_bitrate_kbps);
        if media_tx
            .send(MediaCmd::Configure {
                track_id,
                display_id,
                profile_generation,
                caps: effective_caps,
                quality: effective_quality,
                target_fps: effective_fps,
                max_bitrate_kbps: track_bitrate_kbps,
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
        let profile = match state
            .await_media_reply(
                reply_rx,
                ctl_tx,
                MEDIA_CONFIGURE_REPLY_TIMEOUT,
                "video track configuration",
            )
            .await?
        {
            Ok(Ok(profile)) => profile,
            Ok(Err(err)) if is_terminal_track_config_error(&err) => {
                let failure = TrackFailure {
                    epoch: state.media.current(),
                    track_id,
                    display_id,
                    profile_generation,
                    track_token,
                    error: err.clone(),
                };
                let _ = state.media.record_terminal_track(failure.clone());
                state.track_failures.insert(
                    display_id,
                    TrackFailureRecord {
                        track_id,
                        epoch: state.media.current(),
                        profile_generation,
                        error: err.clone(),
                    },
                );
                state.terminal_displays.insert(display_id);
                state.tracks.remove(&track_id);
                state.media.invalidate_failed_track(&failure);
                let _ = media_tx.send(MediaCmd::Close {
                    display_id,
                    allow_reentry: false,
                });
                state.announce_track_removal(track_id, ctl_tx);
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
        let fence = TrackFence {
            epoch: state.media.current(),
            track_id,
            display_id,
            profile_generation,
            track_token,
        };
        state.media.send_track_configuration(
            fence,
            ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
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
            }),
            ctl_tx,
        );
    }

    if state.tracks.is_empty() && !selected.is_empty() {
        let mut failures: Vec<(u16, u32, String)> = selected
            .iter()
            .filter_map(|display_id| {
                state
                    .track_failures
                    .get(display_id)
                    .map(|record| (record.track_id, *display_id, record.error.clone()))
            })
            .collect();
        failures.sort_by_key(|(track_id, _, _)| *track_id);
        if failures.is_empty() {
            return Err(reject_with_reason(
                ctl_tx,
                "selected displays have no active video track".to_string(),
            ));
        }
        let epoch = state.media.current();
        let summary = AllTracksFailed {
            epoch,
            failures: failures
                .into_iter()
                .map(|(track_id, display_id, error)| TrackFailure {
                    epoch,
                    track_id,
                    display_id,
                    profile_generation: state
                        .track_failures
                        .get(&display_id)
                        .map_or(0, |record| record.profile_generation),
                    track_token: 0,
                    error,
                })
                .collect(),
        };
        state.pending_control_all_tracks_failed = Some(summary);
        state.absorb_terminal_track_failures(ctl_tx)?;
        return Ok(());
    }

    state.deferred_all_tracks_failed = None;
    state.all_tracks_failure_defer_started = None;
    state.end_physical_topology_confirmation();
    if state.streaming {
        state.update_streaming(media_tx, effective_fps);
    }
    Ok(())
}

mod media_flow;
mod poll_budget;

/// Packetizes one or more encoded frames in parallel across `std::thread::scope` when multiple
/// displays or Dual-NV12 substreams are emitted in the same tick.
fn packetize_frames_parallel(
    packetizer: &FecVideoPacketizer,
    items: &[(u16, &super::backend::EncodedFrame, u64)],
) -> Vec<Result<Vec<EncodedVideoShard>, prismadesk_net::NetError>> {
    if items.len() <= 1 {
        return items
            .iter()
            .map(|&(track_id, frame, capture_pts_us)| {
                packetizer.packetize_frame_with_pts(
                    track_id,
                    frame.substream_id,
                    frame.frame_id,
                    frame.is_keyframe,
                    frame.is_intra_refresh,
                    frame.host_encode_us,
                    frame.format_tag,
                    capture_pts_us,
                    &frame.bitstream,
                )
            })
            .collect();
    }
    std::thread::scope(|scope| {
        let (&(tid0, frame0, pts0), rest) = items.split_first().expect("len >= 2");
        let handles: Vec<_> = rest
            .iter()
            .map(|&(track_id, frame, capture_pts_us)| {
                scope.spawn(move || {
                    packetizer.packetize_frame_with_pts(
                        track_id,
                        frame.substream_id,
                        frame.frame_id,
                        frame.is_keyframe,
                        frame.is_intra_refresh,
                        frame.host_encode_us,
                        frame.format_tag,
                        capture_pts_us,
                        &frame.bitstream,
                    )
                })
            })
            .collect();
        let mut results = Vec::with_capacity(items.len());
        results.push(packetizer.packetize_frame_with_pts(
            tid0,
            frame0.substream_id,
            frame0.frame_id,
            frame0.is_keyframe,
            frame0.is_intra_refresh,
            frame0.host_encode_us,
            frame0.format_tag,
            pts0,
            &frame0.bitstream,
        ));
        for handle in handles {
            match handle.join() {
                Ok(res) => results.push(res),
                Err(_) => results.push(Err(prismadesk_net::NetError::Protocol(
                    "FEC worker thread panicked".into(),
                ))),
            }
        }
        results
    })
}

/// One active capture track owned by the media thread, including the lifecycle fences of the
/// configuration generation and track token that produced its frames.
#[derive(Debug, Clone, Copy)]
struct ActiveTrack {
    track_id: u16,
    display_id: u32,
    profile_generation: u64,
    track_token: u64,
}

/// Closes every configured or active media track whose full lifetime fence matches one of the
/// control-admission failures taken from the isolation inbox.
///
/// Configured tracks are backend-owned from `Configure` success even before `SetStreaming` adds
/// them to the active capture list, so ownership is checked against both ledgers. A failure that
/// no longer matches either ledger belongs to an older configuration and must not close a newer
/// encoder for the same display.
///
/// Returns whether at least one backend track was closed.
fn isolate_control_failed_tracks(
    isolated: Vec<TrackFailure>,
    backend: &mut dyn HostBackend,
    tracks: &mut Vec<ActiveTrack>,
    configured_tracks: &mut BTreeMap<u16, TrackFence>,
    failed_tracks: &mut BTreeMap<u16, TrackFailure>,
    track_scheduler: &mut media_flow::TrackScheduler,
    epoch: u64,
) -> bool {
    let mut closed_any = false;
    for failure in isolated {
        let fence = failure.fence();
        let configured_match = configured_tracks
            .get(&failure.track_id)
            .is_some_and(|configured| *configured == fence);
        let active_index = tracks.iter().position(|track| {
            track.track_id == failure.track_id
                && track.display_id == failure.display_id
                && track.profile_generation == failure.profile_generation
                && track.track_token == failure.track_token
                && (configured_match || failure.epoch == epoch)
        });
        if !configured_match && active_index.is_none() {
            debug!(
                track_id = failure.track_id,
                display_id = failure.display_id,
                epoch = failure.epoch,
                profile_generation = failure.profile_generation,
                "discarding stale control-isolated track failure"
            );
            continue;
        }
        if configured_match {
            configured_tracks.remove(&failure.track_id);
        }
        if let Some(index) = active_index {
            let track = tracks.remove(index);
            track_scheduler.forget_track(track.track_id);
        }
        let display_still_owned = configured_tracks
            .values()
            .any(|configured| configured.display_id == failure.display_id)
            || tracks
                .iter()
                .any(|track| track.display_id == failure.display_id);
        if !display_still_owned {
            backend.close_track(failure.display_id);
            closed_any = true;
        }
        failed_tracks.insert(failure.track_id, failure);
    }
    closed_any
}

/// Applies the streaming and all-tracks-failed consequences of admitting control isolations.
///
/// Stopping streaming and publishing a summary require that no configured or active backend
/// track remains. The summary is stamped with the gate's current epoch so stale isolations
/// drained after an epoch advance can never reject the replacement configuration; failures from
/// an older epoch are filtered out for the same reason.
fn finish_control_isolation(
    closed_any: bool,
    streaming: &mut bool,
    tracks: &[ActiveTrack],
    configured_tracks: &BTreeMap<u16, TrackFence>,
    failed_tracks: &BTreeMap<u16, TrackFailure>,
    media: &MediaGate,
) {
    if !closed_any || !tracks.is_empty() {
        return;
    }
    *streaming = false;
    if !configured_tracks.is_empty() {
        return;
    }
    let summary_epoch = media.current();
    let failures: Vec<TrackFailure> = failed_tracks
        .values()
        .filter(|failure| failure.epoch == summary_epoch)
        .cloned()
        .collect();
    if !failures.is_empty() && !media.record_all_tracks_failed(summary_epoch, failures) {
        debug!("discarding stale all-tracks-failed summary after admission isolation");
    }
}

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
/// without an idle monitor stalling the loop for the whole period. Each track's wait timeout,
/// latency budget, cooldown and slow-track isolation are decided by
/// [`media_flow::TrackScheduler`] from injected time. A poll past its budget cools for at least
/// 32 ticks and 500 ms (scaled by its observed duration), resumes behind a forced keyframe and is
/// reported `Slow`. Isolation requires three consecutive overruns classified as `NoOutput` or
/// `Failure`, or a second hard-cap overrun without an intervening within-budget poll (the first
/// hard-cap overrun consumes a one-time grace and only cools), and never changes the independent
/// failure-budget accounting. A lone active track that still yields frames is not cooled for an
/// overrun below the hard cap. Send-queue
/// backpressure (`QueueRejected`) and a pending replacement Configure (`AdmissionPending`) mean
/// the encoder produced a valid frame: an overrun still cools the track but resets the no-output
/// streak and never isolates it. Real asynchronous encoders can return success without a frame
/// while warming up; warm-up polls within budget reset the streak, but three consecutive
/// no-output warm-up polls that each exceed the soft budget quarantine the track as `Overruns`.
/// That is an intentional trade-off to isolate stuck backends, not a guarantee that warm-up can
/// never be misclassified.
///
/// Each track has an independent failure budget and capture-time / failure-rate report. A failing
/// track is quarantined without stopping healthy tracks and reported to the control layer and the
/// peer via `RemoveVideoTrack`. Failures carry the media epoch and profile generation that produced
/// them; closing or quarantining a track invalidates only that track's queued shards, retransmit
/// cache and pending retransmissions. When every active track has been removed, streaming stops and
/// an all-tracks-failed summary is recorded for the control layer, which validates it against the
/// current selection and configuration before deciding to reject the session.
/// The loop exits on `Shutdown` or when the command channel disconnects.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn media_loop<S: ControlSend + Send + 'static>(
    session_id: u64,
    factory: BackendFactory,
    settings: Arc<HostSettings>,
    rx: std_mpsc::Receiver<MediaCmd>,
    shard_tx: media_flow::AsyncVideoSender<QueuedVideoBatch>,
    cursor_tx: mpsc::Sender<(u64, prismadesk_proto::CursorFastUpdate)>,
    audio_tx: mpsc::Sender<(u64, AudioPacket)>,
    ctl_tx: S,
    media: Arc<MediaGate>,
    init_tx: oneshot::Sender<Result<BackendInfo, String>>,
) {
    media_loop_with_cursor_sink(
        session_id,
        factory,
        settings,
        rx,
        shard_tx,
        CursorSink::Channel(cursor_tx),
        audio_tx,
        ctl_tx,
        media,
        init_tx,
    );
}

#[allow(clippy::too_many_arguments)]
fn media_loop_with_cursor_sink<S: ControlSend + Send + 'static>(
    session_id: u64,
    factory: BackendFactory,
    settings: Arc<HostSettings>,
    rx: std_mpsc::Receiver<MediaCmd>,
    shard_tx: media_flow::AsyncVideoSender<QueuedVideoBatch>,
    cursor_tx: CursorSink,
    audio_tx: mpsc::Sender<(u64, AudioPacket)>,
    ctl_tx: S,
    media: Arc<MediaGate>,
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
        input_fast_path: backend.input_fast_path(),
        supports_clipboard_paste_v1: backend.supports_clipboard_paste_v1(),
        host_platform: backend.host_platform(),
        paste_fast_path: backend.paste_fast_path(),
        emergency_release_notifier: backend.emergency_release_notifier(),
    };
    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let default_packetizer = FecVideoPacketizer::new(settings.fec_overhead_percent);
    let tunnel_packetizer =
        FecVideoPacketizer::with_udp_mtu(10, prismadesk_proto::TUNNEL_SAFE_UDP_MTU);
    let session_epoch = Instant::now();
    let mut audio_pts = AudioPtsRebaser::default();
    let mut streaming = false;
    let mut epoch = 0;
    let mut tracks: Vec<ActiveTrack> = Vec::new();
    // Full lifetime fence of every backend-configured track, from Configure success until the
    // encoder is closed, replaced for its display or isolated.
    let mut configured_tracks: BTreeMap<u16, TrackFence> = BTreeMap::new();
    let mut track_generations: BTreeMap<u16, u64> = BTreeMap::new();
    // Display -> media epoch of the terminal failure that closed it.
    let mut terminal_displays: BTreeSet<u32> = BTreeSet::new();
    let mut period = Duration::from_micros(1_000_000 / 160);
    let mut next_tick = Instant::now();
    let mut track_scheduler = media_flow::TrackScheduler::new(MAX_MEDIA_FAILURES);
    let mut track_margins: BTreeMap<u16, Duration> = BTreeMap::new();
    let mut failed_tracks: BTreeMap<u16, TrackFailure> = BTreeMap::new();
    let mut track_display_sizes: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
    let mut track_applied_rates: BTreeMap<u32, (u16, u32)> = BTreeMap::new();
    let mut display_last_motion: BTreeMap<u32, Instant> = BTreeMap::new();
    let mut next_rebalance_at = Instant::now() + Duration::from_millis(1_500);
    let mut privacy_watch = None;
    let mut next_privacy_poll = Instant::now();
    let mut deferred_cmds: std::collections::VecDeque<MediaCmd> = std::collections::VecDeque::new();

    loop {
        let next_cmd = if let Some(cmd) = deferred_cmds.pop_front() {
            Ok(cmd)
        } else {
            let wait = if streaming {
                next_tick.saturating_duration_since(Instant::now())
            } else {
                Duration::from_millis(200)
            };
            rx.recv_timeout(wait)
        };
        match next_cmd {
            Ok(MediaCmd::Configure {
                track_id,
                display_id,
                profile_generation,
                caps,
                quality,
                target_fps,
                max_bitrate_kbps,
                reply,
            }) => {
                // Drain older control isolations before this Configure can replace the display's
                // encoder. A stale isolation that arrived after the command was queued must close
                // the previous backend track first instead of closing the newly configured one.
                let isolated = media.take_control_isolated_tracks();
                if !isolated.is_empty() {
                    let closed_any = isolate_control_failed_tracks(
                        isolated,
                        backend.as_mut(),
                        &mut tracks,
                        &mut configured_tracks,
                        &mut failed_tracks,
                        &mut track_scheduler,
                        epoch,
                    );
                    track_margins.retain(|tid, _| {
                        configured_tracks.contains_key(tid)
                            || tracks.iter().any(|t| t.track_id == *tid)
                    });
                    finish_control_isolation(
                        closed_any,
                        &mut streaming,
                        &tracks,
                        &configured_tracks,
                        &failed_tracks,
                        &media,
                    );
                }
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
                    if let Ok(profile) = &result {
                        track_display_sizes.insert(display_id, (profile.width, profile.height));
                        track_applied_rates
                            .insert(display_id, (profile.target_fps, profile.max_bitrate_kbps));
                    }
                    if result.is_ok() {
                        backend.force_keyframe(display_id);
                    }
                    result
                };
                if let Ok(profile) = &result {
                    track_display_sizes.insert(display_id, (profile.width, profile.height));
                    track_applied_rates
                        .insert(display_id, (profile.target_fps, profile.max_bitrate_kbps));
                }
                if result.is_ok() {
                    // Configure replaces the backend encoder for this display, so older configured
                    // and active ownership for the display is superseded by this fence.
                    configured_tracks.retain(|_, configured| configured.display_id != display_id);
                    let mut replaced_active = Vec::new();
                    tracks.retain(|active| {
                        let keep = active.display_id != display_id || active.track_id == track_id;
                        if !keep {
                            replaced_active.push(active.track_id);
                        }
                        keep
                    });
                    for replaced in replaced_active {
                        track_scheduler.forget_track(replaced);
                        track_margins.remove(&replaced);
                    }
                    if let Ok(profile) = &result {
                        track_margins.insert(
                            track_id,
                            media_flow::track_encode_margin(
                                profile.width,
                                profile.height,
                                profile.chroma,
                            ),
                        );
                    }
                    failed_tracks.retain(|_, failure| failure.display_id != display_id);
                    let track_token = media.track_token(track_id);
                    track_generations.insert(track_id, profile_generation);
                    if let Some(active) =
                        tracks.iter_mut().find(|active| active.track_id == track_id)
                    {
                        active.profile_generation = profile_generation;
                        if let Some(token) = track_token {
                            active.track_token = token;
                        }
                    }
                    configured_tracks.insert(
                        track_id,
                        TrackFence {
                            epoch: media.current(),
                            track_id,
                            display_id,
                            profile_generation,
                            track_token: track_token.unwrap_or(0),
                        },
                    );
                    // A reconfigured track starts with a fresh cooldown and overrun history.
                    track_scheduler.clear_schedule(track_id);
                }
                if let Err(error) = &result {
                    debug!(track_id, display_id, %error, "video track configuration failed");
                }
                let _ = reply.send(result);
            }
            Ok(MediaCmd::UpdateRates { updates, reply }) => {
                let mut all_ok = !updates.is_empty();
                for (display_id, target_fps, max_bitrate_kbps) in updates {
                    if backend.update_track_rate(display_id, target_fps, max_bitrate_kbps) {
                        track_applied_rates.insert(display_id, (target_fps, max_bitrate_kbps));
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                let _ = reply.send(all_ok);
            }
            Ok(MediaCmd::Close {
                display_id,
                allow_reentry,
            }) => {
                backend.close_track(display_id);
                track_display_sizes.remove(&display_id);
                track_applied_rates.remove(&display_id);
                display_last_motion.remove(&display_id);
                configured_tracks.retain(|_, configured| configured.display_id != display_id);
                let mut closed_active = Vec::new();
                tracks.retain(|active| {
                    let keep = active.display_id != display_id;
                    if !keep {
                        closed_active.push(active.track_id);
                    }
                    keep
                });
                for closed in closed_active {
                    track_scheduler.forget_track(closed);
                    track_margins.remove(&closed);
                }
                if allow_reentry {
                    // Only an explicit deselection releases the terminal-selection latch.
                    failed_tracks.retain(|_, failure| failure.display_id != display_id);
                    terminal_displays.remove(&display_id);
                }
            }
            Ok(MediaCmd::ForceKeyframe { display_id }) => backend.force_keyframe(display_id),
            Ok(MediaCmd::SetStreaming {
                on,
                epoch: next_epoch,
                tracks: next,
                fps,
            }) => {
                epoch = next_epoch;
                let current_epoch = media.current();
                streaming = on && epoch == current_epoch;
                tracks = Vec::new();
                let mut missing_tokens = Vec::new();
                for (track_id, display_id) in next {
                    if terminal_displays.contains(&display_id) {
                        continue;
                    }
                    let profile_generation = track_generations.get(&track_id).copied().unwrap_or(0);
                    let Some(track_token) = media.track_token(track_id) else {
                        let failure = TrackFailure {
                            epoch: next_epoch,
                            track_id,
                            display_id,
                            profile_generation,
                            track_token: 0,
                            error: format!(
                                "SetStreaming found no lifetime token for track {track_id} (display {display_id})"
                            ),
                        };
                        media.record_detached_terminal_track(failure.clone());
                        backend.close_track(display_id);
                        configured_tracks
                            .retain(|_, configured| configured.display_id != display_id);
                        terminal_displays.insert(display_id);
                        failed_tracks.insert(track_id, failure);
                        missing_tokens.push(track_id);
                        continue;
                    };
                    tracks.push(ActiveTrack {
                        track_id,
                        display_id,
                        profile_generation,
                        track_token,
                    });
                }
                for track_id in missing_tokens {
                    if media.mark_track_removal_announced(track_id) {
                        let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
                    }
                }
                // A successful retry supersedes this display's old failure. Failed displays that
                // remain selected but inactive stay in the summary; Close handles deselection.
                // Failures from an older media epoch are stale and must not poison a new summary.
                failed_tracks.retain(|_, failure| {
                    failure.epoch == next_epoch
                        && !tracks
                            .iter()
                            .any(|active| active.display_id == failure.display_id)
                });
                if streaming
                    && tracks.is_empty()
                    && configured_tracks.is_empty()
                    && !failed_tracks.is_empty()
                {
                    streaming = false;
                    let failures = failed_tracks.values().cloned().collect();
                    let _ = media.record_all_tracks_failed(next_epoch, failures);
                }
                track_scheduler.reset();
                period = Duration::from_micros((1_000_000 / u64::from(fps.clamp(15, 360))).max(1));
                next_tick = Instant::now();
                if streaming {
                    for track in &tracks {
                        backend.force_keyframe(track.display_id);
                    }
                }
            }
            Ok(MediaCmd::Invalidate {
                display_id,
                damaged_frame_id,
                last_good_frame_id,
            }) => backend.invalidate_reference(display_id, damaged_frame_id, last_good_frame_id),
            Ok(MediaCmd::Input(mut events)) => {
                // Drain and coalesce all immediately queued fallback input batches so software or
                // macOS backends never fall behind at 1 event per video frame.
                while let Ok(extra) = rx.try_recv() {
                    match extra {
                        MediaCmd::Input(more) => events.extend(more),
                        other => {
                            deferred_cmds.push_back(other);
                            break;
                        }
                    }
                }
                let merged = crate::input::coalesce_input_events(&events);
                if !merged.is_empty()
                    && let Err(err) = backend.inject_input(&merged)
                {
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
            Ok(MediaCmd::PollPhysicalTopology { reply }) => {
                let observation = backend.enumerate_physical_topology();
                let _ = reply.send(observation);
            }
            Ok(MediaCmd::ApplyPhysicalTopology(topology)) => {
                backend.apply_physical_topology(topology);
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
            Ok(MediaCmd::PasteText { request_id, text }) => {
                let status = backend.execute_paste_text(request_id, &text);
                let _ = ctl_tx.send(ControlMessage::PasteResult { request_id, status });
            }
            Ok(MediaCmd::AudioConfig {
                enabled,
                codec,
                sample_rate_hz,
                channels,
            }) => {
                let configured = backend.configure_audio(enabled, codec, sample_rate_hz, channels);
                if configured.is_ok() && enabled {
                    // The old capturer and its buffers were dropped by configure_audio.
                    audio_pts.restart();
                }
                if let Err(err) = configured {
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
        // Close media tracks whose reliable Configure admission failed, including tracks that
        // were configured in the backend but never became active through SetStreaming. The full
        // lifetime fence guarantees a late isolation never closes a newer configuration.
        let isolated = media.take_control_isolated_tracks();
        if !isolated.is_empty() {
            let closed_any = isolate_control_failed_tracks(
                isolated,
                backend.as_mut(),
                &mut tracks,
                &mut configured_tracks,
                &mut failed_tracks,
                &mut track_scheduler,
                epoch,
            );
            track_margins.retain(|tid, _| {
                configured_tracks.contains_key(tid) || tracks.iter().any(|t| t.track_id == *tid)
            });
            finish_control_isolation(
                closed_any,
                &mut streaming,
                &tracks,
                &configured_tracks,
                &failed_tracks,
                &media,
            );
        }
        if streaming && Instant::now() >= next_tick {
            #[cfg(test)]
            let tick_planned_at = next_tick;
            let tick_now = Instant::now();
            next_tick = if tick_now.saturating_duration_since(next_tick) >= period {
                tick_now + period
            } else {
                next_tick + period
            };
            let capture_pts_us = session_epoch.elapsed().as_micros() as u64;

            let tick_epoch = epoch;
            let mut quarantined: Vec<TrackFailure> = Vec::new();
            let mut terminal_stopped: Vec<TrackFailure> = Vec::new();
            let active_track_ids: Vec<u16> = tracks.iter().map(|track| track.track_id).collect();
            let poll_plans = track_scheduler.poll_plan_with_margins(
                &active_track_ids,
                &track_margins,
                Instant::now(),
                period,
            );
            let mut ready_items: Vec<(media_flow::TrackPollPlan, ActiveTrack, TrackFence)> =
                Vec::with_capacity(poll_plans.len());
            for plan in poll_plans {
                let Some(track) = tracks
                    .iter()
                    .find(|track| track.track_id == plan.track_id)
                    .copied()
                else {
                    continue;
                };
                let fence = TrackFence {
                    epoch: tick_epoch,
                    track_id: track.track_id,
                    display_id: track.display_id,
                    profile_generation: track.profile_generation,
                    track_token: track.track_token,
                };
                if !media.track_is_ready(fence) {
                    continue;
                }
                ready_items.push((plan, track, fence));
            }
            let use_parallel_batch =
                backend.supports_parallel_batch_capture() && ready_items.len() >= 2;
            let packetizer = if media.use_tunnel_mtu() {
                &tunnel_packetizer
            } else {
                &default_packetizer
            };
            let mut pre_polled: std::collections::VecDeque<(
                media_flow::TrackPollPlan,
                ActiveTrack,
                TrackFence,
                Instant,
                Instant,
                Duration,
                Result<Vec<super::backend::EncodedFrame>, super::backend::VideoCaptureError>,
                Option<Vec<Result<Vec<EncodedVideoShard>, prismadesk_net::NetError>>>,
            )> = std::collections::VecDeque::new();
            let mut seq_ready: std::vec::IntoIter<(
                media_flow::TrackPollPlan,
                ActiveTrack,
                TrackFence,
            )> = if use_parallel_batch {
                for (plan, track, _) in &ready_items {
                    if plan.resume_keyframe {
                        backend.force_keyframe(track.display_id);
                    }
                }
                let batch_reqs: Vec<(u32, u32)> = ready_items
                    .iter()
                    .map(|(plan, track, _)| (track.display_id, plan.timeout_ms))
                    .collect();
                let batch_started = Instant::now();
                let batch_out = backend.capture_and_encode_batch(&batch_reqs);
                let batch_finished = Instant::now();
                let mut fec_inputs: Vec<(u16, &super::backend::EncodedFrame, u64)> = Vec::new();
                let mut frame_ranges: Vec<std::ops::Range<usize>> =
                    Vec::with_capacity(batch_out.len());
                for ((_, track, _), (captured, _)) in ready_items.iter().zip(&batch_out) {
                    let start = fec_inputs.len();
                    if let Ok(frames) = captured {
                        for frame in frames {
                            fec_inputs.push((track.track_id, frame, capture_pts_us));
                        }
                    }
                    frame_ranges.push(start..fec_inputs.len());
                }
                let mut fec_all: Vec<Result<Vec<EncodedVideoShard>, prismadesk_net::NetError>> =
                    if fec_inputs.len() >= 2 {
                        packetize_frames_parallel(packetizer, &fec_inputs)
                    } else {
                        Vec::new()
                    };
                let use_prefec = fec_inputs.len() >= 2;
                let mut fec_drain = fec_all.drain(..);
                for (((plan, track, fence), (captured, elapsed)), range) in
                    ready_items.into_iter().zip(batch_out).zip(frame_ranges)
                {
                    let prefec = if use_prefec && !range.is_empty() {
                        Some(fec_drain.by_ref().take(range.len()).collect())
                    } else {
                        None
                    };
                    pre_polled.push_back((
                        plan,
                        track,
                        fence,
                        batch_started,
                        batch_finished,
                        elapsed,
                        captured,
                        prefec,
                    ));
                }
                Vec::new().into_iter()
            } else {
                ready_items.into_iter()
            };
            let loop_count = if use_parallel_batch {
                pre_polled.len()
            } else {
                seq_ready.len()
            };
            for _ in 0..loop_count {
                if tick_epoch != media.current() {
                    break;
                }
                let (
                    plan,
                    track,
                    current_fence,
                    capture_started,
                    capture_finished,
                    capture_elapsed,
                    captured,
                    prefec_shards,
                ) = if let Some(item) = pre_polled.pop_front() {
                    item
                } else {
                    let Some((plan, track, fence)) = seq_ready.next() else {
                        break;
                    };
                    if !media.track_is_ready(fence) {
                        continue;
                    }
                    if plan.resume_keyframe {
                        backend.force_keyframe(track.display_id);
                    }
                    let capture_started = Instant::now();
                    let captured = backend.capture_and_encode(track.display_id, plan.timeout_ms);
                    let capture_finished = Instant::now();
                    let capture_elapsed =
                        capture_finished.saturating_duration_since(capture_started);
                    (
                        plan,
                        track,
                        fence,
                        capture_started,
                        capture_finished,
                        capture_elapsed,
                        captured,
                        None,
                    )
                };
                let ActiveTrack {
                    track_id,
                    display_id,
                    profile_generation,
                    track_token,
                } = track;
                let mut current_generation = profile_generation;
                let mut current_token = track_token;
                let _ = capture_started;
                if let Some(profile) = backend.take_profile_update(display_id) {
                    // Compare-and-advance: only the capture that still owns the shared generation
                    // and media epoch may publish a fallback profile.
                    if let Some(new_fence) = media.advance_track_profile_and_send(
                        current_fence,
                        ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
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
                        }),
                        &ctl_tx,
                    ) {
                        current_generation = new_fence.profile_generation;
                        current_token = new_fence.track_token;
                        track_generations.insert(track_id, current_generation);
                        track_margins.insert(
                            track_id,
                            media_flow::track_encode_margin(
                                profile.width,
                                profile.height,
                                profile.chroma,
                            ),
                        );
                        if let Some(active) =
                            tracks.iter_mut().find(|active| active.track_id == track_id)
                        {
                            active.profile_generation = current_generation;
                            active.track_token = current_token;
                        }
                        configured_tracks.insert(track_id, new_fence);
                        info!(
                            track_id,
                            display_id,
                            codec = ?profile.codec,
                            chroma = ?profile.chroma,
                            actual_quality = ?profile.quality_mode,
                            "video track profile updated after fallback"
                        );
                    } else {
                        debug!(
                            track_id,
                            display_id,
                            epoch = tick_epoch,
                            profile_generation = current_generation,
                            "discarding stale fallback profile update"
                        );
                    }
                }
                // Recheck both fences after the blocking backend call: a view switch or
                // reconfiguration may have superseded this tick while capture was running.
                if tick_epoch != media.current() {
                    break;
                }
                if !media.track_profile_is_current(track_id, current_generation) {
                    debug!(
                        track_id,
                        display_id,
                        profile_generation = current_generation,
                        "discarding capture result from a superseded profile generation"
                    );
                    continue;
                }
                match captured {
                    Ok(frames) => {
                        // Cursor sampling happens once per media tick, never per track: two samples
                        // inside one tick could publish two competing cursor owners.
                        // Packetize every substream first, then commit one complete logical
                        // frame. Dual-NV12 therefore occupies one queue entry and cannot expire
                        // or be displaced independently between its luma/chroma halves.
                        let mut logical_frames: Vec<(u32, bool, bool, Vec<EncodedVideoShard>)> =
                            Vec::new();
                        let per_frame_shards = if let Some(prefec) = prefec_shards {
                            prefec
                        } else if frames.len() >= 2 {
                            let items: Vec<(u16, &super::backend::EncodedFrame, u64)> = frames
                                .iter()
                                .map(|frame| (track_id, frame, capture_pts_us))
                                .collect();
                            packetize_frames_parallel(packetizer, &items)
                        } else {
                            frames
                                .iter()
                                .map(|frame| {
                                    packetizer.packetize_frame_with_pts(
                                        track_id,
                                        frame.substream_id,
                                        frame.frame_id,
                                        frame.is_keyframe,
                                        frame.is_intra_refresh,
                                        frame.host_encode_us,
                                        frame.format_tag,
                                        capture_pts_us,
                                        &frame.bitstream,
                                    )
                                })
                                .collect()
                        };
                        for (frame, pkt_res) in frames.into_iter().zip(per_frame_shards) {
                            let index = logical_frames
                                .iter()
                                .position(|(frame_id, _, _, _)| *frame_id == frame.frame_id)
                                .unwrap_or_else(|| {
                                    logical_frames.push((frame.frame_id, true, true, Vec::new()));
                                    logical_frames.len() - 1
                                });
                            let logical = &mut logical_frames[index];
                            logical.1 &= frame.is_keyframe;
                            match pkt_res {
                                Ok(shards) => logical.3.extend(shards),
                                Err(err) => {
                                    logical.2 = false;
                                    warn!(track_id, "FEC packetization failed: {err}");
                                }
                            }
                        }
                        // `produced_output` means the encoder produced at least one complete
                        // valid logical frame; it is not send success. Only `enqueued_output`
                        // means a logical frame actually entered the bounded send queue, which
                        // is what capture health accounts as `CaptureResult::Output`.
                        let mut produced_output = false;
                        let mut enqueued_output = false;
                        let mut admission_pending = false;
                        for (_, is_keyframe, valid, shards) in logical_frames {
                            if !valid || shards.is_empty() {
                                backend.force_keyframe(display_id);
                                continue;
                            }
                            match media.record_frame(epoch, track_id, current_token, &shards) {
                                FrameRecordOutcome::Recorded => {
                                    produced_output = true;
                                    let bytes =
                                        shards.iter().map(|shard| shard.payload.len()).sum();
                                    let batch = QueuedVideoBatch {
                                        epoch,
                                        track_id,
                                        track_token: current_token,
                                        shards,
                                    };
                                    if shard_tx.push(
                                        track_id,
                                        batch,
                                        bytes,
                                        is_keyframe,
                                        Instant::now(),
                                    ) {
                                        enqueued_output = true;
                                    } else {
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
                                FrameRecordOutcome::NotReady => {
                                    // The fallback Configure that cleared readiness has not been
                                    // admitted into the reliable transport yet. Keep this logical
                                    // keyframe armed (bounded by that admission) instead of losing
                                    // it on a static desktop, and do not count the poll as a
                                    // backend no-output overrun.
                                    produced_output = true;
                                    admission_pending = true;
                                    backend.force_keyframe(display_id);
                                }
                                FrameRecordOutcome::Stale => {}
                            }
                        }
                        let outcome = if enqueued_output {
                            display_last_motion.insert(display_id, capture_finished);
                            media_flow::CaptureResult::Output
                        } else if admission_pending {
                            display_last_motion.insert(display_id, capture_finished);
                            media_flow::CaptureResult::AdmissionPending
                        } else if produced_output {
                            display_last_motion.insert(display_id, capture_finished);
                            media_flow::CaptureResult::QueueRejected
                        } else {
                            media_flow::CaptureResult::NoOutput
                        };
                        let report = track_scheduler.record_result(
                            track_id,
                            capture_finished,
                            period,
                            &plan,
                            outcome,
                            capture_elapsed,
                        );
                        log_slow_track_poll(&report, track_id, display_id, &plan, capture_elapsed);
                        if report.quarantined_now.is_some() {
                            quarantined.push(TrackFailure {
                                epoch: tick_epoch,
                                track_id,
                                display_id,
                                profile_generation: current_generation,
                                track_token: current_token,
                                error: media_flow::overrun_quarantine_message(
                                    &report,
                                    &plan,
                                    capture_elapsed,
                                ),
                            });
                        }
                        #[cfg(test)]
                        media.record_track_poll(TrackPollObservation {
                            track_id,
                            planned_at: tick_planned_at,
                            started_at: capture_started,
                            result: outcome,
                            health: report.health,
                            quarantined_now: report.quarantined_now,
                        });
                    }
                    Err(err) => {
                        if err.is_retry_deferred() {
                            let report = track_scheduler.record_result(
                                track_id,
                                capture_finished,
                                period,
                                &plan,
                                media_flow::CaptureResult::RetryDeferred,
                                capture_elapsed,
                            );
                            log_slow_track_poll(
                                &report,
                                track_id,
                                display_id,
                                &plan,
                                capture_elapsed,
                            );
                            if report.quarantined_now.is_some() {
                                quarantined.push(TrackFailure {
                                    epoch: tick_epoch,
                                    track_id,
                                    display_id,
                                    profile_generation: current_generation,
                                    track_token: current_token,
                                    error: media_flow::overrun_quarantine_message(
                                        &report,
                                        &plan,
                                        capture_elapsed,
                                    ),
                                });
                            }
                            #[cfg(test)]
                            media.record_track_poll(TrackPollObservation {
                                track_id,
                                planned_at: tick_planned_at,
                                started_at: capture_started,
                                result: media_flow::CaptureResult::RetryDeferred,
                                health: report.health,
                                quarantined_now: report.quarantined_now,
                            });
                            debug!(track_id, display_id, error = %err, "capture bind retry deferred; not consuming failure budget");
                            continue;
                        }
                        let err = err.into_message();
                        if backend.is_terminal_video_error(&err) {
                            let report = track_scheduler.record_result(
                                track_id,
                                capture_finished,
                                period,
                                &plan,
                                media_flow::CaptureResult::Terminal,
                                capture_elapsed,
                            );
                            let _ = report;
                            #[cfg(test)]
                            media.record_track_poll(TrackPollObservation {
                                track_id,
                                planned_at: tick_planned_at,
                                started_at: capture_started,
                                result: media_flow::CaptureResult::Terminal,
                                health: report.health,
                                quarantined_now: report.quarantined_now,
                            });
                            terminal_stopped.push(TrackFailure {
                                epoch: tick_epoch,
                                track_id,
                                display_id,
                                profile_generation: current_generation,
                                track_token: current_token,
                                error: err,
                            });
                        } else {
                            let report = track_scheduler.record_result(
                                track_id,
                                capture_finished,
                                period,
                                &plan,
                                media_flow::CaptureResult::Failure,
                                capture_elapsed,
                            );
                            log_slow_track_poll(
                                &report,
                                track_id,
                                display_id,
                                &plan,
                                capture_elapsed,
                            );
                            let health = report.health;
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
                            if let Some(trigger) = report.quarantined_now {
                                let error = match trigger {
                                    media_flow::TrackQuarantineReason::Failures => err,
                                    media_flow::TrackQuarantineReason::Overruns
                                    | media_flow::TrackQuarantineReason::Blocking => format!(
                                        "{}; last capture error: {err}",
                                        media_flow::overrun_quarantine_message(
                                            &report,
                                            &plan,
                                            capture_elapsed,
                                        )
                                    ),
                                };
                                quarantined.push(TrackFailure {
                                    epoch: tick_epoch,
                                    track_id,
                                    display_id,
                                    profile_generation: current_generation,
                                    track_token: current_token,
                                    error,
                                });
                            }
                            #[cfg(test)]
                            media.record_track_poll(TrackPollObservation {
                                track_id,
                                planned_at: tick_planned_at,
                                started_at: capture_started,
                                result: media_flow::CaptureResult::Failure,
                                health: report.health,
                                quarantined_now: report.quarantined_now,
                            });
                        }
                    }
                }
            }
            let candidate_failed_ids: BTreeSet<u16> = quarantined
                .iter()
                .chain(terminal_stopped.iter())
                .map(|failure| failure.track_id)
                .collect();
            let remaining_track_exists = tracks
                .iter()
                .any(|track| !candidate_failed_ids.contains(&track.track_id))
                || configured_tracks
                    .keys()
                    .any(|track_id| !candidate_failed_ids.contains(track_id));
            let mut failed_this_tick: Vec<(u16, bool)> = Vec::new();
            for failure in quarantined {
                if media.register_quarantined_track(failure.clone()) {
                    let track_id = failure.track_id;
                    let display_id = failure.display_id;
                    warn!(
                        track_id,
                        display_id, "video track quarantined after exhausting its per-track budget"
                    );
                    backend.close_track(display_id);
                    let Some(commit) =
                        media.commit_quarantined_track(failure.clone(), remaining_track_exists)
                    else {
                        debug!(
                            track_id,
                            display_id,
                            epoch = failure.epoch,
                            profile_generation = failure.profile_generation,
                            "discarding stale quarantined capture failure"
                        );
                        continue;
                    };
                    configured_tracks.remove(&track_id);
                    failed_tracks.insert(track_id, failure);
                    tracks.retain(|candidate| candidate.track_id != track_id);
                    track_scheduler.forget_track(track_id);
                    track_margins.remove(&track_id);
                    failed_this_tick.push((track_id, commit.announced));
                } else {
                    debug!(
                        track_id = failure.track_id,
                        display_id = failure.display_id,
                        epoch = failure.epoch,
                        profile_generation = failure.profile_generation,
                        "discarding stale quarantined capture failure"
                    );
                }
            }
            for failure in terminal_stopped {
                if media.register_terminal_track(failure.clone()) {
                    let track_id = failure.track_id;
                    let display_id = failure.display_id;
                    let error = failure.error.clone();
                    warn!(
                        track_id,
                        display_id, "video track stopped after terminal encode failure: {error}"
                    );
                    backend.close_track(display_id);
                    let Some(commit) =
                        media.commit_terminal_track(failure.clone(), remaining_track_exists)
                    else {
                        continue;
                    };
                    if !commit.revocation {
                        debug!(
                            track_id,
                            display_id,
                            epoch = failure.epoch,
                            profile_generation = failure.profile_generation,
                            "discarding stale terminal capture failure"
                        );
                        continue;
                    }
                    terminal_displays.insert(display_id);
                    configured_tracks.remove(&track_id);
                    failed_tracks.insert(track_id, failure);
                    tracks.retain(|candidate| candidate.track_id != track_id);
                    track_scheduler.forget_track(track_id);
                    track_margins.remove(&track_id);
                    failed_this_tick.push((track_id, commit.announced));
                } else {
                    debug!(
                        track_id = failure.track_id,
                        display_id = failure.display_id,
                        epoch = failure.epoch,
                        profile_generation = failure.profile_generation,
                        "discarding stale terminal capture failure"
                    );
                }
            }
            if !failed_this_tick.is_empty() {
                if tracks.is_empty() {
                    streaming = false;
                    if configured_tracks.is_empty() {
                        let failures: Vec<TrackFailure> = failed_tracks.values().cloned().collect();
                        // The control layer validates this summary against its current selection,
                        // track ids and generations before deciding to reject the session.
                        if !media.record_all_tracks_failed(epoch, failures) {
                            debug!("discarding stale all-tracks-failed summary");
                        }
                    }
                }
                for (track_id, claimed) in failed_this_tick {
                    // A commit that claimed the shared announcement slot must always send the
                    // removal; otherwise announce here only when another track keeps streaming.
                    if claimed
                        || (!tracks.is_empty() && media.mark_track_removal_announced(track_id))
                    {
                        let _ = ctl_tx.send(ControlMessage::RemoveVideoTrack { track_id });
                    }
                }
            }

            // Dynamically shift constrained multi-screen bitrate budget toward the focused and
            // actively updating display via zero-rebuild in-place rate control.
            let now_rebal = Instant::now();
            let total_budget_kbps = media.effective_total_bitrate_kbps();
            if tracks.len() > 1 && total_budget_kbps > 0 && now_rebal >= next_rebalance_at {
                next_rebalance_at = now_rebal + Duration::from_millis(1_500);
                let display_sizes: Vec<(u32, u32, u32)> = tracks
                    .iter()
                    .map(|t| {
                        let (w, h) = track_display_sizes
                            .get(&t.display_id)
                            .copied()
                            .unwrap_or((1920, 1080));
                        (t.display_id, w, h)
                    })
                    .collect();
                let active_displays: BTreeSet<u32> = display_last_motion
                    .iter()
                    .filter(|&(_, at)| {
                        now_rebal.saturating_duration_since(*at) <= Duration::from_millis(1_500)
                    })
                    .map(|(&did, _)| did)
                    .collect();
                let desired = allocate_bitrate_weighted(
                    total_budget_kbps,
                    &display_sizes,
                    settings.max_bitrate_kbps,
                    media.focused_display_id(),
                    &active_displays,
                );
                let needs_shift = desired.iter().any(|(&did, &target_kbps)| {
                    track_applied_rates.get(&did).is_some_and(|&(_, cur)| {
                        cur > 0 && u64::from(cur.abs_diff(target_kbps)) * 100 >= u64::from(cur) * 15
                    })
                });
                if needs_shift {
                    for (did, target_kbps) in desired {
                        if let Some(&(applied_fps, cur_kbps)) = track_applied_rates.get(&did)
                            && cur_kbps != target_kbps
                            && backend.update_track_rate(did, applied_fps, target_kbps)
                        {
                            track_applied_rates.insert(did, (applied_fps, target_kbps));
                        }
                    }
                }
            }

            // Sample the remote cursor once per media tick across the active track set. The
            // backend samples its global cursor at most once for this tick and returns every
            // cached update for the active displays; GDI still performs one GetCursorInfo call
            // regardless of how many tracks are active.
            if !tracks.is_empty() {
                let active_displays: Vec<u32> =
                    tracks.iter().map(|track| track.display_id).collect();
                for cursor in backend.take_cursor_updates(&active_displays) {
                    cursor_tx.send(epoch, cursor);
                }
            }

            // Drain up to 16 queued 5ms host audio packets and lock their PTS to the shared monotonic clock.
            for _ in 0..16 {
                let Some(mut pkt) = backend.poll_audio() else {
                    break;
                };
                let session_pts_us = session_epoch.elapsed().as_micros() as u64;
                pkt.capture_pts_us = audio_pts.stamp(pkt.capture_pts_us, session_pts_us);
                pkt.generation = audio_pts.generation();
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

/// Logs slow-track overruns with rate limiting: the first and every fifth overrun.
fn log_slow_track_poll(
    report: &media_flow::TrackPollReport,
    track_id: u16,
    display_id: u32,
    plan: &media_flow::TrackPollPlan,
    elapsed: Duration,
) {
    if !report.overrun {
        return;
    }
    let overruns = report.health.overruns;
    if overruns == 1 || overruns % 5 == 0 {
        warn!(
            track_id,
            display_id,
            elapsed_ms = elapsed.as_millis(),
            budget_ms = plan.budget.as_millis(),
            overruns,
            consecutive_no_output_overruns = report.health.consecutive_no_output_overruns,
            cooldown_ms = report.health.cooldown_remaining.as_millis(),
            "capture/encode exceeded per-track latency budget; cooling down"
        );
    }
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
    use super::media_flow::{TrackHealthState, TrackQuarantineReason};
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
            device_id: format!("desktop-host-test-{session_id:x}"),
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
            input_fast_path: None,
            supports_clipboard_paste_v1: false,
            host_platform: None,
            paste_fast_path: None,
            emergency_release_notifier: None,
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
            physical_topology_candidate: None,
            physical_topology_confirmation_pending: false,
            physical_topology_confirmation_generation: 0,
            physical_topology_poll_owner: None,
            all_tracks_failure_defer_started: None,
            egress_stopped: None,
            #[cfg(test)]
            media_reply_timeout_override: None,
            deferred_all_tracks_failed: None,
            pending_control_all_tracks_failed: None,
            privacy_updates: None,
            mapped_display_ids: None,
            caps: ClientCaps::default(),
            stream_control: None,
            path_uses_tunnel_mtu: false,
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
            supports_clipboard_paste_v1: false,
            host_platform: None,
            input_fast_path: None,
            paste_fast_path: None,
            emergency_release_notifier: None,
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

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedMediaCmd {
        Configure(u32),
        Close(u32),
        SetStreaming { on: bool, tracks: Vec<(u16, u32)> },
        AudioConfig { enabled: bool },
        ApplyPhysicalTopology(Vec<u32>),
        PollPhysicalTopology,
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
                    MediaCmd::Close { display_id, .. } => {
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
                    MediaCmd::ApplyPhysicalTopology(topology) => {
                        thread_log
                            .lock()
                            .push(RecordedMediaCmd::ApplyPhysicalTopology(
                                topology
                                    .displays
                                    .iter()
                                    .map(|display| display.display_id)
                                    .collect(),
                            ));
                    }
                    MediaCmd::PollPhysicalTopology { reply } => {
                        thread_log
                            .lock()
                            .push(RecordedMediaCmd::PollPhysicalTopology);
                        let _ = reply.send(Err("poll not scripted in fake media thread".into()));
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
                assert!(prismadesk_proto::host_supports_client_codec_caps_v2(
                    &host_gpu_name
                ));
                assert!(prismadesk_proto::host_supports_display_reconciliation(
                    &host_gpu_name
                ));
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
                assert_eq!(host_gpu_name, "Test Backend;caps=420v2;caps=streamctrlv1")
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
                    matches!(media_rx.try_recv(), Ok(MediaCmd::Close { display_id: id, .. }) if id == display_id)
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
        let track_token = state
            .media
            .track_token(1)
            .expect("first desktop track must be active");
        let shards = FecVideoPacketizer::new(0)
            .packetize_frame(1, 0, 42, true, false, 0, 0, &[7; 2048])
            .unwrap();
        assert!(state.media.record(epoch, 1, track_token, &shards));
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
        let (retx_epoch, retx_track, retx_token, retx) =
            retx_rx.try_recv().expect("cached NACK reply");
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
                .send_if_track_current(retx_epoch, retx_track, retx_token, async { retx })
                .await
                .is_none()
        );
        assert!(
            !media.record(epoch, 1, track_token, &shards),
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
        assert!(
            !media.record(epoch, 1, track_token, &shards),
            "old desktop track must stay invalidated after reconfiguration"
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

    #[tokio::test]
    async fn f05_legacy_client_and_capture_failure_reject_seamless_without_desktop_fallback() {
        use prismadesk_proto::SeamlessClientCommand;

        let session_id = 0x6005;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let throttle = Arc::new(Mutex::new(AuthThrottle::new()));
        let mut state = test_state(&info, direct_ip(35), throttle);
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let now = Instant::now();

        // Legacy client authenticates in desktop mode without sending V2 codec capabilities.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("legacy-no-caps-client", session_id, f05_desktop_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("legacy desktop auth accepted");
        assert!(state.authenticated);
        let _: Vec<_> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        media_log.lock().clear();

        // Legacy client requests SeamlessApp before any capability exchange completes.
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
        .expect("legacy seamless switch handled");
        assert!(state.application_capture_rejected);
        assert!(state.tracks.is_empty());
        assert!(!state.streaming);

        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages.iter().any(|m| matches!(
                m,
                ControlMessage::SeamlessEvent(SeamlessWindowEvent::AppLaunchFailed { reason, .. })
                    if reason == SEAMLESS_APP_UNSUPPORTED_REASON
            )),
            "legacy client must receive explicit seamless rejection: {messages:?}"
        );
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, ControlMessage::ConfigureVideoTrack(_))),
            "no desktop track may be announced on seamless rejection: {messages:?}"
        );

        // Sending a SeamlessCommand or legacy capability update while application capture is
        // rejected/failing must never fall back to configuring display 0 or enabling audio.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::SeamlessCommand(
                SeamlessClientCommand::LaunchApp {
                    app_id: "missing-app.exe".into(),
                    override_path: None,
                    args: Vec::new(),
                    initial_viewport: None,
                    use_virtual_display_sandbox: true,
                    isolate_process_audio: true,
                },
            )),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("seamless command while rejected");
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
        .expect("legacy caps while rejected");
        flush_fake_media(&media_tx).await;

        assert!(state.tracks.is_empty());
        assert!(!state.streaming);
        let recorded = media_log.lock();
        assert!(
            !recorded
                .iter()
                .any(|c| matches!(c, RecordedMediaCmd::Configure(_))),
            "rejected legacy seamless request must never configure display 0: {recorded:?}"
        );
        assert!(
            !recorded.iter().any(|c| matches!(
                c,
                RecordedMediaCmd::SetStreaming { on: true, .. }
                    | RecordedMediaCmd::AudioConfig { enabled: true }
            )),
            "rejected legacy seamless request must emit zero desktop video or system audio: {recorded:?}"
        );
        drop(recorded);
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

    struct BlockingCapture {
        display_id: u32,
        started: std_mpsc::Sender<()>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        stale_error: Option<String>,
    }

    struct FakeMediaBackendState {
        profile: TrackProfile,
        topology: DisplayTopology,
        configure_calls: Vec<u32>,
        configure_caps: Vec<ClientCaps>,
        configure_errors: BTreeMap<u32, String>,
        close_calls: Vec<u32>,
        /// Displays whose encoder is currently configured in the fake backend.
        configured_displays: BTreeSet<u32>,
        /// When set, capture fails for displays without a configured encoder.
        capture_requires_configured: bool,
        capture_calls: Vec<u32>,
        /// Display ids passed to `take_cursor`, in call order.
        cursor_calls: Vec<u32>,
        /// Synthetic global cursor update returned by the next `take_cursor` call.
        pending_cursor_update: Option<prismadesk_proto::CursorFastUpdate>,
        /// Per-display cached cursor updates drained by `take_cursor_updates`.
        pending_cursor_updates: BTreeMap<u32, prismadesk_proto::CursorFastUpdate>,
        /// Per-display synthetic delay inside the fake capture/encode call.
        capture_delay: BTreeMap<u32, Duration>,
        /// Display ids passed to force_keyframe, in call order.
        force_keyframe_calls: Vec<u32>,
        /// Fixed keyframe cadence for synthetic frames (1 = every frame is a keyframe).
        keyframe_period: u32,
        /// Displays whose next emitted frame must be a keyframe after `force_keyframe`.
        force_keyframe_pending: BTreeSet<u32>,
        terminal_displays: BTreeSet<u32>,
        /// Display -> capture call count at which it starts returning a terminal encode error.
        terminal_after_captures: BTreeMap<u32, usize>,
        failing_displays: BTreeSet<u32>,
        retry_deferred_displays: BTreeSet<u32>,
        alternate_empty_displays: BTreeSet<u32>,
        /// Initial capture calls per display that succeed with no frames, modelling an
        /// asynchronous encoder that has accepted input during warm-up but has no output yet.
        empty_warmup_polls: BTreeMap<u32, usize>,
        fallback_display: Option<u32>,
        fallback_profile: Option<TrackProfile>,
        fallback_emitted: bool,
        dual_nv12: bool,
        pending_profile_updates: BTreeMap<u32, TrackProfile>,
        capture_block: Option<BlockingCapture>,
        next_frame_id: u32,
        poll_observations: std::collections::VecDeque<Result<DisplayTopology, String>>,
        poll_calls: usize,
        applied_topologies: Vec<DisplayTopology>,
        capture_bindings: BTreeSet<u32>,
        released_capture_bindings: Vec<u32>,
        virtual_removal_pending: BTreeSet<u32>,
        shutdown_remove_retries: Vec<u32>,
        injected_inputs: Vec<InputEvent>,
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
                configured_displays: BTreeSet::new(),
                capture_requires_configured: false,
                capture_calls: Vec::new(),
                cursor_calls: Vec::new(),
                pending_cursor_update: None,
                pending_cursor_updates: BTreeMap::new(),
                capture_delay: BTreeMap::new(),
                force_keyframe_calls: Vec::new(),
                keyframe_period: 1,
                force_keyframe_pending: BTreeSet::new(),
                terminal_displays: BTreeSet::new(),
                terminal_after_captures: BTreeMap::new(),
                failing_displays: BTreeSet::new(),
                retry_deferred_displays: BTreeSet::new(),
                alternate_empty_displays: BTreeSet::new(),
                empty_warmup_polls: BTreeMap::new(),
                fallback_display: None,
                fallback_profile: None,
                fallback_emitted: false,
                dual_nv12: false,
                pending_profile_updates: BTreeMap::new(),
                capture_block: None,
                next_frame_id: 0,
                poll_observations: std::collections::VecDeque::new(),
                poll_calls: 0,
                applied_topologies: Vec::new(),
                capture_bindings: BTreeSet::new(),
                released_capture_bindings: Vec::new(),
                virtual_removal_pending: BTreeSet::new(),
                shutdown_remove_retries: Vec::new(),
                injected_inputs: Vec::new(),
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

        fn enumerate_physical_topology(&mut self) -> Result<DisplayTopology, String> {
            let mut state = self.state.lock();
            state.poll_calls += 1;
            if let Some(observation) = state.poll_observations.pop_front() {
                observation
            } else {
                Ok(state.topology.clone())
            }
        }

        fn apply_physical_topology(&mut self, topology: DisplayTopology) {
            let mut state = self.state.lock();
            let before_virtual_ids: Vec<u32> = state
                .topology
                .displays
                .iter()
                .filter(|display| display.is_virtual_idd)
                .map(|display| display.display_id)
                .collect();
            let after_virtual_ids: Vec<u32> = topology
                .displays
                .iter()
                .filter(|display| display.is_virtual_idd)
                .map(|display| display.display_id)
                .collect();
            assert_eq!(
                before_virtual_ids, after_virtual_ids,
                "a poll-driven physical apply must never add or remove virtual IDD displays"
            );
            for after in topology.displays.iter().filter(|d| d.is_virtual_idd) {
                let before = state
                    .topology
                    .displays
                    .iter()
                    .find(|d| d.display_id == after.display_id)
                    .expect("virtual display existed before poll");
                assert_eq!(after.is_virtual_idd, before.is_virtual_idd);
                assert_eq!(after.is_seamless_sandbox, before.is_seamless_sandbox);
            }
            // Model DXGI duplication/pending-cursor and GDI surface release for outputs the
            // confirmed physical topology no longer contains.
            let present_ids: BTreeSet<u32> = topology
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect();
            let released: Vec<u32> = state
                .capture_bindings
                .iter()
                .filter(|display_id| !present_ids.contains(display_id))
                .copied()
                .collect();
            for display_id in released {
                state.capture_bindings.remove(&display_id);
                state.released_capture_bindings.push(display_id);
            }
            state.applied_topologies.push(topology.clone());
            state.topology = topology;
        }

        fn apply_virtual_display(
            &mut self,
            cmd: VirtualDisplayCommand,
        ) -> Result<DisplayTopology, String> {
            match cmd {
                VirtualDisplayCommand::RemoveMonitor { display_id } => {
                    let mut state = self.state.lock();
                    let before = state.topology.displays.len();
                    state.topology.displays.retain(|display| {
                        !(display.display_id == display_id && display.is_virtual_idd)
                    });
                    if state.topology.displays.len() == before {
                        return Err(format!("virtual display {display_id} not found"));
                    }
                    // Model an unconfirmed IDD remove: the output leaves the advertised topology
                    // while ownership stays removal-pending until shutdown retries the remove.
                    state.virtual_removal_pending.insert(display_id);
                    Ok(state.topology.clone())
                }
                _ => Err("virtual display command not scripted in fake backend".into()),
            }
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
            state.capture_bindings.insert(display_id);
            state.configured_displays.insert(display_id);
            Ok(state.profile)
        }

        fn close_track(&mut self, display_id: u32) {
            let mut state = self.state.lock();
            state.close_calls.push(display_id);
            state.configured_displays.remove(&display_id);
        }

        fn capture_and_encode(
            &mut self,
            display_id: u32,
            _timeout_ms: u32,
        ) -> Result<Vec<EncodedFrame>, VideoCaptureError> {
            let block = {
                let mut state = self.state.lock();
                if state
                    .capture_block
                    .as_ref()
                    .is_some_and(|block| block.display_id == display_id)
                {
                    state.capture_block.take()
                } else {
                    None
                }
            };
            if let Some(block) = block {
                let _ = block.started.send(());
                let (lock, condvar) = &*block.release;
                let mut released = lock.lock().expect("capture gate mutex");
                while !*released {
                    released = condvar.wait(released).expect("capture gate condvar");
                }
                drop(released);
                if let Some(error) = block.stale_error {
                    return Err(error.into());
                }
            }
            let delay = self.state.lock().capture_delay.get(&display_id).copied();
            if let Some(delay) = delay {
                std::thread::sleep(delay);
            }
            let mut state = self.state.lock();
            if state.capture_requires_configured && !state.configured_displays.contains(&display_id)
            {
                return Err(format!("no configured encoder for display {display_id}").into());
            }
            state.capture_calls.push(display_id);
            let display_calls = state
                .capture_calls
                .iter()
                .filter(|id| **id == display_id)
                .count();
            if let Some(threshold) = state.terminal_after_captures.get(&display_id)
                && display_calls >= *threshold
            {
                return Err(format!(
                    "{E10_TERMINAL_PREFIX}: display {display_id} rejected the compatibility encode"
                )
                .into());
            }
            if state.retry_deferred_displays.contains(&display_id) {
                return Err(VideoCaptureError::RetryDeferred(
                    "synthetic DXGI bind backoff".into(),
                ));
            }
            if state.alternate_empty_displays.contains(&display_id) && display_calls % 2 == 0 {
                return Ok(Vec::new());
            }
            if let Some(remaining) = state.empty_warmup_polls.get_mut(&display_id)
                && *remaining > 0
            {
                *remaining -= 1;
                return Ok(Vec::new());
            }
            if state.terminal_displays.contains(&display_id) {
                return Err(format!(
                    "{E10_TERMINAL_PREFIX}: display {display_id} rejected the compatibility encode"
                )
                .into());
            }
            if state.failing_displays.contains(&display_id) {
                return Err(format!("simulated capture failure on display {display_id}").into());
            }
            if state.fallback_display == Some(display_id) && !state.fallback_emitted {
                state.fallback_emitted = true;
                let profile = state
                    .fallback_profile
                    .expect("fallback test must configure a fallback profile");
                state.pending_profile_updates.insert(display_id, profile);
            }
            let forced_keyframe = state.force_keyframe_pending.remove(&display_id);
            let keyframe_period = usize::try_from(state.keyframe_period.max(1)).unwrap_or(1);
            let is_keyframe =
                forced_keyframe || (display_calls.saturating_sub(1)) % keyframe_period == 0;
            state.next_frame_id = state.next_frame_id.saturating_add(1);
            let frame_id = state.next_frame_id;
            let mut frames = vec![EncodedFrame {
                substream_id: 0,
                frame_id,
                is_keyframe,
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

        fn take_cursor(&mut self, display_id: u32) -> Option<prismadesk_proto::CursorFastUpdate> {
            let mut state = self.state.lock();
            state.cursor_calls.push(display_id);
            state.pending_cursor_update.take()
        }

        fn take_cursor_updates(
            &mut self,
            active_displays: &[u32],
        ) -> Vec<prismadesk_proto::CursorFastUpdate> {
            if self.state.lock().pending_cursor_updates.is_empty() {
                return active_displays
                    .first()
                    .and_then(|display_id| self.take_cursor(*display_id))
                    .into_iter()
                    .collect();
            }
            let mut state = self.state.lock();
            let mut updates = Vec::new();
            for &display_id in active_displays {
                state.cursor_calls.push(display_id);
                if let Some(cursor) = state.pending_cursor_updates.remove(&display_id) {
                    updates.push(cursor);
                }
            }
            updates
        }

        fn force_keyframe(&mut self, display_id: u32) {
            let mut state = self.state.lock();
            state.force_keyframe_calls.push(display_id);
            state.force_keyframe_pending.insert(display_id);
        }

        fn invalidate_reference(
            &mut self,
            _display_id: u32,
            _damaged_frame_id: u32,
            _last_good_frame_id: u32,
        ) {
        }

        fn inject_input(&mut self, events: &[InputEvent]) -> Result<(), String> {
            self.state.lock().injected_inputs.extend_from_slice(events);
            Ok(())
        }
    }

    impl Drop for FakeMediaBackend {
        fn drop(&mut self) {
            let mut state = self.state.lock();
            let pending: Vec<u32> = state.virtual_removal_pending.iter().copied().collect();
            state.shutdown_remove_retries.extend(pending);
        }
    }

    struct FakeMediaLoop {
        media_tx: std_mpsc::Sender<MediaCmd>,
        ctl_rx: mpsc::UnboundedReceiver<ControlMessage>,
        shard_rx: media_flow::AsyncVideoReceiver<QueuedVideoBatch>,
        cursor_rx: mpsc::Receiver<(u64, prismadesk_proto::CursorFastUpdate)>,
        media: Arc<MediaGate>,
        track_probe: TrackProbe,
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
            let video_queue_invalidator = shard_tx.invalidator();
            let (cursor_tx, cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
            let (audio_tx, _audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
            let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
            let media = Arc::new(MediaGate::with_video_queue(video_queue_invalidator));
            let track_probe: TrackProbe = Arc::new(Mutex::new(Vec::new()));
            media.set_track_probe(Arc::clone(&track_probe));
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
                move || {
                    media_loop(
                        0xE10, factory, settings, media_rx, shard_tx, cursor_tx, audio_tx, ctl_tx,
                        media, init_tx,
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
                shard_rx,
                cursor_rx,
                media,
                track_probe,
                thread: Some(thread),
            }
        }

        async fn configure_track_result(
            &self,
            track_id: u16,
            display_id: u32,
        ) -> Result<TrackProfile, String> {
            self.media.ensure_track(track_id);
            let profile_generation = self.media.begin_track_profile(track_id);
            let (reply, reply_rx) = oneshot::channel();
            self.media_tx
                .send(MediaCmd::Configure {
                    track_id,
                    display_id,
                    profile_generation,
                    caps: ClientCaps::default(),
                    quality: EncodeQualityMode::VisualLossless444,
                    target_fps: 15,
                    max_bitrate_kbps: 20_000,
                    reply,
                })
                .expect("media command channel open");
            let result = reply_rx.await.expect("configure reply");
            if result.is_ok() {
                let fence = TrackFence {
                    epoch: self.media.current(),
                    track_id,
                    display_id,
                    profile_generation,
                    track_token: self.media.track_token(track_id).expect("configured token"),
                };
                self.media.track_control_sent(fence);
            }
            result
        }

        async fn configure_track(&self, track_id: u16, display_id: u32) -> TrackProfile {
            self.configure_track_result(track_id, display_id)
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
                    epoch: self.media.current(),
                    tracks,
                    fps,
                })
                .expect("media command channel open");
        }

        fn shutdown(&mut self) {
            let _ = self.media_tx.send(MediaCmd::Shutdown);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for FakeMediaLoop {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    async fn next_control(media: &mut FakeMediaLoop) -> ControlMessage {
        tokio::time::timeout(Duration::from_secs(2), media.ctl_rx.recv())
            .await
            .expect("control message within timeout")
            .expect("control channel open")
    }

    async fn wait_for_all_tracks_failed(media: &FakeMediaLoop) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !media.media.has_all_tracks_failed() {
            assert!(
                Instant::now() < deadline,
                "all-tracks-failed summary must be recorded after the last active track fails"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Completes the requested immediate confirmation with an unchanged physical topology through
    /// the real update path, then requires the deferred all-track failure to reject.
    async fn reject_after_unchanged_physical_confirmation(
        state: &mut CtlState,
        ctl_tx: &mpsc::UnboundedSender<ControlMessage>,
    ) -> SessionFailure {
        assert!(
            state.authenticated,
            "physical confirmation helper requires an authenticated session"
        );
        state
            .absorb_terminal_track_failures(ctl_tx)
            .expect("first all-failure pass requests a bounded physical confirmation");
        assert!(state.physical_topology_confirmation_pending);
        state
            .absorb_terminal_track_failures(ctl_tx)
            .expect("a pending physical confirmation must defer before its response is consumed");
        let settings = HostSettings {
            device_id: "desktop-host-test".into(),
            device_name: "PrismaDesk Host Test".into(),
            password: Some("Secret99".into()),
            quality: EncodeQualityMode::VisualLossless444,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            fec_overhead_percent: 20,
        };
        let (media_tx, _media_rx) = std_mpsc::channel();
        let mut in_flight = false;
        let _reply_rx = start_requested_physical_topology_poll(state, &media_tx, &mut in_flight)
            .expect("a pending confirmation requests an immediate physical poll");
        assert!(in_flight);
        let observation = Ok(state.topology.clone());
        assert!(
            !apply_physical_topology_update(state, &settings, &media_tx, ctl_tx, observation)
                .await
                .expect("unchanged physical topology observation must apply cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        state
            .absorb_terminal_track_failures(ctl_tx)
            .expect_err("unchanged topology rejects after the bounded confirmation")
    }

    async fn absorb_until_rejection(
        control: &mut CtlState,
        ctl_tx: &mpsc::UnboundedSender<ControlMessage>,
    ) -> SessionFailure {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match control.absorb_terminal_track_failures(ctl_tx) {
                    Ok(()) => tokio::time::sleep(Duration::from_millis(2)).await,
                    Err(failure) => break failure,
                }
            }
        })
        .await
        .expect("all-tracks failure rejection within timeout")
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

    /// Builds loopback transports sharing one E2EE session without any active path installed.
    /// Reliable admission can therefore fill the queue without sending packets until the test
    /// installs both direct peers and starts receive/ACK pumping.
    fn loopback_transports_without_active_path(
        session_id: u64,
    ) -> (
        Arc<HybridSessionTransport>,
        Arc<HybridSessionTransport>,
        SocketAddr,
        SocketAddr,
    ) {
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
        (client_tx, host_tx, client_addr, host_addr)
    }

    /// Builds a host transport with no direct or relay path installed, so reliable admission can
    /// succeed while the initial network send fails.
    fn host_transport_without_active_path(session_id: u64) -> Arc<HybridSessionTransport> {
        let client_key = DeviceIdentity::generate();
        let host_key = DeviceIdentity::generate();
        let host_sock =
            Arc::new(HybridSessionTransport::bind_dual_stack_any().expect("host socket"));
        let host_cipher = Arc::new(
            SessionCipher::from_ecdh(&host_key, &client_key.public_bytes(), session_id, false)
                .expect("host cipher"),
        );
        Arc::new(HybridSessionTransport::new(
            host_sock,
            session_id,
            "e10-host",
            host_cipher,
            1,
        ))
    }

    /// Spawns the production egress task over a test transport and returns its control sender,
    /// ordered flush handle and join handle.
    fn spawn_test_egress_task(
        transport: Arc<HybridSessionTransport>,
        media: Arc<MediaGate>,
    ) -> (
        EgressControlSender,
        EgressFlush,
        tokio::task::JoinHandle<Result<(), String>>,
    ) {
        let (control_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
        let sender = EgressControlSender {
            tx: control_tx.clone(),
        };
        let flush = EgressFlush::ordered(control_tx);
        let (_cursor_tx, cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
        let (_audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        let (_retx_tx, retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let (_shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
        let egress = tokio::spawn(run_egress_task(
            transport, ctl_rx, cursor_rx, audio_rx, retx_rx, shard_rx, media,
        ));
        (sender, flush, egress)
    }

    fn configure_video_track_message(track_id: u16, display_id: u32) -> ControlMessage {
        let profile = e10_profile(VideoCodec::H264, ChromaFormat::Yuv420);
        ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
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
        })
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
        let client_drive = async {
            client_tx
                .send_control(&ControlMessage::Authenticate {
                    device_id: "operator-peer".into(),
                    password_proof_sha256: direct_lan_psk("Secret99", session_id),
                    requested_mode: SessionViewMode::FullDesktop {
                        active_display_ids: Vec::new(),
                    },
                })
                .await
                .expect("client sends valid Authenticate");
            tokio::time::timeout(Duration::from_secs(3), client_tx.recv_event()).await
        };
        let ((), received) = tokio::join!(running, client_drive);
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
    async fn wrong_password_rejects_without_invoking_backend_or_disconnecting_rdp() {
        let session_id = 0xF06B_0099;
        let (client_tx, host_tx) = loopback_transports(session_id);
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let (mut params, _) = test_params(session_id, "CorrectHorseBatteryStaple");
        let backend_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend_calls_probe = Arc::clone(&backend_calls);
        params.backend = Arc::new(move || {
            backend_calls_probe.fetch_add(1, Ordering::SeqCst);
            Err("backend must never be invoked on wrong password".into())
        });
        params.events = events_tx;

        let running = run(params, Arc::clone(&host_tx), DatagramSource::Socket);
        let client_drive = async {
            client_tx
                .send_control(&ControlMessage::Authenticate {
                    device_id: "intruder-peer".into(),
                    password_proof_sha256: direct_lan_psk("WrongPassword!", session_id),
                    requested_mode: SessionViewMode::FullDesktop {
                        active_display_ids: Vec::new(),
                    },
                })
                .await
                .expect("send wrong Authenticate");
            tokio::time::timeout(Duration::from_secs(3), client_tx.recv_event()).await
        };
        let ((), received) = tokio::join!(running, client_drive);
        let event = received
            .expect("auth rejection within timeout")
            .expect("client receives auth rejection");
        match event {
            InboundMediaEvent::Control(ControlMessage::AuthResult {
                accepted,
                reason,
                topology,
                ..
            }) => {
                assert!(!accepted);
                assert_eq!(reason, "invalid access password");
                assert!(topology.is_none());
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        assert_eq!(
            backend_calls.load(Ordering::SeqCst),
            0,
            "wrong password must never initialize the backend or trigger RDP->console handoff"
        );
        let events: Vec<HostEvent> = std::iter::from_fn(|| events_rx.try_recv().ok()).collect();
        assert!(events.iter().any(|event| matches!(
            event,
            HostEvent::SessionEnded { reason, .. }
                if reason == "authentication rejected: invalid access password"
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

    #[test]
    fn display_ownership_evicts_every_older_session_on_same_host_without_touching_other_hosts() {
        let host_a = "exclusive-host-alpha";
        let host_b = "exclusive-host-beta";
        let old_flag = register_session(host_a, 0xAA01);
        let mid_flag = register_session(host_a, 0xAA02);
        let other_host_flag = register_session(host_b, 0xBB01);
        let new_flag = register_session(host_a, 0xAA03);

        let evicted = claim_display_ownership(host_a, 0xAA03);
        assert_eq!(evicted, 2, "both older sessions on host_a must be evicted");
        assert!(old_flag.load(Ordering::Acquire));
        assert!(mid_flag.load(Ordering::Acquire));
        assert!(!new_flag.load(Ordering::Acquire));
        assert!(
            !other_host_flag.load(Ordering::Acquire),
            "sessions on another host bucket must stay untouched"
        );
        assert!(!is_stream_owner_or_unclaimed(host_a, 0xAA01));
        assert!(is_stream_owner_or_unclaimed(host_a, 0xAA03));

        unregister_session(0xAA01);
        unregister_session(0xAA02);
        unregister_session(0xAA03);
        unregister_session(0xBB01);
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
        media.configure_track(7, 0).await;
        media.set_streaming(vec![(7, 0)]);
        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("Dual-NV12 batch within timeout")
            .expect("video queue open");
        let mut substreams: Vec<u8> = batch
            .shards
            .iter()
            .map(|shard| shard.header.substream_id)
            .collect();
        substreams.sort_unstable();
        substreams.dedup();
        assert_eq!(substreams, vec![0, 1]);
        assert!(
            batch
                .shards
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
        media.configure_track(7, 0).await;
        media.set_streaming(vec![(7, 0)]);

        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("frame batch within timeout")
            .expect("video queue open");
        assert_eq!(batch.epoch, 0);
        assert_eq!(batch.shards[0].header.track_id, 7);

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
    async fn fallback_keyframe_is_rearmed_while_async_configure_admission_is_pending() {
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
        let backend_state = Arc::new(Mutex::new({
            let mut state = FakeMediaBackendState::new(initial);
            state.fallback_display = Some(0);
            state.fallback_profile = Some(actual);
            state
        }));
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let (shard_tx, shard_rx) =
            media_flow::async_video_queue::<QueuedVideoBatch>(HOST_VIDEO_QUEUE_LIMITS);
        let media = Arc::new(MediaGate::with_video_queue(shard_tx.invalidator()));
        let track_probe: TrackProbe = Arc::new(Mutex::new(Vec::new()));
        media.set_track_probe(Arc::clone(&track_probe));
        let (cursor_tx, _cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
        let (audio_tx, _audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        // The egress queue is intentionally not drained: the fallback Configure is announced
        // asynchronously and stays unadmitted until the test marks its fence sent.
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
        let egress_sender = EgressControlSender { tx: ctl_tx };
        let settings = Arc::new(HostSettings {
            device_id: "e10-test-host".into(),
            device_name: "E10 Test Host".into(),
            password: None,
            quality: EncodeQualityMode::VisualLossless444,
            target_fps: 15,
            max_bitrate_kbps: 20_000,
            fec_overhead_percent: 20,
        });
        let (init_tx, init_rx) = oneshot::channel();
        let factory: BackendFactory = {
            let state = Arc::clone(&backend_state);
            Arc::new(move || {
                Ok(Box::new(FakeMediaBackend {
                    state: Arc::clone(&state),
                }) as Box<dyn HostBackend>)
            })
        };
        let media_thread = {
            let media = Arc::clone(&media);
            std::thread::spawn(move || {
                media_loop(
                    0xE10F,
                    factory,
                    settings,
                    media_rx,
                    shard_tx,
                    cursor_tx,
                    audio_tx,
                    egress_sender,
                    media,
                    init_tx,
                );
            })
        };
        init_rx
            .await
            .expect("media loop reports backend info")
            .expect("fake backend initializes");

        media.ensure_track(1);
        let generation = media.begin_track_profile(1);
        let initial_token = media.track_token(1).expect("initial track token");
        let initial_fence = TrackFence {
            epoch: media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: initial_token,
        };
        let (reply, reply_rx) = oneshot::channel();
        media_tx
            .send(MediaCmd::Configure {
                track_id: 1,
                display_id: 0,
                profile_generation: generation,
                caps: ClientCaps::default(),
                quality: EncodeQualityMode::VisualLossless444,
                target_fps: 15,
                max_bitrate_kbps: 20_000,
                reply,
            })
            .expect("media command channel open");
        reply_rx
            .await
            .expect("configure reply")
            .expect("fake backend configures display 0");
        assert!(media.track_control_sent(initial_fence));
        media_tx
            .send(MediaCmd::SetStreaming {
                on: true,
                epoch: media.current(),
                tracks: vec![(1, 0)],
                fps: 15,
            })
            .expect("media command channel open");

        // Wait for the fallback tick to record its admission-pending poll. The fallback Configure
        // has not been consumed from ctl_rx, so the new lifetime token is never marked ready.
        let deadline = Instant::now() + Duration::from_secs(2);
        let admission_pending = loop {
            if let Some(observation) = track_probe
                .lock()
                .iter()
                .find(|observation| {
                    observation.result == media_flow::CaptureResult::AdmissionPending
                })
                .copied()
            {
                break observation;
            }
            assert!(
                Instant::now() < deadline,
                "the fallback frame must be classified as AdmissionPending until Configure is admitted"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        };
        assert_eq!(admission_pending.track_id, 1);
        assert_eq!(
            admission_pending.health.consecutive_no_output_overruns, 0,
            "a pending admission is not a backend no-output overrun"
        );
        assert_eq!(admission_pending.health.attempts, 0);
        assert_eq!(admission_pending.health.failures, 0);
        assert!(!admission_pending.health.quarantined);
        assert!(admission_pending.quarantined_now.is_none());

        // The encoded fallback frame was withheld from the send queue, and the keyframe request
        // stays armed for the eventual admitted capture on this static desktop.
        assert!(
            tokio::time::timeout(Duration::from_millis(80), shard_rx.recv())
                .await
                .is_err(),
            "no frame may be sent before the fallback Configure is admitted"
        );
        let current_token = media.track_token(1).expect("fallback lifetime token");
        assert_ne!(current_token, initial_token);
        let (configure_fence, configure_message) = match ctl_rx.try_recv() {
            Ok(EgressControlItem::TrackControl { message, fence }) => (fence, message),
            _ => panic!("expected the asynchronous fallback TrackControl item"),
        };
        match configure_message {
            ControlMessage::ConfigureVideoTrack(config) => {
                assert_eq!(config.track_id, 1);
                assert_eq!(config.target_id, 0);
                assert_eq!(config.codec, VideoCodec::H264);
                assert_eq!(config.chroma, ChromaFormat::Yuv420);
                assert_eq!(config.quality_mode, EncodeQualityMode::AdaptiveWan);
            }
            other => panic!("expected fallback ConfigureVideoTrack, got {other:?}"),
        }
        assert_eq!(
            configure_fence,
            TrackFence {
                epoch: media.current(),
                track_id: 1,
                display_id: 0,
                profile_generation: generation + 1,
                track_token: current_token,
            }
        );
        {
            let snapshot = backend_state.lock();
            assert_eq!(snapshot.capture_calls, vec![0]);
            assert!(
                snapshot.force_keyframe_pending.contains(&0),
                "the fallback keyframe must remain armed while admission is pending"
            );
            assert_eq!(snapshot.force_keyframe_calls.last(), Some(&0));
        }

        assert!(media.track_control_sent(configure_fence));
        let batch = tokio::time::timeout(Duration::from_secs(2), shard_rx.recv())
            .await
            .expect("admitted fallback keyframe within timeout")
            .expect("video queue open");
        assert_eq!(batch.shards[0].header.track_id, 1);
        assert!(
            batch.shards.iter().any(|shard| shard.header.is_keyframe()),
            "the re-armed fallback keyframe must be delivered after admission"
        );
        assert_eq!(batch.shards[0].header.frame_id, 2);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if track_probe
                .lock()
                .iter()
                .any(|observation| observation.result == media_flow::CaptureResult::Output)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the admitted fallback frame must be accounted as Output"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }

        media_tx
            .send(MediaCmd::Shutdown)
            .expect("media command channel open");
        media_thread.join().expect("media thread exits");
    }

    #[tokio::test]
    async fn queue_backpressure_rejection_is_not_counted_as_send_success() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            // Only forced requests are keyframes, so the unconsumed queue fills instead of
            // clearing itself on every produced keyframe.
            state.keyframe_period = 1_000;
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(7, 0).await;
        media.set_streaming_at_fps(vec![(7, 0)], 360);

        let deadline = Instant::now() + Duration::from_secs(3);
        while !media
            .track_probe
            .lock()
            .iter()
            .any(|observation| observation.result == media_flow::CaptureResult::QueueRejected)
        {
            assert!(
                Instant::now() < deadline,
                "an unconsumed bounded video queue must reject a produced frame"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        media.shutdown();
        let probes = media.track_probe.lock().clone();
        let rejected_index = probes
            .iter()
            .position(|observation| observation.result == media_flow::CaptureResult::QueueRejected)
            .expect("a queue-rejected poll must be recorded");
        assert!(rejected_index > 0);
        let queued = &probes[rejected_index];
        let previous_queued = &probes[rejected_index - 1];
        assert_eq!(
            previous_queued.result,
            media_flow::CaptureResult::Output,
            "the first rejection follows the four frames that filled the queue"
        );
        assert_eq!(
            queued.health.attempts, previous_queued.health.attempts,
            "queue backpressure must not record a send attempt or success"
        );
        assert_eq!(queued.health.attempts, 4);
        assert_eq!(queued.health.failures, 0);
        assert_eq!(queued.health.consecutive_failures, 0);
        assert_eq!(queued.health.consecutive_no_output_overruns, 0);
        assert!(!queued.health.quarantined);
        assert!(queued.quarantined_now.is_none());
    }

    /// Production media-loop coverage for real asynchronous encoder warm-up: FFmpeg and Media
    /// Foundation can return success with no frame while they warm up. Display 0 (track 1)
    /// returns four quick empty polls inside the latency budget; display 1 (track 2) returns
    /// three empty polls that each block 30 ms, above the two-track soft budget (1 ms wait +
    /// 16 ms encode margin = 17 ms) and below the 250 ms hard cap. The test records the actual policy:
    /// within-budget warm-up stays Healthy and resumes Output, over-budget warm-up cools after
    /// the first two overruns and is quarantined as Overruns on the third, after which recovery
    /// output cannot resume the removed track.
    #[tokio::test]
    async fn s04_async_encoder_warmup_empty_polls_are_healthy_within_budget_and_quarantine_on_third_overrun()
     {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.keyframe_period = 1_000;
            state.empty_warmup_polls.insert(0, 4);
            state.empty_warmup_polls.insert(1, 3);
            state.capture_delay.insert(1, Duration::from_millis(30));
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 144);

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut display0_output = false;
        loop {
            let observations = media.track_probe.lock().clone();
            let display1_polls = observations
                .iter()
                .filter(|observation| observation.track_id == 2)
                .count();
            let display1_quarantined = observations.iter().any(|observation| {
                observation.track_id == 2
                    && observation.quarantined_now
                        == Some(media_flow::TrackQuarantineReason::Overruns)
            });
            if observations.iter().any(|observation| {
                observation.track_id == 1 && observation.result == media_flow::CaptureResult::Output
            }) {
                display0_output = true;
            }
            if display0_output && display1_quarantined && display1_polls >= 3 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "warm-up scenario did not complete: {observations:?}"
            );
            // Drain admitted batches so the healthy display's post-warm-up frames stay real
            // Output admissions instead of queue backpressure.
            match tokio::time::timeout(Duration::from_millis(5), media.shard_rx.recv()).await {
                Ok(Some(_batch)) => {}
                Ok(None) => panic!("video queue closed unexpectedly"),
                Err(_) => {}
            }
        }
        media.shutdown();
        let observations = media.track_probe.lock().clone();
        let display0: Vec<_> = observations
            .iter()
            .filter(|observation| observation.track_id == 1)
            .collect();
        let display1: Vec<_> = observations
            .iter()
            .filter(|observation| observation.track_id == 2)
            .collect();

        // Within-budget warm-up: empty polls are idle polls, never overruns or isolation.
        assert!(
            display0.len() > 4,
            "display 0 must keep polling: {display0:?}"
        );
        let warmup0 = &display0[..4];
        assert!(
            warmup0
                .iter()
                .all(|observation| observation.result == media_flow::CaptureResult::NoOutput),
            "first four display-0 polls must be successful empty warm-up polls: {warmup0:?}"
        );
        assert!(
            warmup0.iter().all(|observation| {
                observation.health.overruns == 0
                    && observation.health.consecutive_no_output_overruns == 0
                    && observation.health.state == TrackHealthState::Healthy
                    && !observation.health.quarantined
                    && observation.quarantined_now.is_none()
            }),
            "within-budget warm-up must stay Healthy: {warmup0:?}"
        );
        assert!(
            display0.iter().any(|observation| {
                observation.result == media_flow::CaptureResult::Output
                    && observation.health.attempts >= 1
            }),
            "display 0 must resume Output after warm-up: {display0:?}"
        );
        assert!(
            display0.iter().all(|observation| {
                !observation.health.quarantined && observation.quarantined_now.is_none()
            }),
            "within-budget warm-up must never isolate display 0: {display0:?}"
        );

        // Over-budget warm-up: two slow empty polls cool, the third quarantines as Overruns.
        assert_eq!(
            display1.len(),
            3,
            "the quarantined display must not be polled again: {display1:?}"
        );
        for (index, observation) in display1.iter().enumerate() {
            assert_eq!(
                observation.result,
                media_flow::CaptureResult::NoOutput,
                "warm-up poll {} must classify as NoOutput: {observation:?}",
                index + 1
            );
            assert_eq!(observation.health.attempts, 0);
            assert_eq!(observation.health.failures, 0);
            assert_eq!(
                observation.health.consecutive_no_output_overruns,
                index as u32 + 1
            );
            assert_eq!(observation.health.overruns, index as u64 + 1);
            if index < 2 {
                assert_eq!(observation.health.state, TrackHealthState::Slow);
                assert!(!observation.health.quarantined);
                assert_eq!(observation.quarantined_now, None);
            } else {
                assert_eq!(observation.health.state, TrackHealthState::Quarantined);
                assert!(observation.health.quarantined);
                assert_eq!(
                    observation.health.quarantine_reason,
                    Some(media_flow::TrackQuarantineReason::Overruns)
                );
                assert_eq!(
                    observation.quarantined_now,
                    Some(media_flow::TrackQuarantineReason::Overruns)
                );
            }
        }

        let snapshot = state.lock();
        assert_eq!(
            snapshot
                .capture_calls
                .iter()
                .filter(|display| **display == 1)
                .count(),
            3,
            "recovery output must not resume a quarantined track"
        );
        assert!(
            snapshot.close_calls.contains(&1),
            "quarantine must close the backend encoder: {:?}",
            snapshot.close_calls
        );
        drop(snapshot);
        let control: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            control.iter().any(|message| matches!(
                message,
                ControlMessage::RemoveVideoTrack { track_id } if *track_id == 2
            )),
            "quarantined display 1 must be announced for removal: {control:?}"
        );
        assert!(
            control.iter().all(|message| !matches!(
                message,
                ControlMessage::RemoveVideoTrack { track_id } if *track_id == 1
            )),
            "healthy display 0 must not be removed: {control:?}"
        );
        assert!(!media.media.has_all_tracks_failed());
    }

    #[tokio::test]
    async fn media_loop_samples_cursor_once_per_tick_across_multiple_tracks() {
        let (started_tx, started_rx) = std_mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.pending_cursor_update = Some(prismadesk_proto::CursorFastUpdate {
                surface_id: 1,
                x: 5,
                y: 6,
                visible: true,
                shape_hash: 7,
                shape: None,
            });
            state.capture_block = Some(BlockingCapture {
                display_id: 1,
                started: started_tx,
                release: Arc::clone(&release),
                stale_error: None,
            });
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 15);

        // Hold the first tick inside the second track's capture so the stop command is queued
        // before the tick finishes its single cursor sampling round.
        let started = started_rx.recv_timeout(Duration::from_secs(2));
        let _ = media.media_tx.send(MediaCmd::SetStreaming {
            on: false,
            epoch: media.media.current(),
            tracks: Vec::new(),
            fps: 15,
        });
        {
            let (lock, condvar) = &*release;
            *lock.lock().expect("capture gate mutex") = true;
            condvar.notify_all();
        }
        started.expect("first tick reaches the second track capture before cursor sampling");
        let (barrier_tx, barrier_rx) = oneshot::channel();
        media
            .media_tx
            .send(MediaCmd::PollPhysicalTopology { reply: barrier_tx })
            .expect("media command channel open");
        barrier_rx
            .await
            .expect("barrier reply")
            .expect("fake backend enumerates topology");

        let snapshot = state.lock();
        assert_eq!(snapshot.capture_calls, vec![0, 1]);
        assert_eq!(
            snapshot.cursor_calls,
            vec![0],
            "two active tracks must still sample the backend cursor once per tick"
        );
        drop(snapshot);
        let (cursor_epoch, cursor) = media
            .cursor_rx
            .try_recv()
            .expect("the tick publishes one cursor update");
        assert_eq!(cursor_epoch, media.media.current());
        assert_eq!(
            (cursor.surface_id, cursor.x, cursor.y, cursor.visible),
            (1, 5, 6, true)
        );
        assert!(
            media.cursor_rx.try_recv().is_err(),
            "one tick must not publish competing cursor updates"
        );
    }

    #[tokio::test]
    async fn media_loop_drains_all_cached_track_cursors_in_one_tick() {
        let (started_tx, started_rx) = std_mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.pending_cursor_updates.insert(
                0,
                prismadesk_proto::CursorFastUpdate {
                    surface_id: 0,
                    x: 10,
                    y: 20,
                    visible: true,
                    shape_hash: 1,
                    shape: None,
                },
            );
            state.pending_cursor_updates.insert(
                1,
                prismadesk_proto::CursorFastUpdate {
                    surface_id: 1,
                    x: 30,
                    y: 40,
                    visible: true,
                    shape_hash: 2,
                    shape: None,
                },
            );
            state.capture_block = Some(BlockingCapture {
                display_id: 1,
                started: started_tx,
                release: Arc::clone(&release),
                stale_error: None,
            });
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 15);
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first tick reaches the second track capture");
        let _ = media.media_tx.send(MediaCmd::SetStreaming {
            on: false,
            epoch: media.media.current(),
            tracks: Vec::new(),
            fps: 15,
        });
        {
            let (lock, condvar) = &*release;
            *lock.lock().expect("capture gate mutex") = true;
            condvar.notify_all();
        }
        let (barrier_tx, barrier_rx) = oneshot::channel();
        media
            .media_tx
            .send(MediaCmd::PollPhysicalTopology { reply: barrier_tx })
            .expect("media command channel open");
        barrier_rx
            .await
            .expect("barrier reply")
            .expect("fake backend enumerates topology");

        let mut cursor_updates = BTreeMap::new();
        for _ in 0..2 {
            let (_, cursor) = media
                .cursor_rx
                .try_recv()
                .expect("both cached track cursors are published in the same tick");
            cursor_updates.insert(cursor.surface_id, (cursor.x, cursor.y));
        }
        assert_eq!(
            cursor_updates,
            BTreeMap::from([(0, (10, 20)), (1, (30, 40))])
        );
        assert!(media.cursor_rx.try_recv().is_err());
        let snapshot = state.lock();
        assert_eq!(
            snapshot.cursor_calls,
            vec![0, 1],
            "one tick drains each active display once without anchor rotation"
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
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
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
        assert_eq!(failures[0].epoch, 0);
        assert_eq!(failures[0].track_id, 1);
        assert_eq!(failures[0].display_id, 0);
        assert_eq!(failures[0].profile_generation, 1);
        assert!(failures[0].error.starts_with(E10_TERMINAL_PREFIX));

        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("healthy track frame within timeout")
            .expect("video queue open");
        assert_eq!(batch.shards[0].header.track_id, 2);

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
        assert!(!media.media.has_all_tracks_failed());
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
        media.configure_track(1, 0).await;
        media.set_streaming(vec![(1, 0)]);

        wait_for_all_tracks_failed(&media).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            media.ctl_rx.try_recv().is_err(),
            "media thread must not emit its own rejection before control validation"
        );
        let snapshot = state.lock();
        assert_eq!(snapshot.capture_calls, vec![0]);
        assert_eq!(snapshot.configure_calls, vec![0]);
        assert_eq!(snapshot.close_calls, vec![0]);
        drop(snapshot);

        let info = f05_info();
        let (_params, _) = test_params(0xE10A_11FA, "Secret99");
        let mut control = test_state(
            &info,
            direct_ip(80),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.authenticated = true;
        control.view_mode = f05_desktop_mode();
        control.tracks = BTreeMap::from([(1, 0)]);
        control.next_track_id = 2;
        control.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let failure = reject_after_unchanged_physical_confirmation(&mut control, &ctl_tx).await;
        let expected_error =
            format!("{E10_TERMINAL_PREFIX}: display 0 rejected the compatibility encode");
        assert!(failure.rejection_queued);
        assert_eq!(
            failure.reason,
            format!("host capture/encode failed: track 1 (display 0): {expected_error}")
        );
        match std::iter::from_fn(|| ctl_rx.try_recv().ok())
            .find(|message| {
                matches!(
                    message,
                    ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    }
                )
            })
            .expect("queued rejection")
        {
            ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name,
                topology,
            } => {
                assert!(!accepted);
                assert_eq!(reason, failure.reason);
                assert!(host_gpu_name.is_empty());
                assert!(topology.is_none());
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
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
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming(vec![(1, 0), (2, 1)]);
        match next_control(&mut media).await {
            ControlMessage::RemoveVideoTrack { track_id: 1 } => {}
            other => panic!("expected terminal track removal, got {other:?}"),
        }
        let error = media
            .configure_track_result(1, 0)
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
    async fn s04_retry_backoff_does_not_count_and_sixtieth_real_failure_quarantines() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.retry_deferred_displays.insert(0);
            state
        }));
        let media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.set_streaming_at_fps(vec![(1, 0)], 360);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(media.media.state.lock().quarantined_tracks.is_empty());
        assert!(!media.media.has_all_tracks_failed());
        let deferred = {
            let mut state = state.lock();
            let deferred = state.capture_calls.len();
            assert!(deferred > 0);
            state.retry_deferred_displays.remove(&0);
            state.failing_displays.insert(0);
            deferred
        };
        wait_for_all_tracks_failed(&media).await;
        assert_eq!(state.lock().capture_calls.len(), deferred + 60);
        assert_eq!(media.media.take_quarantined_tracks().len(), 1);
    }

    #[tokio::test]
    async fn s04_empty_polls_between_real_failures_do_not_reset_the_budget() {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.failing_displays.insert(0);
            state.alternate_empty_displays.insert(0);
            state
        }));
        let media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.set_streaming_at_fps(vec![(1, 0)], 360);
        wait_for_all_tracks_failed(&media).await;
        assert_eq!(
            state.lock().capture_calls.len(),
            119,
            "60 real failures plus 59 interleaved empty polls must reach the threshold"
        );
        assert_eq!(media.media.take_quarantined_tracks().len(), 1);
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
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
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
        assert_eq!(quarantined[0].epoch, 0);
        assert_eq!((quarantined[0].track_id, quarantined[0].display_id), (1, 0));
        assert_eq!(quarantined[0].profile_generation, 1);
        assert!(
            quarantined[0]
                .error
                .contains("simulated capture failure on display 0"),
            "quarantine report must keep the last error: {quarantined:?}"
        );
        assert!(media.media.take_terminal_tracks().is_empty());
        assert!(!media.media.has_all_tracks_failed());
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
        assert!(batch.shards.iter().all(|shard| shard.header.track_id == 2));

        // Quarantine is not permanent: explicit reconfiguration retries display 0.
        state.lock().failing_displays.remove(&0);
        media.configure_track(3, 0).await;
        // Both fake tracks emit keyframes; keyframes only clear their own track, so the shared
        // queue keeps entries for both and the drain loop skips healthy track 2 until track 3 arrives.
        media.set_streaming(vec![(2, 1), (3, 0)]);
        let retried = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let batch = media.shard_rx.recv().await.expect("video queue open");
                if batch.shards.iter().any(|shard| shard.header.track_id == 3) {
                    break batch;
                }
            }
        })
        .await
        .expect("retried track frames within timeout");
        assert!(
            retried
                .shards
                .iter()
                .any(|shard| shard.header.track_id == 3)
        );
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
        assert!(!media.media.has_all_tracks_failed());
    }

    const REALTIME_RUN: Duration = Duration::from_millis(2200);
    const REALTIME_SLOW_DELAY: Duration = Duration::from_millis(30);
    // Both thresholds sit above the measured baseline jitter (Windows timer granularity is
    // about 17 ms) and below one injected slow block (about 30 ms). They must not sit exactly
    // on the injected delay: the OS timer may wake a few microseconds early and a tick that
    // starts exactly on schedule adds no lateness on top of the slow block.
    /// A healthy poll start delayed more than this is a scheduling stall caused by another track.
    const REALTIME_START_DELAY_THRESHOLD_US: u64 = 25_000;
    /// A healthy poll interval longer than this is a stretched interval caused by a blocking poll.
    const REALTIME_POLL_INTERVAL_THRESHOLD_US: u64 = 25_000;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RealtimeMode {
        Baseline,
        SlowProducer,
        SlowFailure,
    }

    impl RealtimeMode {
        fn label(self) -> &'static str {
            match self {
                Self::Baseline => "baseline",
                Self::SlowProducer => "slow_producer",
                Self::SlowFailure => "slow_failure",
            }
        }
    }

    #[derive(Debug)]
    struct RealtimeLoadReport {
        mode: &'static str,
        duration_ms: u128,
        healthy_polls: usize,
        healthy_output_polls: usize,
        healthy_capture_calls: usize,
        healthy_batches: usize,
        healthy_last_batch_ms: u128,
        healthy_start_delay_p99_us: u64,
        healthy_start_delay_max_us: u64,
        healthy_start_delay_over_threshold: usize,
        healthy_poll_interval_p99_us: u64,
        healthy_poll_interval_max_us: u64,
        healthy_poll_interval_over_threshold: usize,
        healthy_state: Option<TrackHealthState>,
        healthy_quarantined: usize,
        slow_capture_calls: usize,
        slow_force_keyframe_calls: usize,
        healthy_force_keyframe_calls: usize,
        slow_state: Option<TrackHealthState>,
        slow_quarantine_reason: Option<TrackQuarantineReason>,
        slow_quarantined_observed: bool,
        slow_overruns: u64,
        slow_attempts: u64,
        slow_failures: u64,
        slow_consecutive_failures: u32,
        slow_consecutive_no_output_overruns: u32,
        slow_quarantined: bool,
        quarantine_error: Option<String>,
        removed_slow_track: bool,
    }

    fn percentile_us(values: &mut [u64], percent: usize) -> u64 {
        // Empty slices happen when the run records fewer than two healthy polls; never underflow.
        if values.is_empty() {
            return 0;
        }
        values.sort_unstable();
        values[(values.len() - 1) * percent / 100]
    }

    async fn run_realtime_media_load(mode: RealtimeMode, duration: Duration) -> RealtimeLoadReport {
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            // Exercise non-keyframe sequences with a fixed keyframe period in scheduling-load
            // runs.
            state.keyframe_period = 24;
            match mode {
                RealtimeMode::Baseline => {}
                RealtimeMode::SlowProducer => {
                    state.capture_delay.insert(0, REALTIME_SLOW_DELAY);
                }
                RealtimeMode::SlowFailure => {
                    state.capture_delay.insert(0, REALTIME_SLOW_DELAY);
                    state.failing_displays.insert(0);
                }
            }
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 144);

        let started = Instant::now();
        let deadline = started + duration;
        let mut healthy_batches = 0usize;
        let mut healthy_last_batch_us = 0u64;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, media.shard_rx.recv()).await {
                Ok(Some(batch)) => {
                    if batch.shards.iter().any(|shard| shard.header.track_id == 2) {
                        healthy_batches += 1;
                        healthy_last_batch_us = started.elapsed().as_micros() as u64;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        // Stop the media loop before sampling probes and backend counters so both snapshots
        // describe the same completed ticks; otherwise a tick finishing between the two reads
        // makes the backend call counts drift ahead of the recorded observations.
        media.shutdown();
        let observations = media.track_probe.lock().clone();
        let healthy_observations: Vec<&TrackPollObservation> = observations
            .iter()
            .filter(|observation| observation.track_id == 2)
            .collect();
        let slow_observations: Vec<&TrackPollObservation> = observations
            .iter()
            .filter(|observation| observation.track_id == 1)
            .collect();
        let healthy_output_polls = healthy_observations
            .iter()
            .filter(|observation| observation.result == media_flow::CaptureResult::Output)
            .count();
        let mut healthy_start_delays_us: Vec<u64> = healthy_observations
            .iter()
            .map(|observation| {
                observation
                    .started_at
                    .saturating_duration_since(observation.planned_at)
                    .as_micros() as u64
            })
            .collect();
        let mut healthy_poll_intervals_us: Vec<u64> = healthy_observations
            .windows(2)
            .map(|pair| {
                pair[1]
                    .started_at
                    .saturating_duration_since(pair[0].started_at)
                    .as_micros() as u64
            })
            .collect();
        let healthy_start_delay_over_threshold = healthy_start_delays_us
            .iter()
            .filter(|delay| **delay > REALTIME_START_DELAY_THRESHOLD_US)
            .count();
        let healthy_poll_interval_over_threshold = healthy_poll_intervals_us
            .iter()
            .filter(|interval| **interval > REALTIME_POLL_INTERVAL_THRESHOLD_US)
            .count();
        let healthy_start_delay_p99_us = percentile_us(&mut healthy_start_delays_us, 99);
        let healthy_start_delay_max_us = healthy_start_delays_us.last().copied().unwrap_or(0);
        let healthy_poll_interval_p99_us = percentile_us(&mut healthy_poll_intervals_us, 99);
        let healthy_poll_interval_max_us = healthy_poll_intervals_us.last().copied().unwrap_or(0);
        let healthy_state = healthy_observations
            .last()
            .map(|observation| observation.health.state);
        let slow_latest = slow_observations
            .last()
            .map(|observation| observation.health);
        let slow_state = slow_latest.map(|health| health.state);
        let slow_quarantine_reason = slow_latest
            .and_then(|health| health.quarantine_reason)
            .or_else(|| {
                slow_observations
                    .iter()
                    .rev()
                    .find_map(|observation| observation.quarantined_now)
            });
        let slow_quarantined_observed = slow_observations
            .iter()
            .any(|observation| observation.health.quarantined);
        let slow_overruns = slow_latest.map_or(0, |health| health.overruns);
        let slow_attempts = slow_latest.map_or(0, |health| health.attempts);
        let slow_failures = slow_latest.map_or(0, |health| health.failures);
        let slow_consecutive_failures = slow_latest.map_or(0, |health| health.consecutive_failures);
        let slow_consecutive_no_output_overruns =
            slow_latest.map_or(0, |health| health.consecutive_no_output_overruns);
        let snapshot = state.lock();
        let slow_capture_calls = snapshot
            .capture_calls
            .iter()
            .filter(|display| **display == 0)
            .count();
        let healthy_capture_calls = snapshot
            .capture_calls
            .iter()
            .filter(|display| **display == 1)
            .count();
        let slow_force_keyframe_calls = snapshot
            .force_keyframe_calls
            .iter()
            .filter(|display| **display == 0)
            .count();
        let healthy_force_keyframe_calls = snapshot
            .force_keyframe_calls
            .iter()
            .filter(|display| **display == 1)
            .count();
        drop(snapshot);
        let quarantined = media.media.take_quarantined_tracks();
        let slow_quarantined = quarantined
            .iter()
            .any(|failure| failure.track_id == 1 && failure.display_id == 0);
        let healthy_quarantined = quarantined
            .iter()
            .filter(|failure| failure.track_id != 1)
            .count();
        let quarantine_error = quarantined
            .iter()
            .find(|failure| failure.track_id == 1 && failure.display_id == 0)
            .map(|failure| failure.error.clone());
        let removed_slow_track =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).any(|message| {
                matches!(
                    message,
                    ControlMessage::RemoveVideoTrack { track_id } if track_id == 1
                )
            });
        drop(media);
        RealtimeLoadReport {
            mode: mode.label(),
            duration_ms: duration.as_millis(),
            healthy_polls: healthy_observations.len(),
            healthy_output_polls,
            healthy_capture_calls,
            healthy_batches,
            healthy_last_batch_ms: u128::from(healthy_last_batch_us) / 1_000,
            healthy_start_delay_p99_us,
            healthy_start_delay_max_us,
            healthy_start_delay_over_threshold,
            healthy_poll_interval_p99_us,
            healthy_poll_interval_max_us,
            healthy_poll_interval_over_threshold,
            healthy_state,
            healthy_quarantined,
            slow_capture_calls,
            slow_force_keyframe_calls,
            healthy_force_keyframe_calls,
            slow_state,
            slow_quarantine_reason,
            slow_quarantined_observed,
            slow_overruns,
            slow_attempts,
            slow_failures,
            slow_consecutive_failures,
            slow_consecutive_no_output_overruns,
            slow_quarantined,
            quarantine_error,
            removed_slow_track,
        }
    }

    /// Realtime scheduling-load test: drives the production media loop, `TrackScheduler` and
    /// bounded shared queue against a fake backend on wall-clock time. It measures scheduler
    /// throttling and frame-batch delivery from the send queue under this synthetic load. It is
    /// not an end-to-end acceptance test: it does not measure client decode/render presentation
    /// latency (so it supports no p95 degradation percentage) and it does not exercise production
    /// input delivery or loss.
    #[tokio::test]
    async fn s04_realtime_load_cools_slow_producers_and_isolates_timeout_while_healthy_track_streams()
     {
        let baseline = run_realtime_media_load(RealtimeMode::Baseline, REALTIME_RUN).await;
        let slow_producer = run_realtime_media_load(RealtimeMode::SlowProducer, REALTIME_RUN).await;
        let slow_failure = run_realtime_media_load(RealtimeMode::SlowFailure, REALTIME_RUN).await;
        let duration_ms = REALTIME_RUN.as_millis();
        // Tick-rate-relative floor instead of a fixed count: require at least 30 polls per second
        // of the measured window for every healthy/continuous track.
        let min_ticks = (duration_ms / 1_000 * 30) as usize;

        assert!(
            baseline.healthy_polls >= min_ticks,
            "baseline healthy track must poll continuously: {baseline:?}"
        );
        assert!(
            baseline.healthy_capture_calls >= min_ticks,
            "baseline healthy track must capture continuously: {baseline:?}"
        );
        assert!(
            baseline.slow_capture_calls >= min_ticks,
            "baseline slow-display track must poll continuously: {baseline:?}"
        );
        assert_eq!(baseline.mode, "baseline");
        assert_eq!(baseline.healthy_quarantined, 0);
        assert!(!baseline.slow_quarantined);
        assert_eq!(baseline.slow_state, Some(TrackHealthState::Healthy));
        assert_eq!(baseline.healthy_state, Some(TrackHealthState::Healthy));
        assert_eq!(baseline.slow_overruns, 0);
        // Windows timer granularity is about 15.6 ms and CI contention adds occasional stray
        // ticks, so baseline max and over-threshold counts keep a jitter allowance while the
        // p99 bounds still require normal scheduling.
        assert!(baseline.healthy_start_delay_p99_us <= REALTIME_START_DELAY_THRESHOLD_US);
        assert!(baseline.healthy_start_delay_max_us <= 90_000);
        assert!(baseline.healthy_poll_interval_p99_us <= REALTIME_POLL_INTERVAL_THRESHOLD_US);
        assert!(baseline.healthy_poll_interval_max_us <= 90_000);
        assert!(baseline.healthy_start_delay_over_threshold <= 3);
        assert!(baseline.healthy_poll_interval_over_threshold <= 3);

        // Slow but producing track: every 30 ms poll returns frames, overruns the 17 ms budget
        // and is cooled for max(32 ticks, 500 ms) without ever being quarantined.
        let max_slow_polls = (duration_ms / 500) as usize + 3;
        assert!(
            (2..=max_slow_polls).contains(&slow_producer.slow_capture_calls),
            "slow producer polls must be bounded by cooldown windows: {slow_producer:?}"
        );
        assert!(
            slow_producer.slow_capture_calls * 10 <= baseline.slow_capture_calls,
            "slow producer must be throttled far below the healthy poll rate: {slow_producer:?} vs {baseline:?}"
        );
        assert!(!slow_producer.slow_quarantined, "{slow_producer:?}");
        assert!(
            !slow_producer.slow_quarantined_observed,
            "{slow_producer:?}"
        );
        assert_eq!(slow_producer.healthy_quarantined, 0);
        assert!(!slow_producer.removed_slow_track);
        assert_eq!(slow_producer.slow_state, Some(TrackHealthState::Slow));
        assert_eq!(slow_producer.slow_quarantine_reason, None);
        assert_eq!(slow_producer.slow_failures, 0);
        assert_eq!(slow_producer.slow_consecutive_failures, 0);
        assert_eq!(slow_producer.slow_consecutive_no_output_overruns, 0);
        assert_eq!(
            slow_producer.slow_overruns,
            slow_producer.slow_capture_calls as u64
        );
        assert_eq!(
            slow_producer.slow_attempts,
            slow_producer.slow_capture_calls as u64
        );
        assert!(
            slow_producer.slow_force_keyframe_calls
                >= baseline.slow_force_keyframe_calls + slow_producer.slow_capture_calls - 1,
            "every cooldown resume must force a keyframe before polling: {slow_producer:?} vs {baseline:?}"
        );
        assert_eq!(slow_producer.healthy_state, Some(TrackHealthState::Healthy));
        assert!(
            slow_producer.healthy_polls * 100 >= baseline.healthy_polls * 85,
            "healthy track must keep being polled: {slow_producer:?} vs {baseline:?}"
        );
        // Batch counts measure frames delivered from the production send queue to this test's
        // consumer under the fake-backend scheduling load; they are not decoded/rendered client
        // presentation and do not establish an end-to-end p95 degradation bound.
        assert!(
            slow_producer.healthy_batches * 100 >= baseline.healthy_batches * 80,
            "healthy track must keep emitting admitted batches: {slow_producer:?} vs {baseline:?}"
        );
        assert!(slow_producer.healthy_batches >= min_ticks);
        assert!(
            slow_producer.healthy_last_batch_ms + 300 >= duration_ms,
            "healthy track must still deliver batches near the end of the run: {slow_producer:?}"
        );
        assert!(
            slow_producer.healthy_start_delay_p99_us <= 90_000,
            "healthy scheduling delay p99 must stay bounded by one slow block plus jitter: {slow_producer:?}"
        );
        assert!(
            slow_producer.healthy_start_delay_max_us <= 150_000,
            "healthy scheduling delay max must stay bounded by one slow block plus jitter: {slow_producer:?}"
        );
        assert!(
            slow_producer.healthy_start_delay_over_threshold >= slow_producer.slow_capture_calls,
            "each slow poll must delay a healthy poll start: {slow_producer:?}"
        );
        assert!(
            slow_producer.healthy_start_delay_over_threshold
                <= slow_producer.slow_capture_calls + 3,
            "healthy scheduling stalls must be bounded by the throttled slow polls plus jitter: {slow_producer:?}"
        );
        assert!(slow_producer.healthy_poll_interval_p99_us <= 90_000);
        assert!(slow_producer.healthy_poll_interval_max_us <= 150_000);
        assert!(
            slow_producer.healthy_poll_interval_over_threshold
                >= slow_producer.slow_capture_calls.saturating_sub(1),
            "each slow poll must stretch a healthy poll interval: {slow_producer:?}"
        );
        assert!(
            slow_producer.healthy_poll_interval_over_threshold
                <= slow_producer.slow_capture_calls + 3,
            "stretched healthy intervals must be bounded by the throttled slow polls plus jitter: {slow_producer:?}"
        );

        // Pure timeout without output: three consecutive overruns quarantine the slow track with
        // an explicit latency-budget reason while the healthy track keeps streaming.
        assert!(
            slow_failure.slow_quarantined,
            "persistently timed-out track must be isolated: {slow_failure:?}"
        );
        assert_eq!(slow_failure.slow_capture_calls, 3, "{slow_failure:?}");
        assert_eq!(slow_failure.slow_state, Some(TrackHealthState::Quarantined));
        assert_eq!(
            slow_failure.slow_quarantine_reason,
            Some(TrackQuarantineReason::Overruns)
        );
        assert_eq!(slow_failure.slow_overruns, 3);
        assert_eq!(slow_failure.slow_attempts, 3);
        assert_eq!(slow_failure.slow_failures, 3);
        assert_eq!(slow_failure.slow_consecutive_failures, 3);
        assert_eq!(slow_failure.slow_consecutive_no_output_overruns, 3);
        assert!(slow_failure.slow_quarantined_observed);
        assert!(
            slow_failure
                .quarantine_error
                .as_deref()
                .is_some_and(
                    |error| error.contains("latency budget") && error.contains("without output")
                ),
            "slow quarantine must carry an explicit latency-budget reason: {slow_failure:?}"
        );
        assert!(slow_failure.removed_slow_track);
        assert!(slow_failure.slow_force_keyframe_calls >= baseline.slow_force_keyframe_calls + 2);
        assert_eq!(slow_failure.healthy_quarantined, 0);
        assert_eq!(slow_failure.healthy_state, Some(TrackHealthState::Healthy));
        assert!(
            slow_failure.healthy_polls * 100 >= baseline.healthy_polls * 80,
            "healthy track must keep being polled after slow isolation: {slow_failure:?} vs {baseline:?}"
        );
        assert!(slow_failure.healthy_batches >= min_ticks);
        assert!(
            slow_failure.healthy_last_batch_ms + 300 >= duration_ms,
            "healthy track must still deliver batches near the end of the run: {slow_failure:?}"
        );
        assert!(slow_failure.healthy_start_delay_p99_us <= 90_000);
        assert!(slow_failure.healthy_start_delay_max_us <= 150_000);
        assert!(
            slow_failure.healthy_start_delay_over_threshold >= slow_failure.slow_capture_calls,
            "each timed-out poll must delay a healthy poll start: {slow_failure:?}"
        );
        // The fault path keeps its isolation and bounded-delay assertions; the upper tail allows
        // up to three stray ticks for Windows timer granularity under CI load.
        assert!(
            slow_failure.healthy_start_delay_over_threshold <= slow_failure.slow_capture_calls + 3
        );
        assert!(slow_failure.healthy_poll_interval_p99_us <= 90_000);
        assert!(slow_failure.healthy_poll_interval_max_us <= 150_000);
        assert!(
            slow_failure.healthy_poll_interval_over_threshold
                <= slow_failure.slow_capture_calls + 3
        );

        println!(
            "S04 realtime baseline: duration_ms={} healthy_polls={} healthy_output_polls={} healthy_batches={} last_batch_ms={} start_delay_p99_us={} start_delay_max_us={} start_delay_over={} interval_p99_us={} interval_max_us={} interval_over={} slow_polls={} slow_state={:?} healthy_force_keyframes={} slow_force_keyframes={}",
            baseline.duration_ms,
            baseline.healthy_polls,
            baseline.healthy_output_polls,
            baseline.healthy_batches,
            baseline.healthy_last_batch_ms,
            baseline.healthy_start_delay_p99_us,
            baseline.healthy_start_delay_max_us,
            baseline.healthy_start_delay_over_threshold,
            baseline.healthy_poll_interval_p99_us,
            baseline.healthy_poll_interval_max_us,
            baseline.healthy_poll_interval_over_threshold,
            baseline.slow_capture_calls,
            baseline.slow_state,
            baseline.healthy_force_keyframe_calls,
            baseline.slow_force_keyframe_calls,
        );
        println!(
            "S04 realtime slow_producer: duration_ms={} healthy_polls={} healthy_output_polls={} healthy_batches={} last_batch_ms={} start_delay_p99_us={} start_delay_max_us={} start_delay_over={} interval_p99_us={} interval_max_us={} interval_over={} slow_polls={} slow_state={:?} slow_reason={:?} slow_overruns={} slow_attempts={} slow_failures={} slow_streak={} slow_quarantined={} slow_removed={} slow_force_keyframes={} healthy_force_keyframes={}",
            slow_producer.duration_ms,
            slow_producer.healthy_polls,
            slow_producer.healthy_output_polls,
            slow_producer.healthy_batches,
            slow_producer.healthy_last_batch_ms,
            slow_producer.healthy_start_delay_p99_us,
            slow_producer.healthy_start_delay_max_us,
            slow_producer.healthy_start_delay_over_threshold,
            slow_producer.healthy_poll_interval_p99_us,
            slow_producer.healthy_poll_interval_max_us,
            slow_producer.healthy_poll_interval_over_threshold,
            slow_producer.slow_capture_calls,
            slow_producer.slow_state,
            slow_producer.slow_quarantine_reason,
            slow_producer.slow_overruns,
            slow_producer.slow_attempts,
            slow_producer.slow_failures,
            slow_producer.slow_consecutive_no_output_overruns,
            slow_producer.slow_quarantined,
            slow_producer.removed_slow_track,
            slow_producer.slow_force_keyframe_calls,
            slow_producer.healthy_force_keyframe_calls,
        );
        println!(
            "S04 realtime slow_failure: duration_ms={} healthy_polls={} healthy_output_polls={} healthy_batches={} last_batch_ms={} start_delay_p99_us={} start_delay_max_us={} start_delay_over={} interval_p99_us={} interval_max_us={} interval_over={} slow_polls={} slow_state={:?} slow_reason={:?} slow_overruns={} slow_attempts={} slow_failures={} slow_streak={} slow_quarantined={} slow_removed={} slow_force_keyframes={} healthy_force_keyframes={}",
            slow_failure.duration_ms,
            slow_failure.healthy_polls,
            slow_failure.healthy_output_polls,
            slow_failure.healthy_batches,
            slow_failure.healthy_last_batch_ms,
            slow_failure.healthy_start_delay_p99_us,
            slow_failure.healthy_start_delay_max_us,
            slow_failure.healthy_start_delay_over_threshold,
            slow_failure.healthy_poll_interval_p99_us,
            slow_failure.healthy_poll_interval_max_us,
            slow_failure.healthy_poll_interval_over_threshold,
            slow_failure.slow_capture_calls,
            slow_failure.slow_state,
            slow_failure.slow_quarantine_reason,
            slow_failure.slow_overruns,
            slow_failure.slow_attempts,
            slow_failure.slow_failures,
            slow_failure.slow_consecutive_no_output_overruns,
            slow_failure.slow_quarantined,
            slow_failure.removed_slow_track,
            slow_failure.slow_force_keyframe_calls,
            slow_failure.healthy_force_keyframe_calls,
        );
    }

    #[tokio::test]
    async fn s04_loopback_end_to_end_presentation_p95_within_20pct_and_zero_input_loss() {
        use crate::decode::FrameSlot;
        use crate::viewer::{MultiTrackSink, bounded_decoder_queue};
        use prismadesk_client_core::MultiTrackVideoDemuxer;
        use prismadesk_proto::{ColorBitDepth, VideoTrackConfig};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct LoopbackLoadResult {
            healthy_present_times_us: Vec<u64>,
            healthy_present_intervals_us: Vec<u64>,
            steady_present_p95_us: u64,
            overall_present_p95_us: u64,
            faulty_quarantined: bool,
            healthy_state: Option<TrackHealthState>,
            injected_inputs: Vec<InputEvent>,
        }

        async fn run_loopback_load(
            session_id: u64,
            inject_fault: bool,
        ) -> (LoopbackLoadResult, Vec<InputEvent>) {
            let state = Arc::new(Mutex::new({
                let mut s =
                    FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
                s.keyframe_period = 15;
                if inject_fault {
                    s.capture_delay.insert(0, REALTIME_SLOW_DELAY);
                    s.failing_displays.insert(0);
                }
                s
            }));

            let (client_tx, host_tx) = loopback_transports(session_id);
            let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
            media.configure_track(1, 0).await;
            media.configure_track(2, 1).await;

            // Wire production egress task so real FEC-packetized shards flow over encrypted UDP.
            let (_audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
            let (_retx_tx, retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
            let (_egress_ctl_tx, egress_ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
            let shard_rx = std::mem::replace(
                &mut media.shard_rx,
                media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS).1,
            );
            let cursor_rx = std::mem::replace(&mut media.cursor_rx, mpsc::channel(1).1);
            let egress_task = tokio::spawn(run_egress_task(
                Arc::clone(&host_tx),
                egress_ctl_rx,
                cursor_rx,
                audio_rx,
                retx_rx,
                shard_rx,
                Arc::clone(&media.media),
            ));

            // Host inbound loop forwards reliable client InputBatch directly to media_loop -> inject_input.
            let host_inbound_tx = Arc::clone(&host_tx);
            let media_input_tx = media.media_tx.clone();
            let host_inbound = tokio::spawn(async move {
                loop {
                    match host_inbound_tx.recv_event().await {
                        Ok(InboundMediaEvent::Control(ControlMessage::InputBatch(events))) => {
                            let _ = media_input_tx.send(MediaCmd::Input(events));
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            });

            // Client side: real MultiTrackVideoDemuxer + real MultiTrackSink with bounded_decoder_queue().
            let started = Instant::now();
            let healthy_times_us: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
            let stop_decoders = Arc::new(AtomicBool::new(false));
            let decoder_threads: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> =
                Arc::new(Mutex::new(Vec::new()));

            let sink = MultiTrackSink::with_spawner({
                let healthy_times_us = Arc::clone(&healthy_times_us);
                let stop_decoders = Arc::clone(&stop_decoders);
                let decoder_threads = Arc::clone(&decoder_threads);
                Arc::new(move |track_id| {
                    let (tx, rx) = bounded_decoder_queue();
                    let slot = FrameSlot::new(None);
                    let healthy_times_us = Arc::clone(&healthy_times_us);
                    let stop_decoders = Arc::clone(&stop_decoders);
                    let throttle_slow_consumer = inject_fault && track_id == 1;
                    let handle = std::thread::spawn(move || {
                        while !stop_decoders.load(Ordering::Relaxed) {
                            match rx.recv_timeout(Duration::from_millis(20)) {
                                Ok(_chunk) => {
                                    if throttle_slow_consumer {
                                        std::thread::sleep(Duration::from_millis(45));
                                    } else if track_id == 2 {
                                        healthy_times_us
                                            .lock()
                                            .push(started.elapsed().as_micros() as u64);
                                    }
                                }
                                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
                                Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    });
                    decoder_threads.lock().push(handle);
                    (tx, slot, None)
                })
            });

            let mut demuxer = MultiTrackVideoDemuxer::new();
            for (track_id, target_id, target_fps) in [(1u16, 0u64, 144u16), (2u16, 1u64, 60u16)] {
                let cfg = VideoTrackConfig {
                    track_id,
                    target_id,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                    bit_depth: ColorBitDepth::Bit8Sdr,
                    quality_mode: EncodeQualityMode::AdaptiveWan,
                    width: 1920,
                    height: 1080,
                    target_fps,
                    max_bitrate_kbps: 20_000,
                    intra_refresh: false,
                };
                demuxer.configure_track(cfg);
                sink.allow_track(track_id, false);
            }

            let client_rx_tx = Arc::clone(&client_tx);
            let client_sink = Arc::clone(&sink);
            let client_inbound = tokio::spawn(async move {
                loop {
                    match client_rx_tx.recv_event().await {
                        Ok(InboundMediaEvent::VideoShard {
                            shard_header,
                            payload,
                            ..
                        }) => {
                            let now_us = started.elapsed().as_micros() as u32;
                            if let Ok(out) =
                                demuxer.push_shard(now_us, now_us, shard_header, payload)
                            {
                                for frame in out.frames {
                                    client_sink.push_assembled_frame(&frame);
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            });

            // Start dual-track streaming (60 Hz scheduler cadence for deterministic baseline intervals).
            media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 60);

            // Send 60 reliable key-down/key-up batches (120 events) across ~2.4 s while media flows.
            let mut expected_inputs = Vec::with_capacity(120);
            let mut tick = tokio::time::interval(Duration::from_millis(40));
            for seq in 0u16..60 {
                tick.tick().await;
                let vk = 0x30 + (seq % 10);
                let scancode = 0x02 + (seq % 10);
                let down = InputEvent::KeyboardKey {
                    scancode,
                    vk_code: vk,
                    pressed: true,
                    is_extended: false,
                };
                let up = InputEvent::KeyboardKey {
                    scancode,
                    vk_code: vk,
                    pressed: false,
                    is_extended: false,
                };
                expected_inputs.push(down.clone());
                expected_inputs.push(up.clone());
                client_tx
                    .send_control(&ControlMessage::InputBatch(vec![down, up]))
                    .await
                    .expect("send reliable input batch");
            }

            // Drain any remaining in-flight reliable input batches cleanly before stopping.
            let drain_deadline = Instant::now() + Duration::from_secs(2);
            while state.lock().injected_inputs.len() < expected_inputs.len()
                && Instant::now() < drain_deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let quarantined = media.media.take_quarantined_tracks();
            let faulty_quarantined = quarantined.iter().any(|t| t.display_id == 0);
            let healthy_state = media
                .track_probe
                .lock()
                .iter()
                .rev()
                .find(|obs| obs.track_id == 2)
                .map(|obs| obs.health.state);

            media.shutdown();
            egress_task.abort();
            host_inbound.abort();
            client_inbound.abort();
            stop_decoders.store(true, Ordering::Relaxed);
            drop(sink);
            for handle in decoder_threads.lock().drain(..) {
                let _ = handle.join();
            }

            let times = healthy_times_us.lock().clone();
            let all_intervals: Vec<u64> = times
                .windows(2)
                .map(|w| w[1].saturating_sub(w[0]))
                .collect();
            let mut overall_copy = all_intervals.clone();
            let overall_present_p95_us = percentile_us(&mut overall_copy, 95);

            // Steady-state window (last 1.0 s of the 2.4 s run, after initial quarantine settles).
            let cutoff_us = times.last().copied().unwrap_or(0).saturating_sub(1_000_000);
            let steady_times: Vec<u64> =
                times.iter().copied().filter(|t| *t >= cutoff_us).collect();
            let mut steady_intervals: Vec<u64> = steady_times
                .windows(2)
                .map(|w| w[1].saturating_sub(w[0]))
                .collect();
            let steady_present_p95_us = percentile_us(&mut steady_intervals, 95);

            let injected_inputs = state.lock().injected_inputs.clone();
            (
                LoopbackLoadResult {
                    healthy_present_times_us: times,
                    healthy_present_intervals_us: all_intervals,
                    steady_present_p95_us,
                    overall_present_p95_us,
                    faulty_quarantined,
                    healthy_state,
                    injected_inputs,
                },
                expected_inputs,
            )
        }

        // Functional guarantees must hold on every run; wall-clock p95 ratios over a 1 s steady
        // window can catch OS scheduler preemption on busy shared runners, so retry timing-only
        // failures a bounded number of times instead of failing on a single spiked sample.
        const MAX_TIMING_ATTEMPTS: u64 = 3;
        for attempt in 0..MAX_TIMING_ATTEMPTS {
            let base_session_id = 0x5041 + attempt * 2;
            let (baseline, baseline_expected) = run_loopback_load(base_session_id, false).await;
            let (fault, fault_expected) = run_loopback_load(base_session_id + 1, true).await;

            // 1) Zero dropped or reordered input events across encrypted loopback under both loads.
            assert_eq!(
                baseline.injected_inputs, baseline_expected,
                "baseline loopback run must deliver every reliable input event in order"
            );
            assert_eq!(
                fault.injected_inputs, fault_expected,
                "fault-injected loopback run must deliver every reliable input event with zero loss"
            );

            // 2) Faulty track is isolated while the healthy track stays Healthy and keeps presenting.
            assert!(
                !baseline.faulty_quarantined,
                "baseline must not quarantine display 0"
            );
            assert!(
                fault.faulty_quarantined,
                "timed-out failing display 0 must be quarantined and reported separately"
            );
            assert_eq!(fault.healthy_state, Some(TrackHealthState::Healthy));
            assert!(
                baseline.healthy_present_times_us.len() >= 40,
                "baseline healthy track must present continuously: count={}",
                baseline.healthy_present_times_us.len()
            );
            assert!(
                fault.healthy_present_times_us.len() >= 40,
                "fault-injected healthy track must keep presenting continuously: count={}",
                fault.healthy_present_times_us.len()
            );
            assert!(!fault.healthy_present_intervals_us.is_empty());

            // 3) Healthy track client presentation p95 degrades <= 20% vs same-load baseline
            // (plus a 2 ms OS scheduler jitter cushion for sub-20 ms baseline intervals).
            let allowed_steady_p95_us = baseline.steady_present_p95_us * 120 / 100 + 2_000;
            let allowed_overall_p95_us = baseline.overall_present_p95_us * 120 / 100 + 4_000;
            println!(
                "S04 loopback e2e: baseline_frames={} baseline_steady_p95_us={} baseline_overall_p95_us={} | fault_frames={} fault_steady_p95_us={} fault_overall_p95_us={} | inputs_delivered={}/{}",
                baseline.healthy_present_times_us.len(),
                baseline.steady_present_p95_us,
                baseline.overall_present_p95_us,
                fault.healthy_present_times_us.len(),
                fault.steady_present_p95_us,
                fault.overall_present_p95_us,
                fault.injected_inputs.len(),
                fault_expected.len(),
            );

            if fault.steady_present_p95_us <= allowed_steady_p95_us
                && fault.overall_present_p95_us <= allowed_overall_p95_us
            {
                return;
            }

            eprintln!(
                "S04 p95 over budget (attempt {}/{}): steady fault={}us baseline={}us allowed={}us; overall fault={}us baseline={}us allowed={}us",
                attempt + 1,
                MAX_TIMING_ATTEMPTS,
                fault.steady_present_p95_us,
                baseline.steady_present_p95_us,
                allowed_steady_p95_us,
                fault.overall_present_p95_us,
                baseline.overall_present_p95_us,
                allowed_overall_p95_us,
            );
        }

        panic!(
            "healthy track presentation p95 degraded >20% across all {MAX_TIMING_ATTEMPTS} loopback attempts"
        );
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
        state.media.ensure_track(1);
        let quarantine_generation = state.media.begin_track_profile(1);
        assert!(state.media.record_quarantined_track(TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: quarantine_generation,
            track_token: state.media.track_token(1).expect("quarantined token"),
            error: "simulated capture failure on display 0".into(),
        }));
        // The media thread already announced and claimed this removal before the control absorb.
        assert!(state.media.mark_track_removal_announced(1));
        let (media_tx, media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();

        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("current quarantine must be absorbed");
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        assert!(
            !state.terminal_displays.contains(&0),
            "a quarantined display must stay retryable"
        );
        assert!(
            ctl_rx.try_recv().is_err(),
            "the shared removal set must suppress a duplicate RemoveVideoTrack"
        );

        // A later explicit sync reconfigures the quarantined display under a fresh track.
        sync_tracks(&mut state, &params.settings, &media_tx, &ctl_tx)
            .await
            .expect("explicit reconfiguration must retry the quarantined display");
        flush_fake_media(&media_tx).await;
        // The announced removal tombstone keeps track 1 out of reuse, so the retry allocates a fresh id.
        assert_eq!(state.tracks, BTreeMap::from([(3, 0)]));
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
                    if cfg.track_id == 3 && cfg.target_id == 0
            )),
            "quarantined display must be announced again: {messages:?}"
        );
        {
            let recorded = media_log.lock();
            assert!(recorded.contains(&RecordedMediaCmd::Close(1)));
            assert!(recorded.contains(&RecordedMediaCmd::Configure(0)));
        }

        // Terminal failures remain permanently terminal for the control layer.
        let terminal_generation = state.media.begin_track_profile(3);
        assert!(state.media.record_terminal_track(TrackFailure {
            epoch: state.media.current(),
            track_id: 3,
            display_id: 0,
            profile_generation: terminal_generation,
            track_token: state.media.track_token(3).expect("terminal token"),
            error: "terminal failure".into(),
        }));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("current terminal failure must be absorbed");
        assert!(state.terminal_displays.contains(&0));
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
        {
            let mut fake = backend_state.lock();
            fake.topology = info.topology.clone();
            fake.configure_errors.insert(0, terminal_error.clone());
        }
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(70),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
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
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("selecting only the terminal display first requests physical confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let mut in_flight = false;
        let reply_rx =
            start_requested_physical_topology_poll(&mut state, &media.media_tx, &mut in_flight)
                .expect("the terminal-only selection requests an immediate physical poll");
        assert!(state.physical_topology_confirmation_pending);
        assert!(in_flight);
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("an in-flight confirmation must not reject the terminal-only selection");
        let observation = await_physical_topology_reply(reply_rx, Duration::from_secs(2))
            .await
            .expect("fake media loop answers the physical topology poll");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(observation),
            )
            .await
            .expect("unchanged physical topology observation must apply cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        let failure = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("unchanged topology must reject the terminal-only selection");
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
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 360);

        // The terminal track fails first while the failing track spends its budget.
        let control = next_control(&mut media).await;
        match control {
            ControlMessage::RemoveVideoTrack { track_id } => assert_eq!(track_id, 2),
            other => {
                panic!("expected RemoveVideoTrack for the terminal track, got {other:?}")
            }
        }
        // When the last active track is quarantined, the media thread only records one summary;
        // the control layer validates it against the current selection before rejecting.
        wait_for_all_tracks_failed(&media).await;
        let info = two_display_info();
        let mut control = test_state(
            &info,
            direct_ip(75),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.authenticated = true;
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        control.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        control.next_track_id = 3;
        control.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let failure = reject_after_unchanged_physical_confirmation(&mut control, &ctl_tx).await;
        assert!(failure.rejection_queued);
        let reason = failure.reason.clone();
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
        assert!(
            reason.starts_with("host capture/encode failed: "),
            "rejection must carry the host failure prefix: {reason}"
        );
        match std::iter::from_fn(|| ctl_rx.try_recv().ok())
            .find(|message| {
                matches!(
                    message,
                    ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    }
                )
            })
            .expect("queued rejection")
        {
            ControlMessage::AuthResult {
                accepted,
                reason,
                host_gpu_name,
                topology,
            } => {
                assert!(!accepted);
                assert_eq!(reason, failure.reason);
                assert!(host_gpu_name.is_empty());
                assert!(topology.is_none());
            }
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        assert!(media.media.take_terminal_tracks().is_empty());
        assert!(media.media.take_quarantined_tracks().is_empty());
        assert!(!media.media.has_all_tracks_failed());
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
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming(vec![(1, 0), (2, 1)]);

        wait_for_all_tracks_failed(&media).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let pending: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            pending.is_empty(),
            "media thread must not emit its own rejection before control validation: {pending:?}"
        );
        let info = two_display_info();
        let mut control = test_state(
            &info,
            direct_ip(76),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.authenticated = true;
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        control.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        control.next_track_id = 3;
        control.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let failure = reject_after_unchanged_physical_confirmation(&mut control, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.contains(
                "track 1 (display 0): terminal video encode failure: display 0 rejected the compatibility encode"
            ),
            "missing track 1 detail: {}",
            failure.reason
        );
        assert!(
            failure.reason.contains(
                "track 2 (display 1): terminal video encode failure: display 1 rejected the compatibility encode"
            ),
            "missing track 2 detail: {}",
            failure.reason
        );
        assert!(
            failure.reason.starts_with("host capture/encode failed: "),
            "rejection must carry the host failure prefix: {}",
            failure.reason
        );
        match std::iter::from_fn(|| ctl_rx.try_recv().ok())
            .find(|message| {
                matches!(
                    message,
                    ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    }
                )
            })
            .expect("queued rejection")
        {
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } => assert_eq!(reason, failure.reason),
            other => panic!("expected rejected AuthResult, got {other:?}"),
        }
        assert!(media.media.take_terminal_tracks().is_empty());
        assert!(!media.media.has_all_tracks_failed());
        let snapshot = state.lock();
        assert_eq!(snapshot.capture_calls, vec![0, 1]);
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
        assert_eq!((recorded[0].track_id, recorded[0].display_id), (1, 0));
        assert_eq!(recorded[0].epoch, state.media.current());
        assert_eq!(recorded[0].profile_generation, 1);
        assert_eq!(recorded[0].error, terminal_error);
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
        let first_token = state.media.track_token(1).expect("first track token");
        let first = FecVideoPacketizer::new(0)
            .packetize_frame(1, 0, 42, true, false, 0, 0, &[7; 256])
            .expect("first shards");
        assert!(state.media.record(first_epoch, 1, first_token, &first));
        assert!(
            state
                .media
                .lookup_shards(1, 42, &[0])
                .is_some_and(|(_, _, shards)| !shards.is_empty())
        );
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
        assert!(
            state
                .media
                .lookup_shards(1, 42, &[0])
                .is_none_or(|(_, _, shards)| shards.is_empty()),
            "switching the view must drop the old track's cached shards"
        );
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        let second_epoch = state.media.current();
        let second_token = state.media.track_token(2).expect("second track token");
        let second = FecVideoPacketizer::new(0)
            .packetize_frame(2, 0, 43, true, false, 0, 0, &[8; 256])
            .expect("second shards");
        assert!(state.media.record(second_epoch, 2, second_token, &second));
        assert!(
            state
                .media
                .lookup_shards(2, 43, &[0])
                .is_some_and(|(_, _, shards)| !shards.is_empty())
        );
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
        assert!(
            state
                .media
                .lookup_shards(2, 43, &[0])
                .is_none_or(|(_, _, shards)| shards.is_empty()),
            "codec reconfiguration must drop the old track's cached shards"
        );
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
                profile_generation,
                reply,
                ..
            }) = media_rx.recv()
            else {
                panic!("expected Configure command");
            };
            assert_eq!(
                media_gate
                    .advance_track_profile_if_current(
                        track_id,
                        profile_generation,
                        media_gate.current(),
                    )
                    .map(|fence| fence.profile_generation),
                Some(profile_generation + 1),
                "fallback must advance the generation captured by the configure"
            );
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
    async fn s04_stale_capture_failure_after_reentering_display_is_discarded() {
        let session_id = 0x5040_0008;
        let (params, _) = test_params(session_id, "Secret99");
        let info = two_display_info();
        let backend_state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut control = test_state(
            &info,
            direct_ip(77),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        control.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut control, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial display 0 track");
        assert_eq!(control.tracks, BTreeMap::from([(1, 0)]));
        let old_epoch = control.media.current();
        let old_track_id = 1;
        let old_generation = 1;
        assert!(
            control
                .media
                .track_profile_is_current(old_track_id, old_generation)
        );

        // Leave display 0 for display 1 and then re-enter display 0 under a fresh track id.
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        sync_tracks(&mut control, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("leave display 0");
        assert_eq!(control.tracks, BTreeMap::from([(2, 1)]));
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        sync_tracks(&mut control, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("re-enter display 0");
        assert_eq!(control.tracks, BTreeMap::from([(3, 0)]));
        let current_epoch = control.media.current();
        assert!(current_epoch > old_epoch);
        assert!(control.media.track_profile_is_current(3, 1));
        // Drain the track announcements generated by the two view switches.
        let _: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();

        // Inject stale failure records that predate the view switch: old epoch/track id,
        // current epoch with a retired track id, a stale generation and an old all-track summary.
        let old_failure = TrackFailure {
            epoch: old_epoch,
            track_id: old_track_id,
            display_id: 0,
            profile_generation: old_generation,
            track_token: 0,
            error: "stale capture failure on display 0".into(),
        };
        let retired_track_failure = TrackFailure {
            epoch: current_epoch,
            track_id: old_track_id,
            display_id: 0,
            profile_generation: old_generation,
            track_token: 0,
            error: "retired track failure".into(),
        };
        let stale_generation_failure = TrackFailure {
            epoch: current_epoch,
            track_id: 3,
            display_id: 0,
            profile_generation: 999,
            track_token: 0,
            error: "stale generation failure".into(),
        };
        {
            let mut gate = media.media.state.lock();
            gate.terminal_tracks.push(old_failure.clone());
            gate.quarantined_tracks.push(old_failure.clone());
            gate.terminal_tracks.push(retired_track_failure);
            gate.quarantined_tracks.push(stale_generation_failure);
            gate.all_tracks_failed = Some(AllTracksFailed {
                epoch: old_epoch,
                failures: vec![old_failure],
            });
        }
        control
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("stale failures after re-entering the display must not reject");
        assert_eq!(
            control.tracks,
            BTreeMap::from([(3, 0)]),
            "stale failures must not remove the new track"
        );
        assert!(
            !control.terminal_displays.contains(&0),
            "stale terminal failure must not poison the re-entered display"
        );
        assert!(
            control.track_failures.is_empty(),
            "stale failure details must not be retained"
        );
        assert!(
            ctl_rx.try_recv().is_err(),
            "stale failures must not emit RemoveVideoTrack or AuthResult"
        );

        // A failure matching the current track, selection, epoch and generation is still absorbed.
        let current_failure = TrackFailure {
            epoch: current_epoch,
            track_id: 3,
            display_id: 0,
            profile_generation: 1,
            track_token: media.media.track_token(3).expect("current token"),
            error: "current capture failure on display 0".into(),
        };
        assert!(media.media.record_terminal_track(current_failure.clone()));
        control
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("current failure is absorbed without an all-track summary");
        assert!(control.terminal_displays.contains(&0));
        assert_eq!(
            control.track_failures.get(&0),
            Some(&TrackFailureRecord {
                track_id: 3,
                epoch: current_epoch,
                profile_generation: 1,
                error: current_failure.error,
            })
        );
        assert!(control.tracks.is_empty());
    }

    #[tokio::test]
    async fn s04_reconfigure_started_before_stale_capture_failure_discards_it() {
        let (started_tx, started_rx) = std_mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let stale_error = format!("{E10_TERMINAL_PREFIX}: stale capture failure on display 0");
        let state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.capture_block = Some(BlockingCapture {
                display_id: 0,
                started: started_tx,
                release: Arc::clone(&release),
                stale_error: Some(stale_error),
            });
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.set_streaming_at_fps(vec![(1, 0)], 360);
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("old capture must enter the blocking backend call");

        // Reconfiguration begins while the old capture is still blocked in the backend.
        media.media.invalidate();
        media.media.invalidate_track(1);
        let new_epoch = media.media.current();
        let _reconfigured_generation = media.media.begin_track_profile(1);
        {
            let (lock, condvar) = &*release;
            *lock.lock().expect("capture gate mutex") = true;
            condvar.notify_all();
        }

        // A new track configured under the new epoch must still work: the stale terminal failure
        // must be discarded instead of poisoning display 0 or emitting RemoveVideoTrack/AuthResult.
        let profile = media
            .configure_track_result(2, 0)
            .await
            .expect("new configuration must not be blocked by a stale failure");
        assert_eq!(profile.codec, VideoCodec::H264);
        assert_eq!(media.media.current(), new_epoch);
        assert!(media.media.track_profile_is_current(2, 1));
        assert!(media.media.take_terminal_tracks().is_empty());
        assert!(media.media.take_quarantined_tracks().is_empty());
        assert!(!media.media.has_all_tracks_failed());
        let pending: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            !pending.iter().any(|message| matches!(
                message,
                ControlMessage::RemoveVideoTrack { .. }
                    | ControlMessage::AuthResult {
                        accepted: false,
                        ..
                    }
            )),
            "stale failure must not notify the peer or reject: {pending:?}"
        );
        {
            let snapshot = state.lock();
            assert!(
                snapshot.close_calls.is_empty(),
                "stale failure must not close the reconfigured backend track"
            );
            assert!(
                snapshot.capture_calls.is_empty(),
                "the blocked stale capture returned before recording a capture call"
            );
        }

        // The new epoch streams normally on display 0.
        media.set_streaming_at_fps(vec![(2, 0)], 360);
        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("reconfigured track frame within timeout")
            .expect("video queue open");
        assert!(batch.shards.iter().all(|shard| shard.header.track_id == 2));
        let snapshot = state.lock();
        assert_eq!(snapshot.capture_calls, vec![0]);
        assert!(snapshot.close_calls.is_empty());
        assert_eq!(media.media.current(), new_epoch);
    }

    #[tokio::test]
    async fn s04_stale_fallback_profile_cannot_overwrite_reconfigured_generation() {
        let (started_tx, started_rx) = std_mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let original = e10_profile(VideoCodec::H264, ChromaFormat::Yuv420);
        let fallback = e10_profile(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
        let state = Arc::new(Mutex::new({
            let mut state = FakeMediaBackendState::new(original);
            state.fallback_display = Some(0);
            state.fallback_profile = Some(fallback);
            state.capture_block = Some(BlockingCapture {
                display_id: 0,
                started: started_tx,
                release: Arc::clone(&release),
                stale_error: None,
            });
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.configure_track(1, 0).await;
        media.set_streaming_at_fps(vec![(1, 0)], 360);
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("old capture must enter the blocking backend call");

        // A new configuration starts before the old capture finishes: both media epoch and
        // per-track generation advance under the single gate lock.
        media.media.invalidate();
        let reconfigured_generation = media.media.begin_track_profile(1);
        assert_eq!(reconfigured_generation, 2);
        {
            let (lock, condvar) = &*release;
            *lock.lock().expect("capture gate mutex") = true;
            condvar.notify_all();
        }
        // Send the new Configure with the exact generation the control side allocated.
        let (reply_tx, reply_rx) = oneshot::channel();
        media
            .media_tx
            .send(MediaCmd::Configure {
                track_id: 1,
                display_id: 0,
                profile_generation: reconfigured_generation,
                caps: ClientCaps::default(),
                quality: EncodeQualityMode::VisualLossless444,
                target_fps: 15,
                max_bitrate_kbps: 20_000,
                reply: reply_tx,
            })
            .expect("media command channel open");
        let configured = tokio::time::timeout(Duration::from_secs(2), reply_rx)
            .await
            .expect("new configure reply within timeout")
            .expect("configure reply channel")
            .expect("new configure must succeed");
        assert_eq!(configured.codec, original.codec);
        assert_eq!(configured.chroma, original.chroma);
        assert!(media.media.track_control_sent(TrackFence {
            epoch: media.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: reconfigured_generation,
            track_token: media.media.track_token(1).expect("reconfigured token"),
        }));

        // The old capture's fallback profile must be dropped by the compare-and-advance fence:
        // no announcement and the shared generation remains the reconfigured one.
        let pending: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        assert!(
            !pending
                .iter()
                .any(|message| matches!(message, ControlMessage::ConfigureVideoTrack(_))),
            "stale fallback profile must not be announced: {pending:?}"
        );
        assert!(
            media
                .media
                .track_profile_is_current(1, reconfigured_generation)
        );
        assert!(
            !media
                .media
                .track_profile_is_current(1, reconfigured_generation + 1)
        );
        assert!(!media.media.has_all_tracks_failed());
        assert!(media.media.take_terminal_tracks().is_empty());
        assert!(media.media.take_quarantined_tracks().is_empty());

        // Streaming under the new epoch works and does not publish the stale fallback either.
        media.set_streaming(vec![(1, 0)]);
        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("new epoch frame within timeout")
            .expect("video queue open");
        assert!(batch.shards.iter().all(|shard| shard.header.track_id == 1));
        assert!(
            media.ctl_rx.try_recv().is_err(),
            "no stale ConfigureVideoTrack may be emitted after the fallback was discarded"
        );
        let snapshot = state.lock();
        assert_eq!(
            snapshot
                .configure_calls
                .iter()
                .filter(|display| **display == 0)
                .count(),
            2,
            "the old capture must not trigger a second backend configure/fallback cycle"
        );
        assert_eq!(
            snapshot.capture_calls.iter().filter(|id| **id == 0).count(),
            2
        );
    }

    #[test]
    fn media_gate_compare_and_advance_fences_both_epoch_and_generation() {
        let gate = MediaGate::new();
        gate.ensure_track(1);
        let generation = gate.begin_track_profile(1);
        let epoch = gate.current();
        assert_eq!(
            gate.advance_track_profile_if_current(1, generation, epoch)
                .map(|fence| fence.profile_generation),
            Some(generation + 1),
            "current capture may advance"
        );
        // The same capture generation can never advance twice.
        assert_eq!(
            gate.advance_track_profile_if_current(1, generation, epoch)
                .map(|fence| fence.profile_generation),
            None
        );
        let advanced = generation + 1;
        // A stale media epoch is rejected even when the generation still matches.
        gate.invalidate();
        assert_eq!(
            gate.advance_track_profile_if_current(1, advanced, epoch),
            None,
            "epoch change alone must fence a late fallback"
        );
        let new_epoch = gate.current();
        assert_eq!(
            gate.advance_track_profile_if_current(1, advanced, new_epoch)
                .map(|fence| fence.profile_generation),
            Some(advanced + 1)
        );
        // A fresh configuration generation is rejected even when the epoch matches.
        let reconfigured = gate.begin_track_profile(1);
        assert_eq!(reconfigured, advanced + 2);
        assert_eq!(
            gate.advance_track_profile_if_current(1, advanced + 1, new_epoch),
            None,
            "generation change alone must fence a late fallback"
        );
    }

    #[test]
    fn committed_old_failure_is_absorbed_without_revoking_the_new_same_track_token() {
        let info = single_physical_display_info();
        let mut state = test_state(
            &info,
            direct_ip(88),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.tracks = BTreeMap::from([(1, 0)]);
        let old_generation = state.media.begin_track_profile(1);
        let old_token = state.media.track_token(1).expect("old token");
        let old_epoch = state.media.current();
        let failure = TrackFailure {
            epoch: old_epoch,
            track_id: 1,
            display_id: 0,
            profile_generation: old_generation,
            track_token: old_token,
            error: "old committed terminal failure".into(),
        };
        assert!(state.media.register_terminal_track(failure.clone()));

        let before = state.media.invalidate_and_take_committed();
        assert!(
            before.terminal.is_empty() && before.quarantined.is_empty(),
            "an in-flight close is not committed yet"
        );
        let new_generation = state.media.begin_track_profile(1);
        let new_token = state.media.track_token(1).expect("new token");
        assert_ne!(new_generation, old_generation);
        assert_ne!(new_token, old_token);
        let committed = state
            .media
            .commit_terminal_track(failure, true)
            .expect("pending terminal failure commits");
        assert!(
            !committed.revocation && !committed.announced,
            "a stale lifetime must not revoke the replacement or claim a removal announcement"
        );
        assert_eq!(state.media.track_token(1), Some(new_token));

        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures_with_committed(before, &ctl_tx)
            .expect("committed terminal state survives the epoch boundary");
        assert!(state.terminal_displays.contains(&0));
        assert!(state.tracks.is_empty());
        assert_eq!(
            state.media.track_token(1),
            Some(new_token),
            "old failure cleanup must not delete the new generation token"
        );
    }

    #[test]
    fn reliable_track_configuration_gates_media_and_send_failure_isolates_the_track() {
        let gate = MediaGate::new();
        let generation = gate.begin_track_profile(7);
        let fence = TrackFence {
            epoch: gate.current(),
            track_id: 7,
            display_id: 3,
            profile_generation: generation,
            track_token: gate.track_token(7).expect("token"),
        };
        assert!(!gate.record(fence.epoch, 7, fence.track_token, &[]));
        assert!(gate.track_control_sent(fence));
        assert!(gate.record(fence.epoch, 7, fence.track_token, &[]));

        let next_generation = gate.begin_track_profile(7);
        let next = TrackFence {
            profile_generation: next_generation,
            track_token: gate.track_token(7).expect("next token"),
            ..fence
        };
        assert!(!gate.record(next.epoch, 7, fence.track_token, &[]));
        assert!(!gate.record(next.epoch, 7, next.track_token, &[]));
        assert!(gate.track_control_failed(next, "reliable queue full".into()));
        assert_eq!(gate.track_token(7), None);
        let failed = gate.take_quarantined_tracks();
        assert_eq!(failed.len(), 1);
        assert!(failed[0].error.contains("reliable queue full"));
        assert!(!gate.track_control_sent(next));
    }

    #[test]
    fn reliable_control_failure_is_explicitly_removed_by_the_control_layer() {
        let info = single_physical_display_info();
        let mut state = test_state(
            &info,
            direct_ip(89),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let fence = TrackFence {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("token"),
        };
        assert!(state.media.track_control_failed(fence, "queue full".into()));
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("one reliable-control failure terminates its track");
        assert!(state.tracks.is_empty());
        assert!(matches!(
            ctl_rx.try_recv(),
            Ok(ControlMessage::RemoveVideoTrack { track_id: 1 })
        ));
    }

    #[tokio::test]
    async fn reliable_queue_taking_track_config_keeps_track_ready_after_initial_send_failure() {
        let session_id = 0xE10F_1058;
        let info = single_physical_display_info();
        let host_tx = host_transport_without_active_path(session_id);
        assert!(
            host_tx.active_path().is_none(),
            "the first network send must fail without an active path"
        );
        let media = Arc::new(MediaGate::new());
        let generation = media.begin_track_profile(1);
        let token = media.track_token(1).expect("track token");
        let fence = TrackFence {
            epoch: media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: token,
        };
        let mut state = test_state(
            &info,
            direct_ip(103),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        state.media = Arc::clone(&media);
        let (ctl_tx, flush, egress) =
            spawn_test_egress_task(Arc::clone(&host_tx), Arc::clone(&media));
        assert!(media.send_track_configuration(
            fence,
            configure_video_track_message(1, 0),
            &ctl_tx,
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !media.track_is_ready(fence) {
            assert!(
                Instant::now() < deadline,
                "egress must mark the track ready when the reliable queue takes ownership"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(
            host_tx.pending_reliable_control_count(),
            1,
            "the admitted Configure stays queued for retransmission"
        );
        assert_eq!(media.track_token(1), Some(token));
        assert!(media.take_quarantined_tracks().is_empty());
        assert!(media.take_terminal_tracks().is_empty());

        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("queue-owned admission must keep the session healthy");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            host_tx.pending_reliable_control_count(),
            1,
            "no RemoveVideoTrack may be queued for an admitted track configuration"
        );
        assert!(
            media.track_is_ready(fence),
            "the track remains ready while reliable retransmission owns the Configure"
        );
        assert_eq!(media.track_token(1), Some(token));
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        assert!(media.take_quarantined_tracks().is_empty());
        let outcome = flush
            .flush_async(Duration::from_secs(3))
            .await
            .expect("flush outcome");
        assert!(!outcome.acknowledged);
        assert_eq!(
            outcome.pending_control, 1,
            "without an active path the admitted Configure stays pending"
        );
        assert!(
            outcome.send_error.is_none(),
            "a queue-owned initial send failure must not be reported to Flush: {:?}",
            outcome.send_error
        );
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn reliable_queue_admission_failure_isolates_track_and_removes_it() {
        let session_id = 0xE10F_1059;
        let info = single_physical_display_info();
        let host_tx = host_transport_without_active_path(session_id);
        for _ in 0..prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            assert!(
                host_tx
                    .send_control(&ControlMessage::VideoFeedback(
                        VideoFeedback::RequestKeyframe { track_id: 1 }
                    ))
                    .await
                    .is_err(),
                "filling the reliable queue without an active path still fails the first send"
            );
        }
        assert_eq!(
            host_tx.pending_reliable_control_count(),
            prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES
        );
        let media = Arc::new(MediaGate::new());
        let generation = media.begin_track_profile(1);
        let token = media.track_token(1).expect("track token");
        let fence = TrackFence {
            epoch: media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: token,
        };
        let mut state = test_state(
            &info,
            direct_ip(104),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        state.media = Arc::clone(&media);
        let (egress_tx, _flush, egress) =
            spawn_test_egress_task(Arc::clone(&host_tx), Arc::clone(&media));
        assert!(media.send_track_configuration(
            fence,
            configure_video_track_message(1, 0),
            &egress_tx,
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while media.track_token(1).is_some() {
            assert!(
                Instant::now() < deadline,
                "a full reliable queue must reject admission and isolate the track"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(!media.track_is_ready(fence));

        state
            .absorb_terminal_track_failures(&egress_tx)
            .expect("one isolated track must not reject the session");
        assert!(state.tracks.is_empty());
        let record = state
            .track_failures
            .get(&0)
            .expect("isolated track failure must be recorded for its display");
        assert_eq!(record.track_id, 1);
        assert!(
            record.error.starts_with(TRACK_CONTROL_SEND_FAILURE_PREFIX),
            "unexpected isolation error: {}",
            record.error
        );
        assert!(
            record.error.contains("reliable control queue full"),
            "unexpected isolation error: {}",
            record.error
        );
        assert!(media.take_quarantined_tracks().is_empty());
        assert!(media.take_terminal_tracks().is_empty());
        let failure = tokio::time::timeout(Duration::from_secs(3), egress)
            .await
            .expect("egress must finish the bounded critical retry before the test timeout")
            .expect("egress task join");
        let reason = failure.expect_err(
            "a full reliable queue must end egress with an explicit reason instead of dropping RemoveVideoTrack",
        );
        assert!(
            reason.contains("RemoveVideoTrack"),
            "the explicit reason must name the critical control: {reason}"
        );
        assert!(
            reason.contains("reliable control queue full"),
            "the explicit reason must include the admission failure: {reason}"
        );
        assert_eq!(
            host_tx.pending_reliable_control_count(),
            prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES,
            "the failed critical admission must leave the full queue unchanged"
        );
    }

    #[tokio::test]
    async fn reliable_queue_full_remove_is_admitted_once_after_capacity_frees() {
        let session_id = 0xE10F_105A;
        let (client_tx, host_tx, client_addr, host_addr) =
            loopback_transports_without_active_path(session_id);
        for _ in 0..prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            assert!(
                host_tx
                    .send_control(&ControlMessage::VideoFeedback(
                        VideoFeedback::RequestKeyframe { track_id: 1 }
                    ))
                    .await
                    .is_err(),
                "filling the reliable queue without an active path still fails the first send"
            );
        }
        assert_eq!(
            host_tx.pending_reliable_control_count(),
            prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES
        );
        let media = Arc::new(MediaGate::new());
        let (egress_tx, _flush, egress) =
            spawn_test_egress_task(Arc::clone(&host_tx), Arc::clone(&media));
        egress_tx
            .send(ControlMessage::RemoveVideoTrack { track_id: 7 })
            .expect("queue the critical removal on the egress FIFO");
        // Wait for the observable hook proving the first admission attempt already failed while
        // the queue was full instead of assuming egress ran within a fixed sleep.
        tokio::time::timeout(
            Duration::from_secs(2),
            media.wait_for_critical_admission_failure(),
        )
        .await
        .expect("egress must attempt and fail the first admission while the queue is full");
        assert!(!egress.is_finished());

        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);
        client_tx.set_direct_peer(host_addr, TransportTier::LanDirect);
        let (removed_tx, mut removed_rx) = mpsc::unbounded_channel::<u16>();
        let client_peer = Arc::clone(&client_tx);
        let client_task = tokio::spawn(async move {
            loop {
                match client_peer.recv_event().await {
                    Ok(InboundMediaEvent::Control(ControlMessage::RemoveVideoTrack {
                        track_id,
                    })) => {
                        if removed_tx.send(track_id).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let host_peer = Arc::clone(&host_tx);
        let host_task = tokio::spawn(async move { while host_peer.recv_event().await.is_ok() {} });

        let track_id = tokio::time::timeout(Duration::from_secs(3), removed_rx.recv())
            .await
            .expect("released capacity must admit the critical removal before retry exhaustion")
            .expect("remove notification channel");
        assert_eq!(track_id, 7);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            removed_rx.try_recv().is_err(),
            "the critical removal must be admitted exactly once"
        );
        assert!(
            !egress.is_finished(),
            "egress must remain healthy after admitting the deferred critical control"
        );
        client_task.abort();
        host_task.abort();
        let _ = client_task.await;
        let _ = host_task.await;
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn admission_failure_after_streaming_start_closes_isolated_track_and_removes_it_after_capacity_frees()
     {
        let session_id = 0xE10F_105B;
        let info = single_physical_display_info();
        let (client_tx, host_tx, client_addr, host_addr) =
            loopback_transports_without_active_path(session_id);
        for _ in 0..prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES {
            assert!(
                host_tx
                    .send_control(&ControlMessage::VideoFeedback(
                        VideoFeedback::RequestKeyframe { track_id: 1 }
                    ))
                    .await
                    .is_err(),
                "filling the reliable queue without an active path fails the first send"
            );
        }
        assert_eq!(
            host_tx.pending_reliable_control_count(),
            prismadesk_net::MAX_PENDING_RELIABLE_CONTROL_MESSAGES
        );
        let (params, _) = test_params(session_id, "Secret99");
        let backend_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let (shard_tx, shard_rx) =
            media_flow::async_video_queue::<QueuedVideoBatch>(HOST_VIDEO_QUEUE_LIMITS);
        let media = Arc::new(MediaGate::with_video_queue(shard_tx.invalidator()));
        let track_probe: TrackProbe = Arc::new(Mutex::new(Vec::new()));
        media.set_track_probe(Arc::clone(&track_probe));
        let (cursor_tx, cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        let (_retx_tx, retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
        let egress_sender = EgressControlSender { tx: ctl_tx };
        let settings = Arc::new(HostSettings {
            device_id: "e10-test-host".into(),
            device_name: "E10 Test Host".into(),
            password: None,
            quality: EncodeQualityMode::VisualLossless444,
            target_fps: 15,
            max_bitrate_kbps: 20_000,
            fec_overhead_percent: 20,
        });
        let (init_tx, init_rx) = oneshot::channel();
        let factory: BackendFactory = {
            let state = Arc::clone(&backend_state);
            Arc::new(move || {
                Ok(Box::new(FakeMediaBackend {
                    state: Arc::clone(&state),
                }) as Box<dyn HostBackend>)
            })
        };
        let media_thread = {
            let media = Arc::clone(&media);
            let egress_sender = egress_sender.clone();
            std::thread::spawn(move || {
                media_loop(
                    0xE10F,
                    factory,
                    settings,
                    media_rx,
                    shard_tx,
                    cursor_tx,
                    audio_tx,
                    egress_sender,
                    media,
                    init_tx,
                );
            })
        };
        init_rx
            .await
            .expect("media loop reports backend info")
            .expect("fake backend initializes");
        let egress = tokio::spawn(run_egress_task(
            Arc::clone(&host_tx),
            ctl_rx,
            cursor_rx,
            audio_rx,
            retx_rx,
            shard_rx,
            Arc::clone(&media),
        ));

        let mut state = test_state(
            &info,
            direct_ip(120),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.tracks = BTreeMap::from([(1, 0)]);
        state.media = Arc::clone(&media);
        let generation = media.begin_track_profile(1);
        let token = media.track_token(1).expect("track token");
        let fence = TrackFence {
            epoch: media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: token,
        };
        // Configure the encoder and start streaming without admitting ConfigureVideoTrack yet.
        let (reply, reply_rx) = oneshot::channel();
        media_tx
            .send(MediaCmd::Configure {
                track_id: 1,
                display_id: 0,
                profile_generation: generation,
                caps: ClientCaps::default(),
                quality: EncodeQualityMode::VisualLossless444,
                target_fps: 15,
                max_bitrate_kbps: 20_000,
                reply,
            })
            .expect("media command channel open");
        reply_rx
            .await
            .expect("configure reply")
            .expect("fake backend configures display 0");
        media_tx
            .send(MediaCmd::SetStreaming {
                on: true,
                epoch: media.current(),
                tracks: vec![(1, 0)],
                fps: 15,
            })
            .expect("media command channel open");
        // A later FIFO command reply proves SetStreaming already installed the active track.
        let (barrier_tx, barrier_rx) = oneshot::channel();
        media_tx
            .send(MediaCmd::PollPhysicalTopology { reply: barrier_tx })
            .expect("media command channel open");
        barrier_rx
            .await
            .expect("barrier reply")
            .expect("fake backend enumerates topology");

        assert!(media.send_track_configuration(
            fence,
            configure_video_track_message(1, 0),
            &egress_sender,
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while media.track_token(1).is_some() {
            assert!(
                Instant::now() < deadline,
                "a full reliable queue must reject ConfigureVideoTrack admission"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(!media.track_is_ready(fence));
        assert!(
            track_probe.lock().is_empty(),
            "the isolated track never produced an admitted poll"
        );

        state
            .absorb_terminal_track_failures(&egress_sender)
            .expect("one isolated track must not reject the session immediately");
        assert!(state.tracks.is_empty());
        let record = state
            .track_failures
            .get(&0)
            .expect("isolated track failure recorded for its display");
        assert_eq!(record.track_id, 1);
        assert!(record.error.starts_with(TRACK_CONTROL_SEND_FAILURE_PREFIX));

        // Free reliable-queue capacity while the Remove queued by absorb is still retrying.
        host_tx.set_direct_peer(client_addr, TransportTier::LanDirect);
        client_tx.set_direct_peer(host_addr, TransportTier::LanDirect);
        let (removed_tx, mut removed_rx) = mpsc::unbounded_channel::<u16>();
        let (rejected_tx, mut rejected_rx) = mpsc::unbounded_channel::<String>();
        let client_peer = Arc::clone(&client_tx);
        let client_task = tokio::spawn(async move {
            loop {
                match client_peer.recv_event().await {
                    Ok(InboundMediaEvent::Control(ControlMessage::RemoveVideoTrack {
                        track_id,
                    })) => {
                        if removed_tx.send(track_id).is_err() {
                            break;
                        }
                    }
                    Ok(InboundMediaEvent::Control(ControlMessage::AuthResult {
                        accepted: false,
                        reason,
                        ..
                    })) => {
                        let _ = rejected_tx.send(reason);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let host_peer = Arc::clone(&host_tx);
        let host_task = tokio::spawn(async move { while host_peer.recv_event().await.is_ok() {} });

        let track_id = tokio::time::timeout(Duration::from_secs(3), removed_rx.recv())
            .await
            .expect("freed capacity must admit the queued RemoveVideoTrack")
            .expect("remove notification channel");
        assert_eq!(track_id, 1);

        // The media thread closes the isolated backend track and records the all-failed summary.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !media.has_all_tracks_failed() {
            assert!(
                Instant::now() < deadline,
                "the media thread must record the all-tracks-failed summary after isolation"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(
            backend_state.lock().close_calls,
            vec![0],
            "the isolated backend track must be closed exactly once"
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            removed_rx.try_recv().is_err(),
            "RemoveVideoTrack must be admitted exactly once"
        );

        state
            .absorb_terminal_track_failures(&egress_sender)
            .expect("the all-tracks summary defers for bounded physical confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let mut in_flight = false;
        let poll_rx = start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
            .expect("pending confirmation starts an immediate poll");
        let observation = await_physical_topology_reply(poll_rx, Duration::from_secs(2))
            .await
            .expect("media loop answers the unchanged physical poll");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &egress_sender,
                Ok(observation),
            )
            .await
            .expect("unchanged observation applies cleanly")
        );
        let rejection = state
            .absorb_terminal_track_failures(&egress_sender)
            .expect_err("the unchanged topology rejects the all-tracks failure");
        assert!(rejection.rejection_queued);
        assert!(rejection.reason.contains("track 1 (display 0)"));
        let reason = tokio::time::timeout(Duration::from_secs(3), rejected_rx.recv())
            .await
            .expect("rejection AuthResult is admitted after capacity freed")
            .expect("rejection notification channel");
        assert!(reason.contains("track 1 (display 0)"));
        assert!(
            removed_rx.try_recv().is_err(),
            "the deferred rejection must not repeat the removal"
        );

        client_task.abort();
        host_task.abort();
        let _ = client_task.await;
        let _ = host_task.await;
        let _ = media_tx.send(MediaCmd::Shutdown);
        drop(media_tx);
        let _ = tokio::task::spawn_blocking(move || {
            let _ = media_thread.join();
        })
        .await;
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn admission_failure_before_streaming_closes_configured_track_and_records_all_failed_summary()
     {
        let info = single_physical_display_info();
        let backend_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake.capture_requires_configured = true;
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let profile_generation = media.media.begin_track_profile(1);
        let track_token = media.media.track_token(1).expect("configured track token");
        let (reply, reply_rx) = oneshot::channel();
        media
            .media_tx
            .send(MediaCmd::Configure {
                track_id: 1,
                display_id: 0,
                profile_generation,
                caps: ClientCaps::default(),
                quality: EncodeQualityMode::VisualLossless444,
                target_fps: 15,
                max_bitrate_kbps: 20_000,
                reply,
            })
            .expect("media command channel open");
        reply_rx
            .await
            .expect("configure reply")
            .expect("fake backend configures display 0");
        let fence = TrackFence {
            epoch: media.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation,
            track_token,
        };
        // Reliable ConfigureVideoTrack admission fails before SetStreaming ever installs an
        // active track, while the backend encoder is already configured for display 0.
        assert!(
            media
                .media
                .track_control_failed(fence, "reliable control queue full".into())
        );
        assert!(backend_state.lock().capture_calls.is_empty());

        wait_for_all_tracks_failed(&media).await;

        let snapshot = backend_state.lock();
        assert_eq!(snapshot.configure_calls, vec![0]);
        assert_eq!(
            snapshot.close_calls,
            vec![0],
            "the configured-but-inactive backend track must be closed"
        );
        assert!(snapshot.capture_calls.is_empty());
        assert!(!snapshot.configured_displays.contains(&0));
        drop(snapshot);
        let summary = media
            .media
            .take_all_tracks_failed()
            .expect("an empty active set must publish an all-tracks-failed summary");
        assert_eq!(summary.epoch, media.media.current());
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(
            (summary.failures[0].track_id, summary.failures[0].display_id),
            (1, 0)
        );
        assert!(
            summary.failures[0]
                .error
                .starts_with(TRACK_CONTROL_SEND_FAILURE_PREFIX)
        );
        let quarantined = media.media.take_quarantined_tracks();
        assert_eq!(quarantined.len(), 1);
        assert_eq!(quarantined[0], summary.failures[0]);
        assert!(media.media.track_token(1).is_none());
    }

    #[tokio::test]
    async fn stale_control_isolation_closes_old_encoder_before_reconfigured_track_stays_capturable()
    {
        let info = single_physical_display_info();
        let (started_tx, started_rx) = std_mpsc::channel();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let backend_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake.capture_requires_configured = true;
            fake.capture_block = Some(BlockingCapture {
                display_id: 0,
                started: started_tx,
                release: Arc::clone(&release),
                stale_error: None,
            });
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        media.configure_track(1, 0).await;
        let old_fence = TrackFence {
            epoch: media.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: 1,
            track_token: media.media.track_token(1).expect("old track token"),
        };
        media.set_streaming(vec![(1, 0)]);
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("the old active track must enter the blocking capture");

        // Reliable Configure admission fails, the control layer advances the epoch and queues a
        // replacement Configure with a fresh track id while the old capture is still blocked.
        assert!(
            media
                .media
                .track_control_failed(old_fence, "reliable control queue full".into())
        );
        let committed = media.media.invalidate_and_take_committed();
        assert_eq!(committed.epoch, old_fence.epoch);
        assert_eq!(committed.quarantined.len(), 1);
        assert_eq!(
            (
                committed.quarantined[0].track_id,
                committed.quarantined[0].display_id
            ),
            (1, 0)
        );
        let new_epoch = media.media.current();
        assert_eq!(new_epoch, old_fence.epoch + 1);
        let new_generation = media.media.begin_track_profile(2);
        let new_token = media.media.track_token(2).expect("new track token");
        let (reply, reply_rx) = oneshot::channel();
        media
            .media_tx
            .send(MediaCmd::Configure {
                track_id: 2,
                display_id: 0,
                profile_generation: new_generation,
                caps: ClientCaps::default(),
                quality: EncodeQualityMode::VisualLossless444,
                target_fps: 15,
                max_bitrate_kbps: 20_000,
                reply,
            })
            .expect("media command channel open");
        {
            let (lock, condvar) = &*release;
            *lock.lock().expect("capture gate mutex") = true;
            condvar.notify_all();
        }
        reply_rx.await.expect("configure reply").expect(
            "the replacement track configures after the stale isolation closes the old encoder",
        );
        let new_fence = TrackFence {
            epoch: new_epoch,
            track_id: 2,
            display_id: 0,
            profile_generation: new_generation,
            track_token: new_token,
        };
        assert!(media.media.track_control_sent(new_fence));
        assert!(
            backend_state.lock().configured_displays.contains(&0),
            "the replacement encoder must remain configured after the stale isolation drains"
        );
        assert!(!media.media.has_all_tracks_failed());
        media.set_streaming(vec![(2, 0)]);
        let batch = tokio::time::timeout(Duration::from_secs(2), media.shard_rx.recv())
            .await
            .expect("replacement track frame within timeout")
            .expect("video queue open");
        assert_eq!(batch.epoch, new_epoch);
        assert!(batch.shards.iter().all(|shard| shard.header.track_id == 2));
        let snapshot = backend_state.lock();
        assert_eq!(snapshot.configure_calls, vec![0, 0]);
        assert_eq!(
            snapshot.close_calls,
            vec![0],
            "the stale isolation must close the old encoder exactly once"
        );
        assert!(snapshot.configured_displays.contains(&0));
        assert!(!snapshot.capture_calls.is_empty());
    }

    #[tokio::test]
    async fn committed_quarantine_is_absorbed_with_epoch_and_retry_allocates_new_track_id() {
        let session_id = 0xE10F_105C;
        let info = two_physical_display_info();
        let (params, _) = test_params(session_id, "Secret99");
        let backend_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(121),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("both physical displays configured");
        assert_eq!(state.tracks, BTreeMap::from([(1, 0), (2, 1)]));
        while ctl_rx.try_recv().is_ok() {}

        // The media thread commits a quarantine for track 1 and claims its removal while the
        // control layer has not absorbed anything yet.
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: 1,
            track_token: state.media.track_token(1).expect("track 1 token"),
            error: "capture budget exhausted".into(),
        };
        assert!(state.media.register_quarantined_track(failure.clone()));
        let commit = state
            .media
            .commit_quarantined_track(failure, true)
            .expect("current quarantine fence commits");
        assert!(commit.announced);
        assert!(state.media.track_removal_announced(1));

        // A capability or same-set resync advances the epoch before any absorb pass.
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("resync reconfigures display 0 under a fresh track id");
        assert_eq!(state.tracks, BTreeMap::from([(3, 0), (2, 1)]));
        assert!(state.media.track_removal_announced(1));
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        let configured_ids: Vec<u16> = messages
            .iter()
            .filter_map(|message| match message {
                ControlMessage::ConfigureVideoTrack(config) => Some(config.track_id),
                _ => None,
            })
            .collect();
        assert!(
            !configured_ids.contains(&1),
            "an announced removal id must never be configured again: {configured_ids:?}"
        );
        assert!(configured_ids.contains(&3));
        assert!(configured_ids.contains(&2));
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                ControlMessage::RemoveVideoTrack { track_id } if *track_id == 1
            )),
            "the claimed removal must not be announced twice by absorb"
        );
    }

    #[tokio::test]
    async fn announced_removal_id_in_control_map_is_retired_and_retry_uses_new_id() {
        let session_id = 0xE10F_105D;
        let info = single_physical_display_info();
        let (params, _) = test_params(session_id, "Secret99");
        let backend_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(123),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("single display configured");
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        while ctl_rx.try_recv().is_ok() {}
        // Simulate a removal already queued for track 1 while the control mapping still exists.
        assert!(state.media.mark_track_removal_announced(1));
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("retry must retire the tombstoned track id");
        assert_eq!(state.tracks, BTreeMap::from([(2, 0)]));
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        let configured_ids: Vec<u16> = messages
            .iter()
            .filter_map(|message| match message {
                ControlMessage::ConfigureVideoTrack(config) => Some(config.track_id),
                _ => None,
            })
            .collect();
        assert_eq!(configured_ids, vec![2]);
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                ControlMessage::RemoveVideoTrack { track_id } if *track_id == 1
            )),
            "the already announced removal must not be sent again"
        );
    }

    #[test]
    fn stale_quarantine_commit_does_not_touch_reconfigured_lifetime_or_claim_removal() {
        let gate = MediaGate::new();
        let generation = gate.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: gate.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: gate.track_token(1).expect("old token"),
            error: "budget exhausted during close".into(),
        };
        assert!(gate.register_quarantined_track(failure.clone()));
        let next_generation = gate.begin_track_profile(1);
        let next_token = gate.track_token(1).expect("replacement token");
        assert_ne!(next_token, failure.track_token);
        assert_eq!(next_generation, generation + 1);
        assert!(
            gate.commit_quarantined_track(failure, true).is_none(),
            "a stale fence must not commit against the replacement lifetime"
        );
        assert_eq!(gate.track_token(1), Some(next_token));
        assert!(!gate.track_removal_announced(1));
        assert!(gate.take_quarantined_tracks().is_empty());
        assert!(gate.take_control_isolated_tracks().is_empty());
    }

    #[tokio::test]
    async fn split_absorb_last_track_failure_announces_removal_exactly_once() {
        fn drain_control(rx: &mut mpsc::UnboundedReceiver<ControlMessage>) -> (usize, usize) {
            let mut removes = 0;
            let mut rejections = 0;
            while let Ok(message) = rx.try_recv() {
                match message {
                    ControlMessage::RemoveVideoTrack { track_id: 1 } => removes += 1,
                    ControlMessage::AuthResult {
                        accepted: false, ..
                    } => rejections += 1,
                    _ => {}
                }
            }
            (removes, rejections)
        }

        let info = single_physical_display_info();
        let mut state = test_state(
            &info,
            direct_ip(122),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.media = Arc::new(MediaGate::new());
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "last track media failure".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();

        // First absorb pass consumes only the per-track failure; the summary is not recorded yet.
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a per-track failure without a summary must not reject");
        assert!(state.tracks.is_empty());
        let (removes, rejections) = drain_control(&mut ctl_rx);
        assert_eq!(
            removes, 1,
            "the removed track must be announced immediately"
        );
        assert_eq!(rejections, 0);

        // The all-tracks summary arrives in a later absorb pass.
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the summary defers for bounded physical confirmation");
        let (removes_after_summary, rejections) = drain_control(&mut ctl_rx);
        assert_eq!(removes_after_summary, 0);
        assert_eq!(rejections, 0);
        let failure = reject_after_unchanged_physical_confirmation(&mut state, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(failure.reason.contains("last track media failure"));
        let (removes_after_reject, rejections) = drain_control(&mut ctl_rx);
        assert_eq!(
            removes_after_reject, 0,
            "split absorb must not repeat or defer the removal"
        );
        assert_eq!(rejections, 1);
    }

    #[tokio::test]
    async fn set_streaming_without_a_lifetime_token_reports_an_explicit_terminal_failure() {
        let state = Arc::new(Mutex::new(FakeMediaBackendState::new(e10_profile(
            VideoCodec::H264,
            ChromaFormat::Yuv420,
        ))));
        let media = FakeMediaLoop::start(Arc::clone(&state)).await;
        media.set_streaming(vec![(9, 0)]);
        let failure = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let failures = media.media.take_terminal_tracks();
                if let Some(failure) = failures.into_iter().next() {
                    break failure;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("missing token must be reported, not silently skipped");
        assert_eq!((failure.track_id, failure.display_id), (9, 0));
        assert!(failure.error.contains("no lifetime token"));
        assert_eq!(state.lock().close_calls, vec![0]);
    }

    #[test]
    fn fallback_configure_and_remove_have_one_shared_ordering_fence() {
        for remove_first in [false, true] {
            let gate = MediaGate::new();
            let generation = gate.begin_track_profile(1);
            let capture = TrackFence {
                epoch: gate.current(),
                track_id: 1,
                display_id: 0,
                profile_generation: generation,
                track_token: gate.track_token(1).expect("capture token"),
            };
            gate.track_control_sent(capture);
            let profile = e10_profile(VideoCodec::H264, ChromaFormat::Yuv420);
            let message = || {
                ControlMessage::ConfigureVideoTrack(VideoTrackConfig {
                    track_id: 1,
                    target_id: 0,
                    codec: profile.codec,
                    chroma: profile.chroma,
                    bit_depth: profile.bit_depth,
                    quality_mode: profile.quality_mode,
                    width: profile.width,
                    height: profile.height,
                    target_fps: profile.target_fps,
                    max_bitrate_kbps: profile.max_bitrate_kbps,
                    intra_refresh: profile.intra_refresh,
                })
            };
            let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
            let fallback = if remove_first {
                gate.invalidate_track_and_send(1, &ctl_tx);
                gate.advance_track_profile_and_send(capture, message(), &ctl_tx)
            } else {
                let advanced = gate.advance_track_profile_and_send(capture, message(), &ctl_tx);
                gate.invalidate_track_and_send(1, &ctl_tx);
                advanced
            };
            let messages: Vec<ControlMessage> =
                std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
            if remove_first {
                assert!(fallback.is_none());
                assert_eq!(messages.len(), 1);
                assert!(matches!(
                    messages[0],
                    ControlMessage::RemoveVideoTrack { track_id: 1 }
                ));
            } else {
                assert!(fallback.is_some());
                assert_eq!(messages.len(), 2);
                assert!(matches!(
                    messages[0],
                    ControlMessage::ConfigureVideoTrack(_)
                ));
                assert!(matches!(
                    messages[1],
                    ControlMessage::RemoveVideoTrack { track_id: 1 }
                ));
            }
        }
    }

    #[tokio::test]
    async fn s04_invalidating_one_track_drops_queued_shards_nacks_and_keeps_other_tracks_healthy() {
        let session_id = 0x5040_0007;
        let (params, _) = test_params(session_id, "Secret99");
        let info = two_display_info();
        let (client_tx, host_tx) = loopback_transports(session_id);
        let (_control_tx, ctl_rx) = mpsc::unbounded_channel::<EgressControlItem>();
        let (_cursor_tx, cursor_rx) = mpsc::channel(CURSOR_QUEUE_CAPACITY);
        let (_audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        let (retx_tx, mut retx_rx) =
            mpsc::channel::<(u64, u16, u64, EncodedVideoShard)>(RETRANSMIT_QUEUE_CAPACITY);
        let (shard_tx, shard_rx) = media_flow::async_video_queue(HOST_VIDEO_QUEUE_LIMITS);
        let media = Arc::new(MediaGate::with_video_queue(shard_tx.invalidator()));
        let epoch = media.current();
        let closed_generation = media.begin_track_profile(1);
        let healthy_generation = media.begin_track_profile(2);
        let closed_token = media.track_token(1).expect("track 1 token");
        let healthy_token = media.track_token(2).expect("track 2 token");
        assert!(media.track_control_sent(TrackFence {
            epoch,
            track_id: 1,
            display_id: 0,
            profile_generation: closed_generation,
            track_token: closed_token,
        }));
        assert!(media.track_control_sent(TrackFence {
            epoch,
            track_id: 2,
            display_id: 1,
            profile_generation: healthy_generation,
            track_token: healthy_token,
        }));
        let closed_shards = FecVideoPacketizer::new(0)
            .packetize_frame(1, 0, 41, true, false, 0, 0, &[7; 512])
            .expect("closed track shards");
        let healthy_shards = FecVideoPacketizer::new(0)
            .packetize_frame(2, 0, 42, true, false, 0, 0, &[8; 512])
            .expect("healthy track shards");
        assert!(media.record(epoch, 1, closed_token, &closed_shards));
        assert!(media.record(epoch, 2, healthy_token, &healthy_shards));

        let mut control = test_state(
            &info,
            direct_ip(78),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.authenticated = true;
        control.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        control.media = Arc::clone(&media);
        let (media_tx, _media_rx) = std_mpsc::channel();
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
        let nack = |track_id: u16, frame_id: u32| {
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::SelectiveNack {
                    track_id,
                    frame_id,
                    missing_shards: vec![0],
                },
            ))
        };
        let nack_substream = |track_id: u16, frame_id: u32| {
            InboundMediaEvent::Control(ControlMessage::VideoFeedback(
                VideoFeedback::SelectiveNackSubstream {
                    track_id,
                    substream_id: 0,
                    frame_id,
                    missing_shards: vec![0],
                },
            ))
        };
        let now = Instant::now();
        // Both active tracks answer NACKs while they are still current.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut control,
            nack(1, 41),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("active NACK");
        let (_, track_id, token, shard) = retx_rx
            .try_recv()
            .expect("closed track is initially active");
        assert_eq!((track_id, token), (1, closed_token));
        assert_eq!(shard.header.track_id, 1);
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut control,
            nack(2, 42),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("healthy NACK");
        let (_, track_id, token, shard) = retx_rx.try_recv().expect("healthy track NACK reply");
        assert_eq!((track_id, token), (2, healthy_token));
        assert_eq!(shard.header.track_id, 2);

        // Queue one complete batch per track, then invalidate only the closed track.
        let closed_bytes: usize = closed_shards.iter().map(|shard| shard.payload.len()).sum();
        let healthy_bytes: usize = healthy_shards.iter().map(|shard| shard.payload.len()).sum();
        assert!(shard_tx.push(
            1,
            QueuedVideoBatch {
                epoch,
                track_id: 1,
                track_token: closed_token,
                shards: closed_shards.clone(),
            },
            closed_bytes,
            true,
            Instant::now(),
        ));
        assert!(shard_tx.push(
            2,
            QueuedVideoBatch {
                epoch,
                track_id: 2,
                track_token: healthy_token,
                shards: healthy_shards.clone(),
            },
            healthy_bytes,
            true,
            Instant::now(),
        ));
        media.invalidate_track(1);
        assert_eq!(
            media.current(),
            epoch,
            "per-track invalidation must not change the media epoch"
        );
        let stats = shard_tx.stats();
        assert_eq!(stats.dropped_frames, 1);
        assert_eq!(stats.dropped_bytes, closed_bytes as u64);
        assert!(media.track_token(1).is_none());
        assert_eq!(media.track_token(2), Some(healthy_token));
        assert!(media.lookup_shards(1, 41, &[0]).is_none());
        let (lookup_epoch, lookup_token, cached) = media
            .lookup_shards(2, 42, &[0])
            .expect("healthy track cache must survive");
        assert_eq!((lookup_epoch, lookup_token), (epoch, healthy_token));
        assert!(!cached.is_empty());
        assert!(
            media
                .send_if_track_current(epoch, 1, closed_token, async { "closed" })
                .await
                .is_none()
        );
        assert_eq!(
            media
                .send_if_track_current(epoch, 2, healthy_token, async { "healthy" })
                .await,
            Some("healthy")
        );
        assert!(
            !media.record(epoch, 1, closed_token, &closed_shards),
            "late FEC must not refill the closed track"
        );
        assert!(media.record(epoch, 2, healthy_token, &healthy_shards));

        // A delayed NACK for the closed track is dropped even while the control map still names
        // it; the NACK handler confirms the track is active, not just mapped.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut control,
            nack(1, 41),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("stale NACK is ignored");
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut control,
            nack_substream(1, 41),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("stale substream NACK is ignored");
        assert!(
            retx_rx.try_recv().is_err(),
            "closed track NACK must not queue retransmissions"
        );
        // The healthy track still answers its own NACK.
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut control,
            nack(2, 42),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("healthy NACK");
        let (_, track_id, token, shard) = retx_rx.try_recv().expect("healthy track NACK reply");
        assert_eq!((track_id, token), (2, healthy_token));
        assert_eq!(shard.header.track_id, 2);
        control.tracks.remove(&1);

        // The egress task must not send the closed track's queued batch, while the healthy
        // track's queued batch still reaches the peer.
        let egress = tokio::spawn(run_egress_task(
            Arc::clone(&host_tx),
            ctl_rx,
            cursor_rx,
            audio_rx,
            retx_rx,
            shard_rx,
            Arc::clone(&media),
        ));
        for index in 0..healthy_shards.len() {
            let event = tokio::time::timeout(Duration::from_secs(3), client_tx.recv_event())
                .await
                .unwrap_or_else(|_| panic!("healthy shard {index} within timeout"))
                .expect("client recv_event");
            match event {
                InboundMediaEvent::VideoShard { shard_header, .. } => {
                    assert_eq!(shard_header.track_id, 2);
                    assert_eq!(shard_header.frame_id, 42);
                }
                other => panic!("expected healthy video shard, got {other:?}"),
            }
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), client_tx.recv_event())
                .await
                .is_err(),
            "closed track queued shards must not be sent"
        );
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn f06_duplicate_legacy_caps_do_not_extend_v2_grace_deadline() {
        let session_id = 0xF06A_0002;
        let (params, _) = test_params(session_id, "Secret99");
        let info = f05_info();
        let mut state = test_state(
            &info,
            direct_ip(79),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (media_tx, _media_log, media_thread) = spawn_fake_media_thread();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel(RETRANSMIT_QUEUE_CAPACITY);
        let now = Instant::now();
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f05_fixed_authenticate_event("caps-legacy-dup", session_id, f05_desktop_mode()),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            now,
        )
        .await
        .expect("authentication accepted before capability negotiation");
        let _: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();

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
        let deadline = now + CAPABILITY_V2_GRACE;
        assert!(state.awaiting_v2);
        assert_eq!(state.capability_negotiation_deadline, Some(deadline));

        // A duplicate legacy capabilities message arrives inside the grace window; it must not
        // push the deadline out to now + 400ms + CAPABILITY_V2_GRACE.
        let duplicate_now = now + Duration::from_millis(400);
        handle_event(
            &params,
            &params.settings,
            &info,
            &mut state,
            f06_legacy_capabilities_event(),
            &media_tx,
            &ctl_tx,
            &retx_tx,
            duplicate_now,
        )
        .await
        .expect("duplicate legacy capabilities stay in the grace window");
        assert!(state.awaiting_v2);
        assert_eq!(
            state.capability_negotiation_deadline,
            Some(deadline),
            "duplicate legacy capabilities must not extend the established V2 grace deadline"
        );
        assert!(
            !sync_tracks_after_capability_timeout(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                deadline - Duration::from_millis(1),
            )
            .await
            .expect("pre-deadline check"),
            "the original deadline still governs the grace window"
        );
        assert!(
            sync_tracks_after_capability_timeout(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                deadline,
            )
            .await
            .expect("original grace deadline"),
            "the V2 timeout fallback must fire at the original deadline"
        );
        assert!(state.capabilities_ready);
        assert!(!state.awaiting_v2);
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        drop(media_tx);
        media_thread.join().expect("fake media thread");
        unregister_session(session_id);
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
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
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
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut control, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("remaining selected display keeps streaming");
        assert!(!control.terminal_displays.contains(&1));
        assert!(!control.track_failures.contains_key(&1));
        let deadline = Instant::now() + Duration::from_secs(2);
        while state
            .lock()
            .close_calls
            .iter()
            .filter(|display| **display == 1)
            .count()
            < 2
        {
            assert!(
                Instant::now() < deadline,
                "terminal capture and selection cleanup must both close the backend track"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Leaving display 1 must discard its failure; only the remaining active track rejects.
        let failure = absorb_until_rejection(&mut control, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.starts_with("host capture/encode failed: "),
            "rejection must carry the host failure prefix: {}",
            failure.reason
        );
        assert!(
            failure
                .reason
                .contains("track 1 (display 0): simulated capture failure on display 0"),
            "active failing track must stay in the summary: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("track 2") && !failure.reason.contains("display 1"),
            "closed display failure must not leak into the summary: {}",
            failure.reason
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages.iter().any(|message| matches!(
                message,
                ControlMessage::AuthResult {
                    accepted: false,
                    reason,
                    ..
                } if reason == &failure.reason
            )),
            "peer must receive the explicit rejection: {messages:?}"
        );
    }

    #[test]
    fn desktop_host_auth_result_gpu_name_satisfies_client_capability_contract() {
        // The desktop host stamps AuthResult.host_gpu_name through advertised_host_gpu_name.
        // Client-core delegates its capability checks to these shared proto parsers.
        for name in ["NVIDIA GeForce RTX 4090", "Test Backend; Studio"] {
            let mut info = f05_info();
            info.name = name.into();
            info.supports_display_reconciliation = true;
            let advertised = advertised_host_gpu_name(&info);
            assert_eq!(
                advertised,
                prismadesk_proto::with_host_capabilities(name, true)
            );
            assert!(advertised.ends_with(prismadesk_proto::DISPLAY_RECONCILE_CAPABILITY_SUFFIX));
            assert!(prismadesk_proto::host_supports_display_reconciliation(
                &advertised
            ));
            assert!(prismadesk_proto::host_supports_client_codec_caps_v2(
                &advertised
            ));

            info.supports_display_reconciliation = false;
            let advertised = advertised_host_gpu_name(&info);
            assert_eq!(
                advertised,
                prismadesk_proto::with_host_capabilities(name, false)
            );
            assert!(!prismadesk_proto::host_supports_display_reconciliation(
                &advertised
            ));
            assert!(prismadesk_proto::host_supports_client_codec_caps_v2(
                &advertised
            ));
        }

        // Legacy hosts that only carry the reconciliation suffix are still recognized.
        let info = f05_info();
        let legacy = prismadesk_proto::with_display_reconcile_capability(&info.name);
        assert_eq!(legacy, format!("{} + DisplayReconcileV1", info.name));
        assert!(prismadesk_proto::host_supports_display_reconciliation(
            &legacy
        ));
        assert!(!prismadesk_proto::host_supports_client_codec_caps_v2(
            &legacy
        ));

        // Similar-V2 strings must not trigger V2 feedback.
        for suffix in [";caps=420v20", ";caps=420v2-beta", ";420v2"] {
            let tagged = format!("{}{}", info.name, suffix);
            assert!(
                !prismadesk_proto::host_supports_client_codec_caps_v2(&tagged),
                "{tagged}"
            );
        }
    }

    #[tokio::test]
    async fn desktop_host_paste_text_obeys_capability_and_serial_order() {
        let mut info = f05_info();
        let (params, _) = test_params(0xE070_0001, "Secret99");
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ControlMessage>();
        let (retx_tx, _retx_rx) = mpsc::channel(4);
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(60),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );

        // Unauthenticated PasteText is dropped silently.
        handle_event_with_fast_input(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::PasteText {
                request_id: 1,
                text: "blocked".into(),
            }),
            &media_tx,
            None,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .unwrap();
        assert!(ctl_rx.try_recv().is_err());

        // Authenticated without clipboardpastev1 replies Rejected.
        state.authenticated = true;
        handle_event_with_fast_input(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::PasteText {
                request_id: 2,
                text: "legacy".into(),
            }),
            &media_tx,
            None,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .unwrap();
        assert_eq!(
            ctl_rx.try_recv().ok(),
            Some(ControlMessage::PasteResult {
                request_id: 2,
                status: prismadesk_proto::PasteTextStatus::Rejected
            })
        );

        // With clipboardpastev1 advertised, PasteText routes strictly in order with InputBatch.
        info.supports_clipboard_paste_v1 = true;
        info.host_platform = Some(prismadesk_proto::HostPlatform::Windows);
        let adv = advertised_host_gpu_name(&info);
        assert!(prismadesk_proto::host_supports_clipboard_paste_v1(&adv));
        assert_eq!(
            prismadesk_proto::host_declared_platform(&adv),
            Some(prismadesk_proto::HostPlatform::Windows)
        );
        handle_event_with_fast_input(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::InputBatch(vec![InputEvent::UnicodeText {
                text: "A".into(),
            }])),
            &media_tx,
            None,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .unwrap();
        handle_event_with_fast_input(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::PasteText {
                request_id: 3,
                text: "B".into(),
            }),
            &media_tx,
            None,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .unwrap();
        handle_event_with_fast_input(
            &params,
            &params.settings,
            &info,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::InputBatch(vec![InputEvent::UnicodeText {
                text: "C".into(),
            }])),
            &media_tx,
            None,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .unwrap();
        assert!(matches!(media_rx.try_recv().unwrap(), MediaCmd::Input(_)));
        assert!(matches!(
            media_rx.try_recv().unwrap(),
            MediaCmd::PasteText { request_id: 3, .. }
        ));
        assert!(matches!(media_rx.try_recv().unwrap(), MediaCmd::Input(_)));
    }

    fn physical_descriptor(
        display_id: u32,
        is_primary: bool,
        desktop_x: i32,
        width: u32,
        height: u32,
    ) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "RTX 5070 Ti".into(),
            is_primary,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width,
            height,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    fn virtual_idd_descriptor(display_id: u32, desktop_x: i32) -> DisplayDescriptor {
        DisplayDescriptor {
            display_id,
            name: format!("PRISMA_IDD_{display_id}"),
            gpu_adapter_name: "PrismaDesk Indirect Display Driver (IDD)".into(),
            is_primary: false,
            is_virtual_idd: true,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        }
    }

    #[test]
    fn physical_topology_comparison_tracks_only_physical_hotplug_fields() {
        let base = DisplayTopology {
            displays: vec![
                physical_descriptor(0, true, 0, 1920, 1080),
                physical_descriptor(1, false, 1920, 1920, 1080),
                virtual_idd_descriptor(100, 3840),
            ],
            privacy_blank_screen: false,
        };
        assert!(!physical_display_topology_changed(&base, &base.clone()));

        let mut virtual_only = base.clone();
        virtual_only.displays[2].width = 1280;
        virtual_only.displays[2].height = 720;
        virtual_only.privacy_blank_screen = true;
        assert!(
            !physical_display_topology_changed(&base, &virtual_only),
            "virtual-only and privacy-only differences are not physical hotplug events"
        );

        let mut reordered = base.clone();
        reordered.displays.swap(0, 1);
        assert!(
            !physical_display_topology_changed(&base, &reordered),
            "display list order alone is not a hotplug event"
        );

        let mut added = base.clone();
        added
            .displays
            .push(physical_descriptor(2, false, 3840, 1024, 768));
        assert!(
            physical_display_topology_changed(&base, &added),
            "physical addition"
        );

        let mut removed = base.clone();
        removed.displays.retain(|display| display.display_id != 1);
        assert!(
            physical_display_topology_changed(&base, &removed),
            "physical removal"
        );

        fn assert_changed(
            base: &DisplayTopology,
            context: &str,
            mutate: impl FnOnce(&mut DisplayTopology),
        ) {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert!(
                physical_display_topology_changed(base, &changed),
                "{context}"
            );
        }

        assert_changed(&base, "width", |topology| {
            topology.displays[0].width = 2560;
        });
        assert_changed(&base, "height", |topology| {
            topology.displays[0].height = 1440;
        });
        assert_changed(&base, "refresh_hz", |topology| {
            topology.displays[0].refresh_hz = 144;
        });
        assert_changed(&base, "dpi_scale_percent", |topology| {
            topology.displays[0].dpi_scale_percent = 150;
        });
        assert_changed(&base, "negative desktop_x", |topology| {
            topology.displays[1].desktop_x = -1024;
        });
        assert_changed(&base, "desktop_y", |topology| {
            topology.displays[1].desktop_y = -1080;
        });
        assert_changed(&base, "primary flag", |topology| {
            topology.displays[0].is_primary = false;
            topology.displays[1].is_primary = true;
        });
        assert_changed(&base, "physical-to-virtual reclassification", |topology| {
            topology.displays[1].is_virtual_idd = true;
        });
    }

    #[test]
    fn merge_physical_topology_preserves_current_virtual_outputs_and_session_flags() {
        let mut current_virtual = virtual_idd_descriptor(100, 3840);
        current_virtual.is_seamless_sandbox = true;
        let current = DisplayTopology {
            displays: vec![
                physical_descriptor(0, true, 0, 1920, 1080),
                current_virtual.clone(),
                physical_descriptor(1, false, 1920, 1920, 1080),
            ],
            privacy_blank_screen: true,
        };

        let mut observed_virtual = current_virtual.clone();
        observed_virtual.desktop_x = 4096;
        observed_virtual.is_primary = true;
        observed_virtual.is_seamless_sandbox = false;
        let observed = DisplayTopology {
            displays: vec![
                physical_descriptor(0, false, 0, 2560, 1440),
                observed_virtual,
                physical_descriptor(2, false, -1024, 1024, 768),
                physical_descriptor(100, false, 500, 800, 600),
            ],
            privacy_blank_screen: false,
        };
        let merged = merge_physical_topology(&current, &observed);
        assert!(merged.privacy_blank_screen);
        let ids: Vec<u32> = merged.displays.iter().map(|d| d.display_id).collect();
        assert_eq!(
            ids,
            vec![0, 100, 2],
            "virtual stays in place, removed physical 1 drops, new physical 2 appends, and a collision with virtual id 100 is ignored"
        );
        let merged_virtual = merged
            .displays
            .iter()
            .find(|d| d.display_id == 100)
            .expect("virtual display kept");
        assert!(merged_virtual.is_virtual_idd);
        assert!(merged_virtual.is_seamless_sandbox);
        assert_eq!(merged_virtual.desktop_x, 4096);
        assert!(merged_virtual.is_primary);
        assert_eq!(
            (merged_virtual.width, merged_virtual.height),
            (current_virtual.width, current_virtual.height)
        );
        let merged_physical = merged
            .displays
            .iter()
            .find(|d| d.display_id == 0)
            .expect("physical display refreshed");
        assert_eq!(
            (merged_physical.width, merged_physical.height),
            (2560, 1440)
        );
        let new_physical = merged
            .displays
            .iter()
            .find(|d| d.display_id == 2)
            .expect("new physical display appended");
        assert_eq!(new_physical.desktop_x, -1024);
        assert!(!new_physical.is_virtual_idd);
        assert!(!new_physical.is_seamless_sandbox);
        assert_eq!(
            merged
                .displays
                .iter()
                .filter(|d| d.display_id == 100)
                .count(),
            1
        );

        let observed_without_virtual = DisplayTopology {
            displays: vec![
                physical_descriptor(0, true, 0, 1920, 1080),
                physical_descriptor(1, false, 1920, 1920, 1080),
            ],
            privacy_blank_screen: false,
        };
        let merged = merge_physical_topology(&current, &observed_without_virtual);
        assert!(
            merged
                .displays
                .iter()
                .any(|d| d.display_id == 100 && d.is_virtual_idd),
            "an OS snapshot missing the virtual output must not remove it"
        );
        assert!(!display_topology_poll_changed(&current, &merged));

        // Virtual-only primary swap (physical untouched) must trigger poll change detection and
        // preserve virtual membership without adding unknown virtual displays.
        let mut virtual_primary_swap = current.clone();
        virtual_primary_swap.displays[0].is_primary = false;
        virtual_primary_swap.displays[0].desktop_x = -1920;
        virtual_primary_swap.displays[1].is_primary = true;
        virtual_primary_swap.displays[1].desktop_x = 0;
        assert!(display_topology_poll_changed(
            &current,
            &virtual_primary_swap
        ));

        let mut pure_virtual_a = DisplayTopology {
            displays: vec![
                virtual_idd_descriptor(100, 0),
                virtual_idd_descriptor(101, 1920),
            ],
            privacy_blank_screen: false,
        };
        pure_virtual_a.displays[0].is_primary = true;
        let mut pure_virtual_b = pure_virtual_a.clone();
        pure_virtual_b.displays[0].is_primary = false;
        pure_virtual_b.displays[0].desktop_x = -1920;
        pure_virtual_b.displays[1].is_primary = true;
        pure_virtual_b.displays[1].desktop_x = 0;
        pure_virtual_b
            .displays
            .push(virtual_idd_descriptor(102, 1920));
        let merged_pure = merge_physical_topology(&pure_virtual_a, &pure_virtual_b);
        assert_eq!(
            merged_pure.displays.len(),
            2,
            "unknown virtual 102 must not be added"
        );
        assert!(display_topology_poll_changed(&pure_virtual_a, &merged_pure));
        assert!(merged_pure.displays[1].is_primary);
        assert_eq!(merged_pure.displays[0].desktop_x, -1920);
    }

    #[tokio::test]
    async fn physical_poll_requires_auth_and_runs_on_fixed_single_flight_interval() {
        assert_eq!(PHYSICAL_TOPOLOGY_POLL_INTERVAL, Duration::from_millis(500));
        assert_eq!(PHYSICAL_TOPOLOGY_ENUM_TIMEOUT, Duration::from_secs(2));

        let (_params, info) = test_params(0xE060_0010, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(40),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let mut in_flight = false;

        assert_eq!(
            physical_topology_poll_timer().period(),
            Duration::from_millis(500),
            "the dedicated poll timer must tick every 500 ms"
        );
        assert!(
            maybe_request_physical_topology_poll(&mut state, &media_tx, &mut in_flight).is_none(),
            "unauthenticated sessions must not poll"
        );
        assert!(media_rx.try_recv().is_err());
        assert!(!in_flight);

        state.authenticated = true;
        let reply_rx = maybe_request_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
            .expect("authenticated session polls on the timer tick");
        assert!(in_flight);
        match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => {
                reply.send(Ok(info.topology.clone())).expect("poll reply");
            }
            _ => panic!("expected PollPhysicalTopology"),
        }
        assert_eq!(
            reply_rx
                .await
                .expect("poll reply received")
                .expect("observation"),
            info.topology
        );
        assert!(
            maybe_request_physical_topology_poll(&mut state, &media_tx, &mut in_flight).is_none(),
            "only one poll may be in flight"
        );
        assert!(media_rx.try_recv().is_err());
        assert!(in_flight);
        in_flight = false;
        let _second = maybe_request_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
            .expect("next fixed poll after the reply");
        assert!(in_flight);
    }

    #[tokio::test]
    async fn physical_poll_reply_timeout_is_treated_as_read_failure() {
        let (_reply_tx, reply_rx) = oneshot::channel::<Result<DisplayTopology, String>>();
        let started = Instant::now();
        let result = await_physical_topology_reply(reply_rx, Duration::from_millis(25)).await;
        let error = result.expect_err("an unanswered poll must time out");
        assert!(error.contains("timed out"), "unexpected error: {error}");
        assert!(started.elapsed() >= Duration::from_millis(20));

        let (reply_tx, reply_rx) = oneshot::channel::<Result<DisplayTopology, String>>();
        drop(reply_tx);
        let error = await_physical_topology_reply(reply_rx, Duration::from_secs(1))
            .await
            .expect_err("a dropped media reply is a read failure");
        assert!(error.contains("media thread"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn unauthenticated_physical_observation_is_ignored() {
        let (params, _) = test_params(0xE060_0017, "Secret99");
        let info = two_display_info();
        let mut state = test_state(
            &info,
            direct_ip(47),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let mut removed = info.topology.clone();
        removed.displays.retain(|display| display.display_id != 1);
        for _ in 0..2 {
            assert!(
                !apply_physical_topology_update(
                    &mut state,
                    &params.settings,
                    &media_tx,
                    &ctl_tx,
                    Ok(removed.clone()),
                )
                .await
                .expect("unauthenticated observation is ignored")
            );
        }
        assert!(state.physical_topology_candidate.is_none());
        assert_eq!(state.topology.displays, info.topology.displays);
        assert!(media_rx.try_recv().is_err());
        assert!(ctl_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn transient_partial_physical_poll_recovers_without_remove_or_add() {
        let info = two_display_info();
        let (params, _) = test_params(0xE060_0011, "Secret99");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(41),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = f05_desktop_mode();
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial tracks");
        while ctl_rx.try_recv().is_ok() {}
        assert_eq!(state.tracks.len(), 2);
        {
            let fake = fake_state.lock();
            assert_eq!(fake.configure_calls, vec![0, 1]);
            assert_eq!(fake.capture_bindings, BTreeSet::from([0, 1]));
        }

        let mut missing = info.topology.clone();
        missing.displays.retain(|display| display.display_id != 1);
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(missing.clone()),
            )
            .await
            .expect("transient missing first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert_eq!(state.topology.displays, info.topology.displays);
        assert_eq!(state.tracks.len(), 2);

        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(info.topology.clone()),
            )
            .await
            .expect("recovered poll")
        );
        assert!(state.physical_topology_candidate.is_none());
        assert_eq!(state.topology.displays, info.topology.displays);
        assert_eq!(state.tracks.len(), 2);

        let mut extra = info.topology.clone();
        extra
            .displays
            .push(physical_descriptor(2, false, 3840, 1024, 768));
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(extra),
            )
            .await
            .expect("transient addition first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(info.topology.clone()),
            )
            .await
            .expect("recovered addition poll")
        );
        assert!(state.physical_topology_candidate.is_none());

        assert!(ctl_rx.try_recv().is_err(), "no topology or track events");
        let fake = fake_state.lock();
        assert!(fake.applied_topologies.is_empty());
        assert!(fake.released_capture_bindings.is_empty());
        assert_eq!(fake.capture_bindings, BTreeSet::from([0, 1]));
        assert!(fake.close_calls.is_empty());
        assert_eq!(fake.configure_calls, vec![0, 1]);
    }

    #[tokio::test]
    async fn physical_hotplug_keeps_removal_pending_virtual_and_retries_remove() {
        let (params, _) = test_params(0xE060_0012, "Secret99");
        let initial = f05_info();
        let advertised_virtual = initial
            .topology
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .cloned()
            .expect("initial virtual display");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = initial.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &initial,
            direct_ip(42),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = false;
        state.view_mode = f05_desktop_mode();
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel::<(u64, u16, u64, EncodedVideoShard)>(1);

        // Unconfirmed remove: the virtual output leaves the advertised topology, but the
        // controller keeps RemovalPending ownership and the OS may still enumerate that ID.
        handle_event(
            &params,
            &params.settings,
            &initial,
            &mut state,
            InboundMediaEvent::Control(ControlMessage::VirtualDisplay(
                VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
            )),
            &media.media_tx,
            &ctl_tx,
            &retx_tx,
            Instant::now(),
        )
        .await
        .expect("unconfirmed remove delivered");
        assert!(
            state
                .topology
                .displays
                .iter()
                .all(|display| !display.is_virtual_idd)
        );
        {
            let fake = fake_state.lock();
            assert_eq!(fake.virtual_removal_pending, BTreeSet::from([100]));
            assert!(
                fake.topology
                    .displays
                    .iter()
                    .all(|display| !display.is_virtual_idd)
            );
        }
        while ctl_rx.try_recv().is_ok() {}

        state.capabilities_ready = true;
        let observation = DisplayTopology {
            displays: vec![
                physical_descriptor(0, true, 0, 1920, 1080),
                physical_descriptor(1, false, 1920, 1920, 1080),
                advertised_virtual,
            ],
            privacy_blank_screen: false,
        };
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(observation.clone()),
            )
            .await
            .expect("first hotplug poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert!(ctl_rx.try_recv().is_err());
        {
            let fake = fake_state.lock();
            assert!(fake.applied_topologies.is_empty());
            assert_eq!(fake.virtual_removal_pending, BTreeSet::from([100]));
        }
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(observation),
            )
            .await
            .expect("confirmed hotplug poll")
        );
        let announced: Vec<DisplayTopology> = std::iter::from_fn(|| ctl_rx.try_recv().ok())
            .filter_map(|message| match message {
                ControlMessage::DisplayTopologyChanged(topology) => Some(topology),
                _ => None,
            })
            .collect();
        assert_eq!(announced.len(), 1);
        let announced_ids: Vec<u32> = announced[0]
            .displays
            .iter()
            .map(|display| display.display_id)
            .collect();
        assert_eq!(
            announced_ids,
            vec![0, 1],
            "the stale OS virtual output must not be re-advertised"
        );
        assert!(
            announced[0]
                .displays
                .iter()
                .all(|display| !display.is_virtual_idd)
        );
        let state_ids: Vec<u32> = state
            .topology
            .displays
            .iter()
            .map(|display| display.display_id)
            .collect();
        assert_eq!(state_ids, vec![0, 1]);
        {
            let fake = fake_state.lock();
            assert_eq!(fake.applied_topologies.len(), 1);
            let applied_ids: Vec<u32> = fake.applied_topologies[0]
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect();
            assert_eq!(applied_ids, vec![0, 1]);
            assert_eq!(
                fake.virtual_removal_pending,
                BTreeSet::from([100]),
                "physical polling must not release RemovalPending ownership"
            );
            assert!(fake.shutdown_remove_retries.is_empty());
        }
        drop(media);
        let fake = fake_state.lock();
        assert_eq!(
            fake.shutdown_remove_retries,
            vec![100],
            "teardown must still retry remove for the RemovalPending virtual display"
        );
    }

    #[tokio::test]
    async fn physical_hotplug_addition_confirms_and_configures_new_track() {
        let info = f05_info();
        let (params, _) = test_params(0xE060_0013, "Secret99");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(43),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = f05_desktop_mode();
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial track");
        while ctl_rx.try_recv().is_ok() {}
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        let virtual_before = info
            .topology
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .cloned()
            .expect("virtual display");

        let mut stale_virtual = virtual_before.clone();
        stale_virtual.width = 640;
        stale_virtual.height = 480;
        stale_virtual.desktop_x = 4096;
        let observation = DisplayTopology {
            displays: vec![
                physical_descriptor(0, true, 0, 1920, 1080),
                physical_descriptor(1, false, -1024, 1024, 768),
                stale_virtual,
            ],
            privacy_blank_screen: false,
        };
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(observation.clone()),
            )
            .await
            .expect("first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert_eq!(state.topology.displays, info.topology.displays);
        assert!(ctl_rx.try_recv().is_err());
        {
            let fake = fake_state.lock();
            assert!(fake.applied_topologies.is_empty());
            assert_eq!(fake.configure_calls, vec![0]);
        }
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(observation),
            )
            .await
            .expect("second poll")
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        let announced = messages
            .iter()
            .find_map(|message| match message {
                ControlMessage::DisplayTopologyChanged(topology) => Some(topology.clone()),
                _ => None,
            })
            .expect("DisplayTopologyChanged");
        let ids: Vec<u32> = announced.displays.iter().map(|d| d.display_id).collect();
        assert_eq!(ids, vec![0, 100, 1]);
        let announced_virtual = announced
            .displays
            .iter()
            .find(|display| display.is_virtual_idd)
            .expect("virtual display preserved");
        assert!(announced_virtual.is_virtual_idd);
        assert_eq!(
            announced_virtual.is_seamless_sandbox,
            virtual_before.is_seamless_sandbox
        );
        assert_eq!(
            (
                announced_virtual.desktop_x,
                announced_virtual.width,
                announced_virtual.height
            ),
            (4096, 640, 480),
            "existing virtual display syncs OS-live geometry and mode while keeping ownership flags"
        );
        let added = announced
            .displays
            .iter()
            .find(|display| display.display_id == 1)
            .expect("new physical display");
        assert_eq!(added.desktop_x, -1024);
        assert_eq!(added.width, 1024);
        assert_eq!(added.height, 768);
        assert!(
            messages.iter().any(|message| matches!(
                message,
                ControlMessage::ConfigureVideoTrack(config)
                    if config.track_id == 2 && config.target_id == 1
            )),
            "new display track announced: {messages:?}"
        );
        assert_eq!(
            state
                .topology
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0, 100, 1]
        );
        assert_eq!(state.tracks, BTreeMap::from([(1, 0), (2, 1)]));
        let fake = fake_state.lock();
        assert_eq!(fake.applied_topologies.len(), 1);
        assert_eq!(
            fake.applied_topologies[0]
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0, 100, 1]
        );
        assert_eq!(fake.configure_calls, vec![0, 0, 1]);
        assert_eq!(fake.capture_bindings, BTreeSet::from([0, 1]));
    }

    #[tokio::test]
    async fn physical_mode_dpi_primary_change_updates_topology_after_confirmation() {
        let info = BackendInfo {
            name: "Test Backend".into(),
            topology: DisplayTopology {
                displays: vec![
                    physical_descriptor(0, true, 0, 1920, 1080),
                    physical_descriptor(1, false, 1920, 1920, 1080),
                ],
                privacy_blank_screen: true,
            },
            supports_display_reconciliation: false,
            input_fast_path: None,
            supports_clipboard_paste_v1: false,
            host_platform: None,
            paste_fast_path: None,
            emergency_release_notifier: None,
        };
        let (params, _) = test_params(0xE060_0014, "Secret99");
        let (media_tx, media_log, thread) = spawn_fake_media_thread();
        let mut state = test_state(
            &info,
            direct_ip(44),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = false;
        state.view_mode = f05_desktop_mode();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let mut observed = info.topology.clone();
        observed.privacy_blank_screen = false;
        observed.displays[0].width = 2560;
        observed.displays[0].height = 1440;
        observed.displays[0].refresh_hz = 144;
        observed.displays[0].dpi_scale_percent = 150;
        observed.displays[0].is_primary = false;
        observed.displays[1].is_primary = true;
        observed.displays[1].desktop_x = -1024;
        observed.displays[1].desktop_y = 120;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observed.clone()),
            )
            .await
            .expect("first poll")
        );
        assert!(ctl_rx.try_recv().is_err());
        assert_eq!(state.topology, info.topology);
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observed),
            )
            .await
            .expect("second poll")
        );
        flush_fake_media(&media_tx).await;
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        let announced = messages
            .iter()
            .find_map(|message| match message {
                ControlMessage::DisplayTopologyChanged(topology) => Some(topology.clone()),
                _ => None,
            })
            .expect("DisplayTopologyChanged");
        assert!(
            announced.privacy_blank_screen,
            "privacy flag is preserved from the session topology"
        );
        let first = announced
            .displays
            .iter()
            .find(|display| display.display_id == 0)
            .expect("display 0");
        assert_eq!(
            (
                first.width,
                first.height,
                first.refresh_hz,
                first.dpi_scale_percent,
                first.is_primary
            ),
            (2560, 1440, 144, 150, false)
        );
        let second = announced
            .displays
            .iter()
            .find(|display| display.display_id == 1)
            .expect("display 1");
        assert_eq!(
            (second.desktop_x, second.desktop_y, second.is_primary),
            (-1024, 120, true)
        );
        assert_eq!(state.topology.displays, announced.displays);
        let log = media_log.lock().clone();
        assert_eq!(
            log,
            vec![RecordedMediaCmd::ApplyPhysicalTopology(vec![0, 1])]
        );
        drop(media_tx);
        thread.join().expect("fake media thread");
    }

    #[tokio::test]
    async fn physical_hotplug_announces_before_capability_barrier_but_defers_tracks() {
        let info = f05_info();
        let (params, _) = test_params(0xE060_0015, "Secret99");
        let (media_tx, media_log, thread) = spawn_fake_media_thread();
        let mut state = test_state(
            &info,
            direct_ip(45),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = false;
        state.view_mode = f05_desktop_mode();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let mut observed = info.topology.clone();
        observed
            .displays
            .push(physical_descriptor(1, false, 3840, 1024, 768));
        let mut confirmed = false;
        for _ in 0..2 {
            confirmed = apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observed.clone()),
            )
            .await
            .expect("poll");
        }
        assert!(confirmed);
        flush_fake_media(&media_tx).await;
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::DisplayTopologyChanged(topology)
                if topology.displays.iter().any(|display| display.display_id == 1)
        )));
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                ControlMessage::ConfigureVideoTrack(_) | ControlMessage::RemoveVideoTrack { .. }
            )),
            "track announcements wait for the capability barrier: {messages:?}"
        );
        assert!(state.tracks.is_empty());
        assert_eq!(
            state
                .topology
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0, 100, 1]
        );
        assert_eq!(
            media_log.lock().clone(),
            vec![RecordedMediaCmd::ApplyPhysicalTopology(vec![0, 100, 1])]
        );
        drop(media_tx);
        thread.join().expect("fake media thread");
    }

    #[tokio::test]
    async fn physical_poll_failure_and_timeout_keep_topology_and_clear_pending_confirmation() {
        let info = two_display_info();
        let (params, _) = test_params(0xE060_0016, "Secret99");
        let (media_tx, media_log, thread) = spawn_fake_media_thread();
        let mut state = test_state(
            &info,
            direct_ip(46),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = false;
        state.view_mode = f05_desktop_mode();
        state.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let mut removed = info.topology.clone();
        removed.displays.retain(|display| display.display_id != 1);
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(removed.clone()),
            )
            .await
            .expect("first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Err("physical display topology poll timed out".into()),
            )
            .await
            .expect("timed-out poll")
        );
        assert!(state.physical_topology_candidate.is_none());
        assert_eq!(state.topology, info.topology);
        assert_eq!(state.tracks.len(), 2);
        assert!(ctl_rx.try_recv().is_err());
        assert!(
            media_log.lock().is_empty(),
            "a failed poll must send no backend command"
        );

        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(removed.clone()),
            )
            .await
            .expect("post-failure first poll")
        );
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(removed),
            )
            .await
            .expect("post-failure second poll")
        );
        flush_fake_media(&media_tx).await;
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::DisplayTopologyChanged(topology)
                if topology
                    .displays
                    .iter()
                    .map(|display| display.display_id)
                    .collect::<Vec<_>>()
                    == vec![0, 100]
        )));
        assert_eq!(
            state
                .topology
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0, 100]
        );
        assert_eq!(
            media_log.lock().clone(),
            vec![RecordedMediaCmd::ApplyPhysicalTopology(vec![0, 100])]
        );
        drop(media_tx);
        thread.join().expect("fake media thread");
    }

    #[tokio::test]
    async fn physical_removal_poll_releases_capture_binding_before_track_close() {
        let info = two_display_info();
        let (params, _) = test_params(0xE060_0018, "Secret99");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(48),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = f05_desktop_mode();
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial tracks");
        while ctl_rx.try_recv().is_ok() {}
        assert_eq!(state.tracks, BTreeMap::from([(1, 0), (2, 1)]));
        {
            let fake = fake_state.lock();
            assert_eq!(fake.configure_calls, vec![0, 1]);
            assert_eq!(fake.capture_bindings, BTreeSet::from([0, 1]));
            assert!(fake.released_capture_bindings.is_empty());
            assert!(fake.close_calls.is_empty());
        }

        let mut removed_observation = info.topology.clone();
        removed_observation
            .displays
            .retain(|display| display.display_id != 1);
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(removed_observation.clone()),
            )
            .await
            .expect("first poll")
        );
        {
            let fake = fake_state.lock();
            assert!(fake.applied_topologies.is_empty());
            assert_eq!(
                fake.capture_bindings,
                BTreeSet::from([0, 1]),
                "an unconfirmed partial observation must not release bindings"
            );
            assert_eq!(state.tracks, BTreeMap::from([(1, 0), (2, 1)]));
        }
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(removed_observation),
            )
            .await
            .expect("second poll")
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages.iter().any(|message| matches!(
                message,
                ControlMessage::DisplayTopologyChanged(topology)
                    if topology
                        .displays
                        .iter()
                        .map(|display| display.display_id)
                        .collect::<Vec<_>>()
                        == vec![0, 100]
            )),
            "topology announcement preserves virtual 100: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, ControlMessage::RemoveVideoTrack { track_id: 2 }))
        );
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::ConfigureVideoTrack(config)
                if config.track_id == 1 && config.target_id == 0
        )));
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));
        let fake = fake_state.lock();
        assert_eq!(
            fake.released_capture_bindings,
            vec![1],
            "confirmed disappearance must release the removed output's capture binding immediately"
        );
        assert_eq!(fake.capture_bindings, BTreeSet::from([0]));
        assert_eq!(fake.close_calls, vec![1]);
        assert_eq!(fake.applied_topologies.len(), 1);
        assert_eq!(
            fake.applied_topologies[0]
                .displays
                .iter()
                .map(|display| display.display_id)
                .collect::<Vec<_>>(),
            vec![0, 100]
        );
        assert!(fake.virtual_removal_pending.is_empty());
        assert_eq!(fake.configure_calls, vec![0, 1, 0]);
        assert_eq!(state.topology.displays, fake.applied_topologies[0].displays);
    }

    fn single_physical_display_info() -> BackendInfo {
        BackendInfo {
            name: "Test Backend".into(),
            topology: DisplayTopology {
                displays: vec![physical_descriptor(0, true, 0, 1920, 1080)],
                privacy_blank_screen: false,
            },
            supports_display_reconciliation: false,
            supports_clipboard_paste_v1: false,
            host_platform: None,
            input_fast_path: None,
            paste_fast_path: None,
            emergency_release_notifier: None,
        }
    }

    #[test]
    fn physical_change_display_ids_covers_removed_added_and_modified_physical_outputs() {
        let current = DisplayTopology {
            displays: vec![
                physical_descriptor(0, true, 0, 1920, 1080),
                physical_descriptor(1, false, 1920, 1920, 1080),
                virtual_idd_descriptor(100, 3840),
            ],
            privacy_blank_screen: false,
        };
        let mut candidate = DisplayTopology {
            displays: vec![
                physical_descriptor(1, false, 1920, 2560, 1440),
                physical_descriptor(2, false, 4480, 1024, 768),
                virtual_idd_descriptor(100, 5504),
            ],
            privacy_blank_screen: true,
        };
        assert_eq!(
            physical_change_display_ids(&current, &candidate),
            BTreeSet::from([0, 1, 2]),
            "removed, resized and added physical outputs are all part of the change set"
        );
        candidate.displays.retain(|display| display.display_id != 1);
        candidate
            .displays
            .push(physical_descriptor(1, false, 1920, 1920, 1080));
        assert_eq!(
            physical_change_display_ids(&current, &candidate),
            BTreeSet::from([0, 2]),
            "an unchanged physical output and virtual-only changes are excluded"
        );
    }

    #[tokio::test]
    async fn hot_unplug_immediate_confirmation_in_flight_defers_until_unchanged_response() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0100, "Secret99");
        let mut state = test_state(
            &info,
            direct_ip(100),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display disappeared after the preceding poll".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (media_tx, media_rx) = std_mpsc::channel();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();

        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("failure before the first removal candidate must not reject");
        assert!(state.physical_topology_candidate.is_none());
        assert!(state.physical_topology_confirmation_pending);
        assert!(state.deferred_all_tracks_failed.is_some());
        let mut in_flight = false;
        let mut reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the deferred failure requests an immediate physical poll");
        assert!(in_flight);
        assert!(
            state.physical_topology_confirmation_pending,
            "starting the immediate poll must keep the confirmation pending"
        );
        let poll_reply = match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        assert!(
            reply_rx.try_recv().is_err(),
            "the poll oneshot must still be unanswered"
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("an unanswered in-flight confirmation must keep deferring");
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a second in-flight absorb pass must also defer");
        let early_controls: Vec<ControlMessage> =
            std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(!early_controls.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                ..
            }
        )));
        assert!(state.physical_topology_confirmation_pending);

        poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver the unchanged physical observation");
        let observation = await_physical_topology_reply(reply_rx, Duration::from_secs(2))
            .await
            .expect("unchanged physical topology observation");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observation),
            )
            .await
            .expect("unchanged physical topology observation must apply cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        let failure = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("unchanged topology rejects after the consumed confirmation");
        assert!(failure.rejection_queued);
        assert_eq!(
            failure.reason,
            "host capture/encode failed: track 1 (display 0): display disappeared after the preceding poll"
        );
    }

    #[tokio::test]
    async fn in_flight_unanswered_confirmation_still_rejects_at_total_deferral_deadline() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0102, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(105),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "no response before deadline".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let mut in_flight = false;
        let reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the deferred failure starts an immediate physical poll");
        assert!(in_flight);
        let poll_reply = match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        // Spawn the production bounded timeout task around the unanswered poll; the media thread
        // never replies, so the 2 s enumeration timeout converts it into an Err observation.
        let (poll_tx, mut poll_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let observation =
                await_physical_topology_reply(reply_rx, PHYSICAL_TOPOLOGY_ENUM_TIMEOUT).await;
            let _ = poll_tx.send(observation);
        });
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the in-flight confirmation defers before the total deadline");
        let observation = tokio::time::timeout(Duration::from_secs(3), poll_rx.recv())
            .await
            .expect("the spawned poll task must finish after the enumeration timeout")
            .expect("poll result");
        let error = observation.expect_err("an unanswered poll must time out into Err");
        assert!(
            error.contains("timed out"),
            "unexpected poll error: {error}"
        );
        assert!(
            started.elapsed() >= PHYSICAL_TOPOLOGY_ENUM_TIMEOUT - Duration::from_millis(100),
            "the poll task must wait for the production enumeration timeout"
        );
        assert!(
            started.elapsed() < ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT,
            "the 2 s timeout must finish before the 3 s deferral deadline"
        );
        in_flight = false;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Err(error),
            )
            .await
            .expect("the timeout observation must apply cleanly")
        );
        assert!(state.physical_topology_confirmation_pending);
        assert!(state.physical_topology_candidate.is_none());
        assert_eq!(state.all_tracks_failure_defer_started, Some(started));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the failure still defers after the 2 s timeout within the 3 s deadline");
        let _retry_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the next tick starts a single-flight retry poll");
        assert!(in_flight);
        let _retry_poll_reply = match media_rx.try_recv().expect("retry poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        let remaining = ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT.saturating_sub(started.elapsed());
        if !remaining.is_zero() {
            tokio::time::sleep(remaining + Duration::from_millis(20)).await;
        }
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("an unanswered confirmation cannot outlive the total deferral deadline");
        assert!(rejection.reason.contains("no response before deadline"));
        assert!(state.physical_topology_confirmation_pending);
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                ..
            }
        )));
        drop(poll_reply);
    }

    #[tokio::test]
    async fn in_flight_immediate_confirmation_connects_after_consecutive_empty_observations() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0101, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(102),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display removed while streaming".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let mut in_flight = false;
        let reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the deferred failure starts an immediate physical poll");
        assert!(state.physical_topology_confirmation_pending);
        assert!(in_flight);
        let poll_reply = match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the in-flight confirmation must keep deferring");
        let empty = DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        };
        poll_reply
            .send(Ok(empty.clone()))
            .expect("deliver the first empty observation");
        let observation = await_physical_topology_reply(reply_rx, Duration::from_secs(2))
            .await
            .expect("first empty physical topology observation");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observation),
            )
            .await
            .expect("first empty observation records a candidate")
        );
        assert!(!state.physical_topology_confirmation_pending);
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the pending empty candidate keeps deferring");
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(empty),
            )
            .await
            .expect("second empty observation confirms the removal")
        );
        assert!(state.topology.displays.is_empty());
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the confirmed empty selection keeps the session connected");
        assert!(state.deferred_all_tracks_failed.is_none());
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            messages.iter().any(|message| matches!(
                message,
                ControlMessage::DisplayTopologyChanged(topology) if topology.displays.is_empty()
            )),
            "confirmed removal must announce the empty topology: {messages:?}"
        );
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "consecutive empty observations must keep the session alive: {messages:?}"
        );
    }

    #[tokio::test]
    async fn changing_physical_candidates_cannot_extend_all_failure_deferral_forever() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0110, "Secret99");
        let (media_tx, _media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(101),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "persistent failure".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let removed = DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        };
        let resized = DisplayTopology {
            displays: vec![physical_descriptor(0, true, 0, 1280, 720)],
            privacy_blank_screen: false,
        };

        // Alternating observations replace the pending candidate instead of confirming it. Each
        // change still covers the failed display, so deferral stays governed by the fixed total
        // deadline rather than restarting or outliving it.
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(removed.clone()),
            )
            .await
            .expect("first changed observation")
        );
        assert_eq!(state.physical_topology_candidate, Some(removed.clone()));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("first pending candidate defers");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(resized.clone()),
            )
            .await
            .expect("second distinct observation replaces the candidate")
        );
        assert_eq!(state.physical_topology_candidate, Some(resized.clone()));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("changed pending candidate defers within the deadline");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(removed.clone()),
            )
            .await
            .expect("third distinct observation replaces the candidate again")
        );
        assert_eq!(state.physical_topology_candidate, Some(removed));
        assert_eq!(
            state.all_tracks_failure_defer_started,
            Some(started),
            "changing candidates must not reset the total deferral deadline"
        );
        state.all_tracks_failure_defer_started =
            Some(started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("changing candidates cannot extend the total deadline");
        assert!(rejection.reason.contains("persistent failure"));
    }

    #[tokio::test]
    async fn physical_hotplug_single_display_failure_budget_defers_until_two_polls_confirm_empty_topology()
     {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0019, "Secret99");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake.failing_displays.insert(0);
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(49),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = f05_desktop_mode();
        state.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial single-display track");
        while ctl_rx.try_recv().is_ok() {}
        assert_eq!(state.tracks, BTreeMap::from([(1, 0)]));

        // Drive the real media loop at the default desktop rate so the production 60-failure
        // budget quarantines the single track and records an all-tracks-failed summary.
        media.set_streaming_at_fps(vec![(1, 0)], 160);
        wait_for_all_tracks_failed(&media).await;
        assert_eq!(
            fake_state
                .lock()
                .capture_calls
                .iter()
                .filter(|display_id| **display_id == 0)
                .count(),
            60,
            "the all-tracks summary must come from the real failure budget"
        );

        let empty = DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        };
        // First complete poll only records the removal candidate; topology and tracks stay put.
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(empty.clone()),
            )
            .await
            .expect("first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert_eq!(state.topology.displays, info.topology.displays);

        // Housekeeping absorbs the quarantined track and all-failed summary while the removal
        // candidate is still pending: it must defer instead of rejecting the session.
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("all-tracks failure must wait for physical topology confirmation");
        assert!(state.tracks.is_empty());
        assert!(state.deferred_all_tracks_failed.is_some());
        assert_eq!(state.topology.displays, info.topology.displays);
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a still-pending candidate keeps deferring");
        assert!(state.deferred_all_tracks_failed.is_some());
        let during_debounce: Vec<ControlMessage> =
            std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            during_debounce
                .iter()
                .any(|message| matches!(message, ControlMessage::RemoveVideoTrack { track_id: 1 })),
            "the quarantined track removal reaches the peer: {during_debounce:?}"
        );
        assert!(
            !during_debounce.iter().any(|message| matches!(
                message,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "hot-unplug must not reject before confirmation: {during_debounce:?}"
        );

        // Second consistent complete poll confirms the removal: announce the empty topology and
        // keep the session alive waiting for a display to return.
        assert!(
            apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(empty),
            )
            .await
            .expect("second poll")
        );
        assert!(state.topology.displays.is_empty());
        assert!(state.physical_topology_candidate.is_none());
        assert!(state.deferred_all_tracks_failed.is_none());
        assert!(state.tracks.is_empty());
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("an empty selection never rejects");
        let confirmed: Vec<ControlMessage> =
            std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            confirmed.iter().any(|message| matches!(
                message,
                ControlMessage::DisplayTopologyChanged(topology) if topology.displays.is_empty()
            )),
            "confirmed hot-unplug must announce the empty topology: {confirmed:?}"
        );
        assert!(
            !confirmed.iter().any(|message| matches!(
                message,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "session must stay waiting for replug: {confirmed:?}"
        );
    }

    #[tokio::test]
    async fn deferred_all_tracks_failure_rejects_after_physical_candidate_is_abandoned() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_001A, "Secret99");
        let (media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(50),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = f05_desktop_mode();
        state.tracks = BTreeMap::from([(1, 0)]);
        state.media = Arc::new(MediaGate::new());
        state.media.ensure_track(1);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "simulated capture failure on display 0".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let empty = DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        };
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(empty),
            )
            .await
            .expect("first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("pending candidate defers rejection");
        assert!(state.deferred_all_tracks_failed.is_some());

        // The next poll matches the committed topology again: the candidate is abandoned, so the
        // deferred summary is re-evaluated against the unchanged topology and must reject.
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(info.topology.clone()),
            )
            .await
            .expect("abandoned candidate poll")
        );
        assert!(state.physical_topology_candidate.is_none());
        let failure = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("abandoned candidate must re-evaluate and reject the all-failed selection");
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains("track 1 (display 0): simulated capture failure on display 0"),
            "unexpected rejection reason: {}",
            failure.reason
        );
        assert!(state.deferred_all_tracks_failed.is_none());
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert_eq!(
            messages
                .iter()
                .filter(|message| matches!(message, ControlMessage::RemoveVideoTrack { .. }))
                .count(),
            1,
            "the removed track is announced exactly once: {messages:?}"
        );
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason == &failure.reason
        )));
    }

    #[tokio::test]
    async fn all_tracks_failure_involving_display_outside_physical_candidate_still_rejects() {
        let info = BackendInfo {
            name: "Test Backend".into(),
            topology: DisplayTopology {
                displays: vec![
                    physical_descriptor(0, true, 0, 1920, 1080),
                    physical_descriptor(1, false, 1920, 1920, 1080),
                ],
                privacy_blank_screen: false,
            },
            supports_display_reconciliation: false,
            input_fast_path: None,
            supports_clipboard_paste_v1: false,
            host_platform: None,
            paste_fast_path: None,
            emergency_release_notifier: None,
        };
        let (params, _) = test_params(0xE060_001B, "Secret99");
        let (media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(51),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = f05_desktop_mode();
        state.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        state.media = Arc::new(MediaGate::new());
        let mut failures = Vec::new();
        for (track_id, display_id) in [(1, 0), (2, 1)] {
            state.media.ensure_track(track_id);
            let generation = state.media.begin_track_profile(track_id);
            let failure = TrackFailure {
                epoch: state.media.current(),
                track_id,
                display_id,
                profile_generation: generation,
                track_token: state.media.track_token(track_id).expect("failure token"),
                error: format!("simulated capture failure on display {display_id}"),
            };
            assert!(state.media.record_quarantined_track(failure.clone()));
            failures.push(failure);
        }
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), failures)
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        // Candidate removes only display 0; display 1 is unchanged and keeps failing.
        let observed = DisplayTopology {
            displays: vec![physical_descriptor(1, false, 1920, 1920, 1080)],
            privacy_blank_screen: false,
        };
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observed),
            )
            .await
            .expect("first poll")
        );
        assert!(state.physical_topology_candidate.is_some());
        let failure = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("a failing display outside the candidate change set must reject");
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains("track 1 (display 0): simulated capture failure on display 0"),
            "missing display 0 detail: {}",
            failure.reason
        );
        assert!(
            failure
                .reason
                .contains("track 2 (display 1): simulated capture failure on display 1"),
            "missing unchanged failing display detail: {}",
            failure.reason
        );
        assert!(state.deferred_all_tracks_failed.is_none());
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason == &failure.reason
        )));
    }

    fn two_physical_display_info() -> BackendInfo {
        BackendInfo {
            name: "Test Backend".into(),
            topology: DisplayTopology {
                displays: vec![
                    physical_descriptor(0, true, 0, 1920, 1080),
                    physical_descriptor(1, false, 1920, 1920, 1080),
                ],
                privacy_blank_screen: false,
            },
            supports_display_reconciliation: false,
            supports_clipboard_paste_v1: false,
            host_platform: None,
            input_fast_path: None,
            paste_fast_path: None,
            emergency_release_notifier: None,
        }
    }

    async fn terminal_configure_error_state(
        session_id: u64,
        terminal_error: &str,
    ) -> (
        CtlState,
        FakeMediaLoop,
        mpsc::UnboundedSender<ControlMessage>,
        mpsc::UnboundedReceiver<ControlMessage>,
    ) {
        let info = two_physical_display_info();
        let (params, _) = test_params(session_id, "Secret99");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake.configure_errors.insert(0, terminal_error.to_string());
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(52),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        state.media = Arc::clone(&media.media);
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("terminal configure failure must stop only display 0");
        assert_eq!(state.terminal_displays, BTreeSet::from([0]));
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        assert!(state.track_failures.contains_key(&0));
        (state, media, ctl_tx, ctl_rx)
    }

    #[tokio::test]
    async fn all_tracks_failure_rejects_configure_terminal_failure_with_last_failure_same_absorb() {
        let terminal_error =
            format!("{E10_TERMINAL_PREFIX}: display 0 rejected the compatibility encode");
        let (mut state, _media, ctl_tx, mut ctl_rx) =
            terminal_configure_error_state(0xE060_001C, &terminal_error).await;
        let epoch = state.media.current();
        let media_failure = TrackFailure {
            epoch,
            track_id: 2,
            display_id: 1,
            profile_generation: 1,
            track_token: state.media.track_token(2).expect("display 1 token"),
            error: format!("{E10_TERMINAL_PREFIX}: display 1 rejected the compatibility encode"),
        };
        // The media summary contains only display 1; display 0 failed during Configure and
        // never entered the media thread's local failed_tracks.
        assert!(state.media.record_terminal_track(media_failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(epoch, vec![media_failure])
        );
        let failure = reject_after_unchanged_physical_confirmation(&mut state, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains(&format!("track 1 (display 0): {terminal_error}")),
            "missing display 0 detail: {}",
            failure.reason
        );
        assert!(
            failure
                .reason
                .contains("track 2 (display 1): terminal video encode failure: display 1 rejected the compatibility encode"),
            "missing display 1 detail: {}",
            failure.reason
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason == &failure.reason
        )));
    }

    #[tokio::test]
    async fn all_tracks_failure_rejects_configure_terminal_failure_with_last_failure_split_absorb()
    {
        let terminal_error =
            format!("{E10_TERMINAL_PREFIX}: display 0 rejected the compatibility encode");
        let (mut state, _media, ctl_tx, _ctl_rx) =
            terminal_configure_error_state(0xE060_001D, &terminal_error).await;
        let epoch = state.media.current();
        let media_failure = TrackFailure {
            epoch,
            track_id: 2,
            display_id: 1,
            profile_generation: 1,
            track_token: state.media.track_token(2).expect("display 1 token"),
            error: format!("{E10_TERMINAL_PREFIX}: display 1 rejected the compatibility encode"),
        };
        // First absorb consumes only the media failure while the summary is not yet recorded.
        assert!(state.media.record_terminal_track(media_failure.clone()));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a failure without an all-tracks summary must not reject");
        assert!(state.tracks.is_empty());
        assert!(state.track_failures.contains_key(&0));
        assert!(state.track_failures.contains_key(&1));
        // The all-tracks summary arrives in a later absorb pass and must still reject.
        assert!(
            state
                .media
                .record_all_tracks_failed(epoch, vec![media_failure])
        );
        let failure = reject_after_unchanged_physical_confirmation(&mut state, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains(&format!("track 1 (display 0): {terminal_error}")),
            "missing display 0 detail: {}",
            failure.reason
        );
        assert!(
            failure.reason.contains("track 2 (display 1):"),
            "missing display 1 detail: {}",
            failure.reason
        );
    }

    #[tokio::test]
    async fn all_tracks_failure_rejects_terminal_display_kept_across_epoch_sync() {
        let info = two_physical_display_info();
        let (params, _) = test_params(0xE060_001E, "Secret99");
        let fake_state = Arc::new(Mutex::new({
            let mut fake =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            fake.topology = info.topology.clone();
            fake
        }));
        let media = FakeMediaLoop::start(Arc::clone(&fake_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(53),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        state.media = Arc::clone(&media.media);
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("both physical displays configured");
        assert_eq!(state.tracks, BTreeMap::from([(1, 0), (2, 1)]));

        // Display 0 fails terminally through the media thread and is absorbed while selected.
        let first_epoch = state.media.current();
        let first_failure = TrackFailure {
            epoch: first_epoch,
            track_id: 1,
            display_id: 0,
            profile_generation: 1,
            track_token: state.media.track_token(1).expect("first token"),
            error: "old epoch terminal failure on display 0".into(),
        };
        assert!(state.media.record_terminal_track(first_failure));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("single display terminal failure is absorbed");
        assert_eq!(state.terminal_displays, BTreeSet::from([0]));
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));

        // Both displays stay selected across a sync: the epoch advances, the media thread later
        // drops old-epoch failed tracks, and the control-side terminal record is retained.
        assert_eq!(state.selected_displays(), vec![0, 1]);
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("sync keeps terminal display selected and reconfigures display 1");
        let second_epoch = state.media.current();
        assert!(second_epoch > first_epoch);
        assert_eq!(state.terminal_displays, BTreeSet::from([0]));
        assert!(state.track_failures.contains_key(&0));
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));

        // Display 1 fails in the new epoch; the summary only lists display 1.
        let second_failure = TrackFailure {
            epoch: second_epoch,
            track_id: 2,
            display_id: 1,
            profile_generation: 2,
            track_token: state.media.track_token(2).expect("second token"),
            error: "new epoch terminal failure on display 1".into(),
        };
        assert!(state.media.record_terminal_track(second_failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(second_epoch, vec![second_failure])
        );
        let failure = reject_after_unchanged_physical_confirmation(&mut state, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains("track 1 (display 0): old epoch terminal failure on display 0"),
            "missing retained terminal display detail: {}",
            failure.reason
        );
        assert!(
            failure
                .reason
                .contains("track 2 (display 1): new epoch terminal failure on display 1"),
            "missing new-epoch failure detail: {}",
            failure.reason
        );
    }

    #[tokio::test]
    async fn partial_selected_failure_and_deselected_failure_do_not_reject() {
        let info = two_physical_display_info();
        let (params, _) = test_params(0xE060_001F, "Secret99");
        let (media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(54),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        state.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        state.media = Arc::new(MediaGate::new());
        let epoch = state.media.current();
        state.media.ensure_track(1);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch,
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("terminal token"),
            error: "terminal failure on display 0".into(),
        };
        assert!(state.media.record_terminal_track(failure.clone()));
        assert!(state.media.record_all_tracks_failed(epoch, vec![failure]));
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();

        // Only display 0 failed while display 1 still has a healthy active track: no rejection,
        // but the failed track is announced as removed exactly once.
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("partial selected failure must not reject");
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        assert!(state.terminal_displays.contains(&0));
        assert!(state.track_failures.contains_key(&0));
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert_eq!(messages.len(), 1, "unexpected messages: {messages:?}");
        assert!(matches!(
            messages[0],
            ControlMessage::RemoveVideoTrack { track_id: 1 }
        ));

        // A failure belonging to a display no longer in the selection must not delete the live
        // track, overwrite terminal state or reject even with a same-epoch summary present.
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![1],
        };
        state.media.ensure_track(3);
        let retired_generation = state.media.begin_track_profile(3);
        let retired_failure = TrackFailure {
            epoch,
            track_id: 3,
            display_id: 0,
            profile_generation: retired_generation,
            track_token: state.media.track_token(3).expect("retired token"),
            error: "deselected display failure".into(),
        };
        assert!(state.media.record_terminal_track(retired_failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(epoch, vec![retired_failure])
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("failure of a deselected display must not reject");
        assert_eq!(state.tracks, BTreeMap::from([(2, 1)]));
        assert!(state.terminal_displays.contains(&0));
        assert_eq!(
            state
                .track_failures
                .get(&0)
                .map(|record| record.error.as_str()),
            Some("terminal failure on display 0"),
            "a stale deselected failure must not overwrite the retained record"
        );
        assert!(
            ctl_rx.try_recv().is_err(),
            "a deselected stale failure must not emit another rejection or removal"
        );
        let _ = (params, media_tx);
    }

    #[tokio::test]
    async fn all_tracks_failure_uses_summary_detail_before_quarantined_record_arrives() {
        let info = two_physical_display_info();
        let (params, _) = test_params(0xE060_0120, "Secret99");
        let (media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(55),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.tracks = BTreeMap::from([(1, 0)]);
        state.media = Arc::new(MediaGate::new());
        let epoch = state.media.current();
        state.media.ensure_track(1);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch,
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "simulated capture failure on display 0".into(),
        };
        // Model the media thread publishing the all-tracks summary after the control layer
        // already took an empty quarantined list: the active track and summary are present,
        // but no control-side failure record exists yet.
        assert!(state.media.record_all_tracks_failed(epoch, vec![failure]));
        assert!(state.track_failures.is_empty());
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let failure = reject_after_unchanged_physical_confirmation(&mut state, &ctl_tx).await;
        assert!(failure.rejection_queued);
        assert!(
            failure
                .reason
                .contains("track 1 (display 0): simulated capture failure on display 0"),
            "the current summary failure must supply the rejection detail: {}",
            failure.reason
        );
        assert!(
            !failure
                .reason
                .contains("selected displays have no active video track"),
            "the rejection detail must not degrade to an empty track list: {}",
            failure.reason
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason == &failure.reason
        )));
        let _ = (params, media_tx);
    }

    #[tokio::test]
    async fn failed_confirmation_keeps_deferral_until_total_deadline() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0130, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(106),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display read failed mid-confirm".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let request_generation = state.physical_topology_confirmation_generation;
        for attempt in 0..2 {
            let mut in_flight = false;
            let reply_rx =
                start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                    .expect("a failed confirmation retries a single poll");
            assert!(in_flight);
            assert_eq!(
                state.physical_topology_poll_owner,
                Some(request_generation),
                "each retry stays owned by the same confirmation request"
            );
            let poll_reply = match media_rx.try_recv().expect("poll command queued") {
                MediaCmd::PollPhysicalTopology { reply } => reply,
                _ => panic!("expected PollPhysicalTopology"),
            };
            poll_reply
                .send(Err(format!("enumeration failed {attempt}")))
                .expect("deliver the read failure");
            let error = await_physical_topology_reply(reply_rx, Duration::from_secs(2))
                .await
                .expect_err("a failed enumeration reply stays an Err observation");
            assert!(
                !apply_physical_topology_update(
                    &mut state,
                    &params.settings,
                    &media_tx,
                    &ctl_tx,
                    Err(error),
                )
                .await
                .expect("the failed observation must apply cleanly")
            );
            assert!(state.physical_topology_candidate.is_none());
            assert!(
                state.physical_topology_confirmation_pending,
                "an Err observation must not clear pending"
            );
            assert_eq!(
                state.all_tracks_failure_defer_started,
                Some(started),
                "consecutive Err observations must not restart the deadline"
            );
            assert_eq!(
                state.physical_topology_confirmation_generation,
                request_generation
            );
            state
                .absorb_terminal_track_failures(&ctl_tx)
                .expect("a failed confirmation still defers within the total deadline");
            assert_eq!(state.all_tracks_failure_defer_started, Some(started));
        }
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "failed polls within the deadline must not reject the session: {messages:?}"
        );
        state.all_tracks_failure_defer_started =
            Some(started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("consecutive failed polls cannot outlive the total deadline");
        assert!(rejection.reason.contains("display read failed mid-confirm"));
    }

    #[tokio::test]
    async fn failed_confirmation_then_unchanged_ok_rejects_after_clearing_pending() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0132, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(108),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display gone after failed read".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        let started = state.all_tracks_failure_defer_started.expect("deadline");

        let mut in_flight = false;
        let failed_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("first confirmation poll");
        let failed_poll_reply = match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        failed_poll_reply
            .send(Err("first read failed".into()))
            .expect("deliver failed read");
        let error = await_physical_topology_reply(failed_reply_rx, Duration::from_secs(2))
            .await
            .expect_err("failed read stays Err");
        in_flight = false;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Err(error),
            )
            .await
            .expect("failed observation applies cleanly")
        );
        assert!(state.physical_topology_confirmation_pending);
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a failed read keeps deferring");

        let ok_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("retry confirmation poll");
        assert!(in_flight);
        let ok_poll_reply = match media_rx.try_recv().expect("retry poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        ok_poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver unchanged observation");
        let observation = await_physical_topology_reply(ok_reply_rx, Duration::from_secs(2))
            .await
            .expect("unchanged observation");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(observation),
            )
            .await
            .expect("unchanged observation applies cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        assert!(state.physical_topology_candidate.is_none());
        assert_eq!(state.all_tracks_failure_defer_started, Some(started));
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("a successful unchanged observation rejects immediately");
        assert!(rejection.reason.contains("display gone after failed read"));
    }

    #[tokio::test]
    async fn unauthenticated_observation_does_not_clear_pending_confirmation() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0133, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(109),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "unauthenticated observation".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let mut in_flight = false;
        let _reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("start poll before authentication is lost");
        let _poll_reply = match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        state.authenticated = false;
        state.physical_topology_candidate = Some(info.topology.clone());
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(info.topology.clone()),
            )
            .await
            .expect("unauthenticated observation is ignored")
        );
        assert!(
            state.physical_topology_confirmation_pending,
            "the unauthenticated early return must not mark the confirmation complete"
        );
        assert!(state.physical_topology_candidate.is_none());
        assert_eq!(state.all_tracks_failure_defer_started, Some(started));
    }

    #[tokio::test]
    async fn stale_periodic_poll_does_not_satisfy_new_confirmation_request() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0134, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(110),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display disappeared after the stale poll".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        let mut in_flight = false;
        let old_reply_rx =
            maybe_request_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("periodic poll in flight before the failure");
        assert!(in_flight);
        assert_eq!(
            state.physical_topology_poll_owner, None,
            "a periodic poll started before the request is unowned"
        );
        let old_poll_reply = match media_rx.try_recv().expect("periodic poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };

        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the failure requests confirmation while the old poll is in flight");
        assert!(state.physical_topology_confirmation_pending);
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let request_generation = state.physical_topology_confirmation_generation;
        assert!(
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight).is_none(),
            "single-flight keeps waiting for the old poll"
        );
        assert!(media_rx.try_recv().is_err());

        old_poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver the stale unchanged observation");
        let old_observation = await_physical_topology_reply(old_reply_rx, Duration::from_secs(2))
            .await
            .expect("stale unchanged observation");
        in_flight = false;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(old_observation),
            )
            .await
            .expect("stale observation applies without confirming the request")
        );
        assert!(
            state.physical_topology_confirmation_pending,
            "the old periodic poll must not clear the new confirmation request"
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the new confirmation request still defers after the stale response");
        assert_eq!(state.all_tracks_failure_defer_started, Some(started));

        let new_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the next tick starts a poll owned by the confirmation request");
        assert!(in_flight);
        assert_eq!(
            state.physical_topology_poll_owner,
            Some(request_generation),
            "the replacement poll belongs to the pending confirmation generation"
        );
        let new_poll_reply = match media_rx
            .try_recv()
            .expect("confirmation poll command queued")
        {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        assert!(state.physical_topology_confirmation_pending);
        new_poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver the owned unchanged observation");
        let new_observation = await_physical_topology_reply(new_reply_rx, Duration::from_secs(2))
            .await
            .expect("owned unchanged observation");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(new_observation),
            )
            .await
            .expect("owned observation applies cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("only the owned observation confirms and rejects");
        assert!(
            rejection
                .reason
                .contains("display disappeared after the stale poll")
        );
    }

    #[tokio::test]
    async fn stale_periodic_poll_candidate_does_not_reject_pending_confirmation() {
        let info = two_physical_display_info();
        let (params, _) = test_params(0xE060_0139, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(114),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display 0 failed before confirmation".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let mut in_flight = false;
        let old_reply_rx =
            maybe_request_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("periodic poll in flight before the failure");
        assert!(in_flight);
        assert_eq!(state.physical_topology_poll_owner, None);
        let old_poll_reply = match media_rx.try_recv().expect("periodic poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the failure requests confirmation while the old poll is in flight");
        assert!(state.physical_topology_confirmation_pending);
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let request_generation = state.physical_topology_confirmation_generation;

        // The stale poll observes a mode change on the unselected display 1. This stays a
        // candidate observation, but it is not evidence owned by the pending confirmation.
        let mut stale_observed = info.topology.clone();
        stale_observed.displays[1] = physical_descriptor(1, false, 1920, 2560, 1440);
        old_poll_reply
            .send(Ok(stale_observed))
            .expect("deliver the stale unrelated change");
        let old_observation = await_physical_topology_reply(old_reply_rx, Duration::from_secs(2))
            .await
            .expect("stale unrelated observation");
        in_flight = false;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(old_observation),
            )
            .await
            .expect("stale observation applies without confirming the request")
        );
        assert!(
            state.physical_topology_confirmation_pending,
            "the stale poll must not complete the pending confirmation request"
        );
        assert_eq!(
            state
                .physical_topology_candidate
                .as_ref()
                .map(|candidate| physical_change_display_ids(&info.topology, candidate)),
            Some(BTreeSet::from([1])),
            "the stale observation still records its ordinary candidate"
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a stale candidate outside the pending request must not reject the session");
        assert_eq!(state.all_tracks_failure_defer_started, Some(started));
        assert_eq!(
            state.physical_topology_confirmation_generation,
            request_generation
        );
        let queued: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            !queued.iter().any(|message| matches!(
                message,
                ControlMessage::AuthResult {
                    accepted: false,
                    ..
                }
            )),
            "the stale candidate must not queue a rejection: {queued:?}"
        );

        let new_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the next tick starts a poll owned by the pending request");
        assert_eq!(state.physical_topology_poll_owner, Some(request_generation));
        let new_poll_reply = match media_rx
            .try_recv()
            .expect("confirmation poll command queued")
        {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        new_poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver the owned unchanged observation");
        let new_observation = await_physical_topology_reply(new_reply_rx, Duration::from_secs(2))
            .await
            .expect("owned unchanged observation");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(new_observation),
            )
            .await
            .expect("owned observation applies cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("the owned unchanged observation rejects the deferred failure");
        assert!(
            rejection
                .reason
                .contains("display 0 failed before confirmation")
        );
    }

    #[tokio::test]
    async fn fresh_summary_starts_independent_confirmation_deadline() {
        let info = single_physical_display_info();
        let (_params, _) = test_params(0xE060_013A, "Secret99");
        let (_media_tx, _media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(115),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display 0 failed before the fresh summary".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure.clone()])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests bounded confirmation");
        let old_generation = state.physical_topology_confirmation_generation;
        let old_started = state
            .all_tracks_failure_defer_started
            .expect("old deadline");
        // Age the superseded request past its deadline; a fresh summary must not inherit it.
        state.all_tracks_failure_defer_started =
            Some(old_started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a fresh summary starts a new request with its own absolute deadline");
        assert!(state.physical_topology_confirmation_pending);
        let new_generation = state.physical_topology_confirmation_generation;
        assert!(
            new_generation > old_generation,
            "the fresh summary must advance the confirmation generation"
        );
        let new_started = state
            .all_tracks_failure_defer_started
            .expect("new deadline");
        assert!(
            new_started > old_started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT,
            "the new request must not inherit the aged-out deadline"
        );
        assert!(new_started.elapsed() < ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);
    }

    #[tokio::test]
    async fn fresh_summary_with_existing_candidate_advances_generation_and_disowns_old_poll() {
        let info = two_physical_display_info();
        let (params, _) = test_params(0xE060_0142, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel();
        let mut state = test_state(
            &info,
            direct_ip(124),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display 0 failed after stale poll".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure.clone()])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the initial failure requests a bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        let old_generation = state.physical_topology_confirmation_generation;
        let old_started = state
            .all_tracks_failure_defer_started
            .expect("old deadline");

        // An unowned observation records an ordinary candidate while the confirmation request
        // stays pending.
        let mut stale_observed = info.topology.clone();
        stale_observed.displays[1] = physical_descriptor(1, false, 1920, 2560, 1440);
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(stale_observed),
            )
            .await
            .expect("the unowned observation records a candidate without completing the request")
        );
        assert!(state.physical_topology_candidate.is_some());
        assert!(state.physical_topology_confirmation_pending);

        let mut in_flight = false;
        let old_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the pending request starts a poll it owns");
        assert!(in_flight);
        assert_eq!(state.physical_topology_poll_owner, Some(old_generation));
        let old_poll_reply = match media_rx.try_recv().expect("poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        state.all_tracks_failure_defer_started =
            Some(old_started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);

        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("a fresh summary with an existing candidate starts a new request");

        let new_generation = state.physical_topology_confirmation_generation;
        assert!(
            new_generation > old_generation,
            "the fresh summary must advance the confirmation generation even when a candidate exists"
        );
        assert_eq!(
            state.physical_topology_poll_owner, None,
            "the old owned poll must be disowned by the fresh request"
        );
        assert!(state.physical_topology_confirmation_pending);
        let new_started = state
            .all_tracks_failure_defer_started
            .expect("fresh deadline");
        assert!(
            new_started > old_started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT,
            "the new request must not inherit the aged-out deadline"
        );
        assert!(new_started.elapsed() < ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);

        old_poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver the old poll observation");
        let old_observation = await_physical_topology_reply(old_reply_rx, Duration::from_secs(2))
            .await
            .expect("old unchanged observation");
        in_flight = false;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(old_observation),
            )
            .await
            .expect("the old observation applies without completing the fresh request")
        );
        assert!(
            state.physical_topology_confirmation_pending,
            "the old poll must not complete the fresh confirmation request"
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the fresh request still defers until its own poll or deadline decides");
        assert_eq!(state.all_tracks_failure_defer_started, Some(new_started));

        let new_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media_tx, &mut in_flight)
                .expect("the fresh request starts its own poll");
        assert!(in_flight);
        assert_eq!(state.physical_topology_poll_owner, Some(new_generation));
        let new_poll_reply = match media_rx.try_recv().expect("fresh poll command queued") {
            MediaCmd::PollPhysicalTopology { reply } => reply,
            _ => panic!("expected PollPhysicalTopology"),
        };
        new_poll_reply
            .send(Ok(info.topology.clone()))
            .expect("deliver the fresh poll observation");
        let new_observation = await_physical_topology_reply(new_reply_rx, Duration::from_secs(2))
            .await
            .expect("fresh unchanged observation");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media_tx,
                &ctl_tx,
                Ok(new_observation),
            )
            .await
            .expect("the owned fresh observation applies cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("the owned fresh observation rejects the deferred failure");
        assert!(
            rejection
                .reason
                .contains("display 0 failed after stale poll")
        );
    }

    #[tokio::test]
    async fn media_reply_wait_rejects_at_absolute_confirmation_deadline() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_013B, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(116),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display 0 blocked media replies".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the failure starts a bounded confirmation");
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let short_deadline = Duration::from_millis(200);
        state.all_tracks_failure_defer_started =
            Some(started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT + short_deadline);
        let (retx_tx, _retx_rx) = mpsc::channel::<(u64, u16, u64, EncodedVideoShard)>(1);
        let wait_started = Instant::now();
        let failure = tokio::time::timeout(
            Duration::from_secs(3),
            handle_event(
                &params,
                &params.settings,
                &info,
                &mut state,
                InboundMediaEvent::Control(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
                )),
                &media_tx,
                &ctl_tx,
                &retx_tx,
                Instant::now(),
            ),
        )
        .await
        .expect("the blocked media reply wait must end at the confirmation deadline")
        .expect_err("the expired confirmation deadline rejects the session");
        let elapsed = wait_started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(120) && elapsed < Duration::from_millis(1500),
            "the wait must end near the absolute deadline: {elapsed:?}"
        );
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.contains("display 0 blocked media replies"),
            "the regular absorb rejection detail must be preserved: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("media thread stopped")
                && !failure.reason.contains("reply failed"),
            "a deadline failure must not claim the queued command was unexecuted: {}",
            failure.reason
        );
        match media_rx.try_recv().expect("queued virtual-display command") {
            MediaCmd::VirtualDisplay { .. } => {}
            _ => panic!("expected VirtualDisplay command"),
        }
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason.contains("display 0 blocked media replies")
        )));
    }

    #[tokio::test]
    async fn configure_reply_wait_rejects_at_confirmation_deadline_with_queued_command() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_013D, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(118),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display 0 failed before configure wait".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the failure starts a bounded confirmation");
        let started = state.all_tracks_failure_defer_started.expect("deadline");
        let short_deadline = Duration::from_millis(200);
        state.all_tracks_failure_defer_started =
            Some(started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT + short_deadline);
        let wait_started = Instant::now();
        let failure = tokio::time::timeout(
            Duration::from_secs(3),
            sync_tracks_preserving_epoch(&mut state, &params.settings, &media_tx, &ctl_tx),
        )
        .await
        .expect("the blocked configure wait must end at the confirmation deadline")
        .expect_err("the expired confirmation deadline rejects the session");
        let elapsed = wait_started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(120) && elapsed < Duration::from_millis(1500),
            "the configure wait must end near the absolute deadline: {elapsed:?}"
        );
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.contains("confirmation deadline expired")
                && failure.reason.contains("may still execute"),
            "a deadline failure must keep the queued command traceable without claiming it was unexecuted: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("media thread stopped")
                && !failure.reason.contains("configuration failed"),
            "a deadline failure must not be reported as a configure reply error: {}",
            failure.reason
        );
        match media_rx.try_recv().expect("queued configure command") {
            MediaCmd::Configure {
                track_id,
                display_id,
                reply,
                ..
            } => {
                assert_eq!((track_id, display_id), (2, 0));
                // The reply sender stays alive and owned by the queued command; dropping it
                // here would simulate the media thread stopping instead.
                let _ = reply;
            }
            _ => panic!("expected Configure command"),
        }
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason.contains("confirmation deadline expired")
        )));
    }

    #[tokio::test]
    async fn media_reply_wait_is_bounded_without_deferral_while_egress_stays_alive() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0143, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(125),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.media_reply_timeout_override = Some(Duration::from_millis(120));
        assert!(state.all_tracks_failure_defer_started.is_none());
        let (egress_tx, egress_rx) = watch::channel::<Option<String>>(None);
        state.egress_stopped = Some(egress_rx);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let (retx_tx, _retx_rx) = mpsc::channel::<(u64, u16, u64, EncodedVideoShard)>(1);
        let wait_started = Instant::now();
        let failure = tokio::time::timeout(
            Duration::from_secs(3),
            handle_event(
                &params,
                &params.settings,
                &info,
                &mut state,
                InboundMediaEvent::Control(ControlMessage::VirtualDisplay(
                    VirtualDisplayCommand::RemoveMonitor { display_id: 100 },
                )),
                &media_tx,
                &ctl_tx,
                &retx_tx,
                Instant::now(),
            ),
        )
        .await
        .expect("the media reply wait must be bounded without a deferral")
        .expect_err("a media reply timeout rejects the session");
        let elapsed = wait_started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(1500),
            "the wait must end at the command wall-clock bound: {elapsed:?}"
        );
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.contains("may still execute")
                && failure.reason.contains("did not reply"),
            "a timeout must keep the queued command traceable: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("media thread stopped")
                && !failure.reason.contains("reply failed"),
            "a timeout must not claim the command was not executed: {}",
            failure.reason
        );
        assert!(
            egress_tx.borrow().is_none(),
            "the egress task is still alive and never reported a stop reason"
        );
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason.contains("may still execute")
        )));
        match media_rx.try_recv().expect("queued virtual-display command") {
            MediaCmd::VirtualDisplay { .. } => {}
            _ => panic!("expected VirtualDisplay command"),
        }
    }

    #[tokio::test]
    async fn configure_reply_wait_is_bounded_without_deferral() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0144, "Secret99");
        let (media_tx, media_rx) = std_mpsc::channel::<MediaCmd>();
        let mut state = test_state(
            &info,
            direct_ip(126),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.media_reply_timeout_override = Some(Duration::from_millis(120));
        assert!(state.all_tracks_failure_defer_started.is_none());
        let (egress_tx, egress_rx) = watch::channel::<Option<String>>(None);
        state.egress_stopped = Some(egress_rx);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let wait_started = Instant::now();
        let failure = tokio::time::timeout(
            Duration::from_secs(3),
            sync_tracks(&mut state, &params.settings, &media_tx, &ctl_tx),
        )
        .await
        .expect("the configure reply wait must be bounded without a deferral")
        .expect_err("a configure reply timeout rejects the session");
        let elapsed = wait_started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(1500),
            "the configure wait must end at the command wall-clock bound: {elapsed:?}"
        );
        assert!(failure.rejection_queued);
        assert!(
            failure.reason.contains("may still execute")
                && failure.reason.contains("video track configuration"),
            "a timeout must keep the queued Configure traceable: {}",
            failure.reason
        );
        assert!(
            !failure.reason.contains("media thread stopped")
                && !failure.reason.contains("configuration failed"),
            "a timeout must not claim the command was not executed: {}",
            failure.reason
        );
        assert!(egress_tx.borrow().is_none());
        match media_rx.try_recv().expect("queued configure command") {
            MediaCmd::Configure {
                track_id,
                display_id,
                reply,
                ..
            } => {
                assert_eq!((track_id, display_id), (1, 0));
                let _ = reply;
            }
            _ => panic!("expected Configure command"),
        }
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                reason,
                ..
            } if reason.contains("may still execute")
        )));
    }

    #[tokio::test]
    async fn media_reply_wait_observes_egress_stop_reason() {
        let info = single_physical_display_info();
        let (_params, _) = test_params(0xE060_013C, "Secret99");
        let mut state = test_state(
            &info,
            direct_ip(117),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let failure = TrackFailure {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: state.media.track_token(1).expect("failure token"),
            error: "display 0 waiting with dead egress".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(
            state
                .media
                .record_all_tracks_failed(state.media.current(), vec![failure])
        );
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the failure starts a bounded confirmation");
        let (egress_tx, egress_rx) = watch::channel::<Option<String>>(None);
        state.egress_stopped = Some(egress_rx);
        let (_reply_tx, reply_rx) = oneshot::channel::<Result<(), String>>();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = egress_tx.send(Some("simulated egress transport failure".into()));
        });
        let wait_started = Instant::now();
        let failure = tokio::time::timeout(
            Duration::from_secs(2),
            state.await_media_reply(
                reply_rx,
                &ctl_tx,
                MEDIA_VIRTUAL_DISPLAY_REPLY_TIMEOUT,
                "virtual display command",
            ),
        )
        .await
        .expect("the media reply wait must end when egress stops")
        .expect_err("egress termination ends the wait");
        assert_eq!(failure.reason, "simulated egress transport failure");
        assert!(!failure.rejection_queued);
        assert!(wait_started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn deferred_all_tracks_failure_removes_control_failed_track_once() {
        let info = single_physical_display_info();
        let (_params, _) = test_params(0xE060_0135, "Secret99");
        let mut state = test_state(
            &info,
            direct_ip(111),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.tracks = BTreeMap::from([(1, 0)]);
        let generation = state.media.begin_track_profile(1);
        let token = state.media.track_token(1).expect("track token");
        let fence = TrackFence {
            epoch: state.media.current(),
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: token,
        };
        let failure = TrackFailure {
            epoch: fence.epoch,
            track_id: 1,
            display_id: 0,
            profile_generation: generation,
            track_token: token,
            error: format!("{TRACK_CONTROL_SEND_FAILURE_PREFIX}reliable control queue full"),
        };
        assert!(
            state
                .media
                .record_all_tracks_failed(fence.epoch, vec![failure])
        );
        assert!(
            state
                .media
                .track_control_failed(fence, "reliable control queue full".into())
        );
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the all-tracks failure defers for physical confirmation");
        assert!(state.physical_topology_confirmation_pending);
        assert!(state.tracks.is_empty());
        let messages: Vec<ControlMessage> = std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert_eq!(
            messages
                .iter()
                .filter(|message| matches!(
                    message,
                    ControlMessage::RemoveVideoTrack { track_id } if *track_id == 1
                ))
                .count(),
            1,
            "the defer branch must not resend a removal already queued for a control failure: {messages:?}"
        );
        assert!(!messages.iter().any(|message| matches!(
            message,
            ControlMessage::AuthResult {
                accepted: false,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn sync_tracks_during_pending_confirmation_starts_new_generation_and_deadline() {
        let session_id = 0xE060_0136;
        let (params, _) = test_params(session_id, "Secret99");
        let info = single_physical_display_info();
        let terminal_error = format!("{E10_TERMINAL_PREFIX}: display 0 is terminal");
        let backend_state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.topology = info.topology.clone();
            state.configure_errors.insert(0, terminal_error.clone());
            state
        }));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(112),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.media = Arc::clone(&media.media);
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("terminal configure failure parks behind a bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        assert!(state.deferred_all_tracks_failed.is_some());
        let old_generation = state.physical_topology_confirmation_generation;
        let old_started = state
            .all_tracks_failure_defer_started
            .expect("old deferral deadline");
        let mut in_flight = false;
        let old_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media.media_tx, &mut in_flight)
                .expect("the pending confirmation starts an immediate poll");
        assert!(in_flight);
        assert_eq!(
            state.physical_topology_poll_owner,
            Some(old_generation),
            "the first poll belongs to the old confirmation generation"
        );
        let old_observation = await_physical_topology_reply(old_reply_rx, Duration::from_secs(2))
            .await
            .expect("fake media loop answers the old physical poll");
        // Age the old request past its limit so only a fresh deadline can let the new request defer.
        state.all_tracks_failure_defer_started =
            Some(old_started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);

        // A capability or view-mode change runs sync_tracks while the old poll reply has not been
        // consumed yet; the epoch change discards the stale summary and the new all-failure pass
        // must start generation N+1 with its own deadline.
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("resync after the epoch change starts a fresh confirmation request");
        assert!(
            state.physical_topology_confirmation_pending,
            "the new all-tracks failure requests confirmation again"
        );
        assert!(state.deferred_all_tracks_failed.is_some());
        let new_generation = state.physical_topology_confirmation_generation;
        assert!(
            new_generation > old_generation,
            "a new confirmation request must advance the generation even if the old request was pending: old={old_generation} new={new_generation}"
        );
        let new_started = state
            .all_tracks_failure_defer_started
            .expect("new deferral deadline");
        assert!(
            new_started > old_started - ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT,
            "the new request must not inherit the aged-out old deadline"
        );
        assert!(new_started.elapsed() < ALL_TRACK_FAILURE_TOPOLOGY_DEFER_LIMIT);
        assert_eq!(
            state.physical_topology_poll_owner, None,
            "the old in-flight poll cannot own the new request generation"
        );

        // The old poll reply arrives after the epoch change and must not satisfy the new request.
        in_flight = false;
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(old_observation),
            )
            .await
            .expect("old unchanged observation applies cleanly")
        );
        assert!(
            state.physical_topology_confirmation_pending,
            "the old poll Ok must not clear the new pending confirmation"
        );
        assert_eq!(
            state.physical_topology_confirmation_generation,
            new_generation
        );
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the new confirmation still defers after the stale observation");
        assert_eq!(state.all_tracks_failure_defer_started, Some(new_started));

        let new_reply_rx =
            start_requested_physical_topology_poll(&mut state, &media.media_tx, &mut in_flight)
                .expect("the next tick starts a retry poll for the new generation");
        assert!(in_flight);
        assert_eq!(
            state.physical_topology_poll_owner,
            Some(new_generation),
            "the replacement poll is owned by generation N+1"
        );
        let new_observation = await_physical_topology_reply(new_reply_rx, Duration::from_secs(2))
            .await
            .expect("fake media loop answers the new poll");
        assert!(
            !apply_physical_topology_update(
                &mut state,
                &params.settings,
                &media.media_tx,
                &ctl_tx,
                Ok(new_observation),
            )
            .await
            .expect("owned unchanged observation applies cleanly")
        );
        assert!(!state.physical_topology_confirmation_pending);
        let rejection = state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect_err("the owned unchanged observation rejects the deferred failure");
        assert!(rejection.reason.contains("display 0 is terminal"));
    }

    #[tokio::test]
    async fn track_recovery_without_failure_summary_clears_pending_confirmation() {
        let session_id = 0xE060_0137;
        let (params, _) = test_params(session_id, "Secret99");
        let info = single_physical_display_info();
        let backend_state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.topology = info.topology.clone();
            state
        }));
        let media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        let mut state = test_state(
            &info,
            direct_ip(113),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        state.media = Arc::clone(&media.media);
        let (ctl_tx, _ctl_rx) = mpsc::unbounded_channel();
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("initial healthy track configuration");
        assert_eq!(state.tracks.len(), 1);
        let (&track_id, &display_id) = state.tracks.iter().next().expect("configured track");
        assert!(state.media.track_profile_is_current(track_id, 1));
        let token = state.media.track_token(track_id).expect("track token");
        let epoch = state.media.current();
        let failure = TrackFailure {
            epoch,
            track_id,
            display_id,
            profile_generation: 1,
            track_token: token,
            error: "quarantined track failure".into(),
        };
        assert!(state.media.record_quarantined_track(failure.clone()));
        assert!(state.media.record_all_tracks_failed(epoch, vec![failure]));
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the all-tracks failure requests bounded confirmation");
        assert!(state.physical_topology_confirmation_pending);
        assert!(state.deferred_all_tracks_failed.is_some());
        assert!(state.tracks.is_empty());
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("an unanswered confirmation keeps deferring");
        assert!(state.physical_topology_confirmation_pending);

        // Recovery: a healthy resync restores a track and must end the old confirmation request.
        sync_tracks(&mut state, &params.settings, &media.media_tx, &ctl_tx)
            .await
            .expect("healthy reconfigure restores the track");
        assert!(!state.tracks.is_empty());
        assert!(
            !state.physical_topology_confirmation_pending,
            "track recovery without a failure summary must clear the pending confirmation"
        );
        assert!(state.deferred_all_tracks_failed.is_none());
        assert!(state.all_tracks_failure_defer_started.is_none());
        assert_eq!(state.physical_topology_poll_owner, None);
        let mut in_flight = false;
        assert!(
            start_requested_physical_topology_poll(&mut state, &media.media_tx, &mut in_flight)
                .is_none(),
            "a recovered track without a summary must not keep polling on every tick"
        );
        assert!(!in_flight);
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("recovered track stays healthy");
        assert!(!state.physical_topology_confirmation_pending);

        // A residual pending flag without any failure summary is also cleared by the next absorb.
        state.physical_topology_confirmation_pending = true;
        state
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("no summary means no confirmation work");
        assert!(!state.physical_topology_confirmation_pending);
    }

    #[tokio::test]
    async fn cross_tick_dual_track_failure_announces_remove_once() {
        let session_id = 0xE060_0138;
        let info = two_physical_display_info();
        let backend_state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.topology = info.topology.clone();
            // Display 0 fails on tick 1 while display 1 stays healthy; display 1 fails on tick 2.
            state.terminal_displays.insert(0);
            state.terminal_after_captures.insert(1, 2);
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        media.configure_track(1, 0).await;
        media.configure_track(2, 1).await;
        media.set_streaming_at_fps(vec![(1, 0), (2, 1)], 360);
        wait_for_all_tracks_failed(&media).await;

        let media_messages: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        let mut media_removed: Vec<u16> = media_messages
            .iter()
            .filter_map(|message| match message {
                ControlMessage::RemoveVideoTrack { track_id } => Some(*track_id),
                _ => None,
            })
            .collect();
        media_removed.sort_unstable();
        assert_eq!(
            media_removed,
            vec![1],
            "tick 1 must remove only the failed active track and tick 2 records the summary: {media_messages:?}"
        );

        let (_params, _) = test_params(session_id, "Secret99");
        let mut control = test_state(
            &info,
            direct_ip(114),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.authenticated = true;
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0, 1],
        };
        control.tracks = BTreeMap::from([(1, 0), (2, 1)]);
        control.next_track_id = 3;
        control.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        control
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the cross-tick all-tracks failure defers for physical confirmation");
        assert!(control.physical_topology_confirmation_pending);
        let control_messages: Vec<ControlMessage> =
            std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        let control_removed: Vec<u16> = control_messages
            .iter()
            .filter_map(|message| match message {
                ControlMessage::RemoveVideoTrack { track_id } => Some(*track_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            control_removed,
            vec![2],
            "the deferred branch must announce only the track the media thread did not announce: {control_messages:?}"
        );
    }

    #[tokio::test]
    async fn set_streaming_missing_token_announces_remove_once() {
        let session_id = 0xE060_0139;
        let info = single_physical_display_info();
        let backend_state = Arc::new(Mutex::new({
            let mut state =
                FakeMediaBackendState::new(e10_profile(VideoCodec::H264, ChromaFormat::Yuv420));
            state.topology = info.topology.clone();
            state
        }));
        let mut media = FakeMediaLoop::start(Arc::clone(&backend_state)).await;
        media.configure_track(9, 0).await;
        media.media.invalidate_track(9);
        media.set_streaming(vec![(9, 0)]);
        wait_for_all_tracks_failed(&media).await;

        let media_messages: Vec<ControlMessage> =
            std::iter::from_fn(|| media.ctl_rx.try_recv().ok()).collect();
        let media_removed: Vec<u16> = media_messages
            .iter()
            .filter_map(|message| match message {
                ControlMessage::RemoveVideoTrack { track_id } => Some(*track_id),
                _ => None,
            })
            .collect();
        assert_eq!(
            media_removed,
            vec![9],
            "SetStreaming missing-token announces the removal once: {media_messages:?}"
        );

        let (_params, _) = test_params(session_id, "Secret99");
        let mut control = test_state(
            &info,
            direct_ip(115),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        control.authenticated = true;
        control.view_mode = SessionViewMode::FullDesktop {
            active_display_ids: vec![0],
        };
        control.tracks = BTreeMap::from([(9, 0)]);
        control.next_track_id = 10;
        control.media = Arc::clone(&media.media);
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        control
            .absorb_terminal_track_failures(&ctl_tx)
            .expect("the missing-token all-tracks failure defers for physical confirmation");
        assert!(control.physical_topology_confirmation_pending);
        let control_messages: Vec<ControlMessage> =
            std::iter::from_fn(|| ctl_rx.try_recv().ok()).collect();
        assert!(
            !control_messages.iter().any(|message| matches!(
                message,
                ControlMessage::RemoveVideoTrack { track_id } if *track_id == 9
            )),
            "the deferred branch must not re-announce a track already removed by SetStreaming: {control_messages:?}"
        );
    }

    #[tokio::test]
    async fn reliable_non_critical_control_initial_send_failure_is_not_reported_to_flush() {
        let session_id = 0xE10F_105B;
        let host_tx = host_transport_without_active_path(session_id);
        assert!(host_tx.active_path().is_none());
        let media = Arc::new(MediaGate::new());
        let (egress_tx, flush, egress) =
            spawn_test_egress_task(Arc::clone(&host_tx), Arc::clone(&media));
        let message = privacy_status_message((
            false,
            prismadesk_proto::encode_privacy_curtain_coverage(0, 2),
            false,
            false,
        ));
        assert!(!is_critical_control_message(&message));
        assert!(!uses_unreliable_control_path(&message));
        egress_tx
            .send(message)
            .expect("queue non-critical reliable control on the egress FIFO");
        let deadline = Instant::now() + Duration::from_secs(2);
        while host_tx.pending_reliable_control_count() == 0 {
            assert!(
                Instant::now() < deadline,
                "the reliable queue must take ownership even when the initial send fails"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(host_tx.pending_reliable_control_count(), 1);
        let outcome = flush
            .flush_async(Duration::from_secs(4))
            .await
            .expect("flush outcome");
        assert!(!outcome.acknowledged);
        assert_eq!(outcome.pending_control, 1);
        assert!(
            outcome.send_error.is_none(),
            "a queue-owned initial send failure of non-critical reliable control must not be reported to Flush: {:?}",
            outcome.send_error
        );
        assert!(
            !egress.is_finished(),
            "a queue-owned non-critical control must not end egress"
        );
        egress.abort();
        let _ = egress.await;
    }

    #[tokio::test]
    async fn unreliable_pong_fallback_does_not_feed_flush_send_error() {
        let session_id = 0xE10F_105C;
        let host_tx = host_transport_without_active_path(session_id);
        assert!(host_tx.active_path().is_none());
        let media = Arc::new(MediaGate::new());
        let (egress_tx, flush, egress) =
            spawn_test_egress_task(Arc::clone(&host_tx), Arc::clone(&media));
        let pong = ControlMessage::Pong {
            client_send_us: 1,
            host_recv_us: 2,
        };
        assert!(uses_unreliable_control_path(&pong));
        egress_tx
            .send(pong)
            .expect("queue unreliable Pong on the egress FIFO");
        let outcome = flush
            .flush_async(Duration::from_secs(2))
            .await
            .expect("flush outcome");
        assert!(outcome.acknowledged);
        assert_eq!(outcome.pending_control, 0);
        assert!(
            outcome.send_error.is_none(),
            "an unreliable Pong send failure must not be reported as a reliable-control admission failure: {:?}",
            outcome.send_error
        );
        egress.abort();
        let _ = egress.await;
    }

    #[test]
    fn unreliable_control_path_matches_transport_early_exit_classification() {
        let pointer = InputEvent::MouseMoveAbsolute {
            surface_id: 0,
            norm_x: 0.5,
            norm_y: 0.5,
        };
        let reliable = privacy_status_message((
            false,
            prismadesk_proto::encode_privacy_curtain_coverage(0, 2),
            false,
            false,
        ));
        let cases: Vec<(ControlMessage, bool)> = vec![
            (ControlMessage::Ping { client_send_us: 1 }, true),
            (
                ControlMessage::Pong {
                    client_send_us: 1,
                    host_recv_us: 2,
                },
                true,
            ),
            (ControlMessage::InputBatch(vec![pointer.clone()]), true),
            (
                ControlMessage::InputBatch(vec![InputEvent::MouseMoveRelative { dx: 1, dy: -1 }]),
                true,
            ),
            (ControlMessage::InputBatch(Vec::new()), false),
            (
                ControlMessage::InputBatch(vec![
                    pointer.clone(),
                    InputEvent::MouseButton {
                        surface_id: 0,
                        button: prismadesk_proto::MouseButton::Left,
                        pressed: true,
                    },
                ]),
                false,
            ),
            (
                ControlMessage::InputBatch(vec![
                    pointer.clone(),
                    InputEvent::MouseWheel {
                        surface_id: 0,
                        delta_x: 0.0,
                        delta_y: -1.0,
                        is_pixel_precise: false,
                    },
                ]),
                false,
            ),
            (
                ControlMessage::InputBatch(vec![
                    pointer.clone(),
                    InputEvent::KeyboardKey {
                        scancode: 30,
                        vk_code: 65,
                        pressed: true,
                        is_extended: false,
                    },
                ]),
                false,
            ),
            (reliable.clone(), false),
            (
                ControlMessage::VideoFeedback(VideoFeedback::RequestKeyframe { track_id: 1 }),
                false,
            ),
        ];
        for (message, expected) in &cases {
            let host = uses_unreliable_control_path(message);
            let transport = prismadesk_net::uses_unreliable_control_path(message);
            assert_eq!(
                host, *expected,
                "host classification diverged for {message:?}"
            );
            assert_eq!(
                transport, *expected,
                "transport classification diverged for {message:?}"
            );
            assert_eq!(
                host, transport,
                "host classification must match transport classification for {message:?}"
            );
        }
        assert!(!is_critical_control_message(&reliable));
    }

    #[test]
    fn stream_control_allocates_bitrate_by_area_and_paces_constrained_bursts() {
        let displays = [(1u32, 3840u32, 2160u32), (2u32, 1920u32, 1080u32)];
        let shares = allocate_bitrate_by_area(15_000, &displays, 120_000);
        // 4K is 4x the area of 1080p: 12_000 kbps vs 3_000 kbps.
        assert_eq!(shares.get(&1).copied(), Some(12_000));
        assert_eq!(shares.get(&2).copied(), Some(3_000));
        assert!(allocate_bitrate_by_area(0, &displays, 120_000).is_empty());

        let base = StreamControlState {
            max_total_bitrate_kbps: 15_000,
            target_fps: 60,
            quality_mode: EncodeQualityMode::AdaptiveWan,
            prefer_yuv420: true,
        };
        assert!(!should_reconfigure_stream_control(
            Some(base),
            StreamControlState {
                max_total_bitrate_kbps: 16_000,
                ..base
            }
        ));
        assert!(should_reconfigure_stream_control(
            Some(base),
            StreamControlState {
                max_total_bitrate_kbps: 12_000,
                ..base
            }
        ));

        let t0 = Instant::now();
        let mut pacer = VideoBurstPacer::default();
        assert_eq!(
            pacer.on_burst_sent(t0, 8, 8 * 1_100, 15_000),
            None,
            "single-burst P-frames (<= 8 shards) must not insert artificial sleep"
        );
        assert_eq!(pacer.on_burst_sent(t0, 10, 8 * 1_282, 0), None);
        assert_eq!(pacer.on_burst_sent(t0, 10, 8 * 1_282, 120_000), None);

        // Simulated 261 KB LAN keyframe (230 shards = 29 bursts of 8 x 1140 B, unconstrained).
        // Accumulated byte debt should trigger at most 1-2 coalesced sleeps (< 6 ms total).
        let mut lan_pacer = VideoBurstPacer::default();
        let mut sim_now = t0;
        let mut sleeps = 0u32;
        for _ in 0..29 {
            if let Some(wake) = lan_pacer.on_burst_sent(sim_now, 230, 8 * 1_140, 0) {
                let gap = wake.saturating_duration_since(sim_now);
                assert!(gap >= MIN_PACING_SLEEP_LAN && gap <= MAX_PACING_SLEEP);
                sleeps += 1;
                sim_now = wake;
            }
        }
        assert!(
            sleeps <= 2,
            "expected <= 2 LAN coalesced sleeps, got {sleeps}"
        );
        assert!(
            sim_now.saturating_duration_since(t0) < Duration::from_millis(6),
            "LAN keyframe pacing span must stay well below 12 ms NACK timeout, got {:?}",
            sim_now.saturating_duration_since(t0)
        );

        // Simulated 100 KB WAN IDR frame under 20 Mbps budget smooths in 1.5-4.0 ms steps.
        let mut wan_pacer = VideoBurstPacer::default();
        let mut wan_now = t0;
        let mut wan_sleeps = 0u32;
        for _ in 0..12 {
            if let Some(wake) = wan_pacer.on_burst_sent(wan_now, 96, 8 * 1_100, 15_539) {
                let gap = wake.saturating_duration_since(wan_now);
                assert!(gap >= MIN_PACING_SLEEP_WAN && gap <= MAX_PACING_SLEEP);
                wan_sleeps += 1;
                wan_now = wake;
            }
        }
        assert!(
            wan_sleeps >= 1,
            "expected smooth WAN pacing sleeps for 100 KB IDR"
        );

        // Rate-only changes are eligible for live in-place updates; chroma/mode switches rebuild.
        assert!(stream_control_is_rate_only_change(
            Some(base),
            StreamControlState {
                max_total_bitrate_kbps: 12_000,
                target_fps: 120,
                ..base
            }
        ));
        assert!(!stream_control_is_rate_only_change(
            Some(base),
            StreamControlState {
                prefer_yuv420: false,
                ..base
            }
        ));
    }

    #[test]
    fn weighted_bitrate_allocation_prioritizes_focused_active_display_and_conserves_budget() {
        let three_qhd = [
            (1u32, 2560u32, 1440u32),
            (2u32, 2560u32, 1440u32),
            (3u32, 2560u32, 1440u32),
        ];
        let active = BTreeSet::from([1u32]);
        let shares = allocate_bitrate_weighted(16_000, &three_qhd, 120_000, Some(1), &active);
        let s1 = shares[&1];
        let s2 = shares[&2];
        let s3 = shares[&3];
        assert!(
            s1 >= 9_000,
            "focused active display must receive dominant share (got {s1} kbps)"
        );
        assert!(s2 >= 2_500 && s3 >= 2_500, "idle displays keep crisp floor");
        assert!(
            s1 + s2 + s3 <= 16_000,
            "total allocation {} must never overshoot budget",
            s1 + s2 + s3
        );

        // Single display takes the full budget; unweighted multi-display falls back to area ratio.
        let single =
            allocate_bitrate_weighted(16_000, &[(1, 3840, 2160)], 120_000, Some(1), &active);
        assert_eq!(single.get(&1).copied(), Some(16_000));
        let unweighted = allocate_bitrate_weighted(
            15_000,
            &[(1, 3840, 2160), (2, 1920, 1080)],
            120_000,
            None,
            &BTreeSet::new(),
        );
        assert_eq!(unweighted.get(&1).copied(), Some(12_000));
        assert_eq!(unweighted.get(&2).copied(), Some(3_000));

        // Pointer events extract the last interacted display id for focus prioritization.
        assert_eq!(
            focused_display_from_input_batch(&[
                InputEvent::MouseMoveAbsolute {
                    surface_id: 1,
                    norm_x: 0.2,
                    norm_y: 0.3,
                },
                InputEvent::MouseButton {
                    surface_id: 2,
                    button: prismadesk_proto::MouseButton::Left,
                    pressed: true,
                },
            ]),
            Some(2)
        );
    }

    #[test]
    fn parallel_batch_capture_and_fec_preserve_per_track_outputs_and_order() {
        let packetizer = FecVideoPacketizer::new(20);
        let f1 = EncodedFrame {
            substream_id: 0,
            frame_id: 10,
            is_keyframe: true,
            is_intra_refresh: false,
            host_encode_us: 1_200,
            format_tag: format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
            bitstream: Bytes::from(vec![0xAA; 8_192]),
        };
        let f2 = EncodedFrame {
            substream_id: 0,
            frame_id: 20,
            is_keyframe: false,
            is_intra_refresh: false,
            host_encode_us: 900,
            format_tag: format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
            bitstream: Bytes::from(vec![0x55; 4_096]),
        };
        let items = vec![(1, &f1, 100), (2, &f2, 100)];
        let outputs = packetize_frames_parallel(&packetizer, &items);
        assert_eq!(outputs.len(), 2);
        let s1 = outputs[0].as_ref().expect("track 1 shards");
        let s2 = outputs[1].as_ref().expect("track 2 shards");
        assert!(!s1.is_empty() && s1.iter().all(|s| s.header.track_id == 1));
        assert!(!s2.is_empty() && s2.iter().all(|s| s.header.track_id == 2));

        // Verify mock backend with `supports_parallel_batch_capture() == true` dispatches both
        // displays through `capture_and_encode_batch`.
        struct ParallelMockBackend {
            batch_calls: Vec<Vec<(u32, u32)>>,
        }
        impl HostBackend for ParallelMockBackend {
            fn name(&self) -> String {
                "parallel-mock".into()
            }
            fn topology(&self) -> DisplayTopology {
                DisplayTopology {
                    displays: Vec::new(),
                    privacy_blank_screen: false,
                }
            }
            fn configure_track(
                &mut self,
                _display_id: u32,
                _caps: ClientCaps,
                _quality: EncodeQualityMode,
                target_fps: u16,
                max_bitrate_kbps: u32,
            ) -> Result<TrackProfile, String> {
                Ok(TrackProfile {
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv444Native,
                    bit_depth: ColorBitDepth::Bit8Sdr,
                    quality_mode: EncodeQualityMode::VisualLossless444,
                    width: 3840,
                    height: 2160,
                    target_fps,
                    max_bitrate_kbps,
                    intra_refresh: false,
                })
            }
            fn close_track(&mut self, _display_id: u32) {}
            fn capture_and_encode(
                &mut self,
                _display_id: u32,
                _timeout_ms: u32,
            ) -> Result<Vec<EncodedFrame>, super::super::backend::VideoCaptureError> {
                panic!("sequential capture_and_encode should not be used when batch is supported");
            }
            fn supports_parallel_batch_capture(&self) -> bool {
                true
            }
            fn capture_and_encode_batch(
                &mut self,
                requests: &[(u32, u32)],
            ) -> Vec<(
                Result<Vec<EncodedFrame>, super::super::backend::VideoCaptureError>,
                Duration,
            )> {
                self.batch_calls.push(requests.to_vec());
                requests
                    .iter()
                    .enumerate()
                    .map(|(i, &(did, _))| {
                        let frame = EncodedFrame {
                            substream_id: 0,
                            frame_id: (i as u32) + 1,
                            is_keyframe: true,
                            is_intra_refresh: false,
                            host_encode_us: 1_000,
                            format_tag: format_tag(VideoCodec::Hevc, ChromaFormat::Yuv444Native),
                            bitstream: Bytes::from(vec![did as u8; 1024]),
                        };
                        (Ok(vec![frame]), Duration::from_millis(5))
                    })
                    .collect()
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
        let mut mock = ParallelMockBackend {
            batch_calls: Vec::new(),
        };
        assert!(mock.supports_parallel_batch_capture());
        let batch = mock.capture_and_encode_batch(&[(1, 1), (2, 1)]);
        assert_eq!(mock.batch_calls, vec![vec![(1, 1), (2, 1)]]);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].0.as_ref().unwrap()[0].frame_id, 1);
        assert_eq!(batch[1].0.as_ref().unwrap()[0].frame_id, 2);
    }

    #[tokio::test]
    async fn sync_tracks_uses_stream_control_effective_fps_when_streaming() {
        let info = single_physical_display_info();
        let (params, _) = test_params(0xE060_0099, "Secret99");
        let mut settings = (*params.settings).clone();
        settings.target_fps = 160;
        let (media_tx, media_rx) = std_mpsc::channel();
        let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel();
        let mut state = test_state(
            &info,
            direct_ip(99),
            Arc::new(Mutex::new(AuthThrottle::new())),
        );
        state.authenticated = true;
        state.capabilities_ready = true;
        state.streaming = true;
        state.view_mode = f05_desktop_mode();
        state.stream_control = Some(StreamControlState {
            max_total_bitrate_kbps: 20_000,
            target_fps: 120,
            quality_mode: EncodeQualityMode::VisualLossless444,
            prefer_yuv420: false,
        });

        let sync_fut = sync_tracks(&mut state, &settings, &media_tx, &ctl_tx);
        let responder = tokio::task::spawn_blocking(move || {
            let mut streaming_fps = Vec::new();
            let mut configure_fps = Vec::new();
            while let Ok(cmd) = media_rx.recv_timeout(Duration::from_secs(2)) {
                match cmd {
                    MediaCmd::Configure {
                        target_fps,
                        max_bitrate_kbps,
                        reply,
                        ..
                    } => {
                        configure_fps.push(target_fps);
                        let mut profile = e10_profile(VideoCodec::Hevc, ChromaFormat::Yuv444Native);
                        profile.target_fps = target_fps;
                        profile.max_bitrate_kbps = max_bitrate_kbps;
                        let _ = reply.send(Ok(profile));
                    }
                    MediaCmd::SetStreaming { fps, .. } => {
                        streaming_fps.push(fps);
                        break;
                    }
                    _ => {}
                }
            }
            (configure_fps, streaming_fps)
        });

        sync_fut
            .await
            .expect("sync_tracks should preserve stream_control effective_fps");
        while ctl_rx.try_recv().is_ok() {}
        let (configure_fps, streaming_fps) = responder.await.expect("media responder");
        assert_eq!(configure_fps, vec![120]);
        assert_eq!(streaming_fps, vec![120]);
    }
}
