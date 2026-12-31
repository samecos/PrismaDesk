//! Connecting side: opens a remote-control session to another machine through `client-core`,
//! demultiplexing all simultaneously active monitor tracks (`0..N`) into dedicated hardware/FFmpeg
//! decoders, capturing incoming audio packets into a bounded non-blocking queue, and collecting
//! clipboard events according to the operator's asymmetric `ClipboardPolicy`.
//!
//! Entry points: the UI builds a `ConnectRequest` and calls `connect`, which advertises codec
//! capabilities (`capabilities`), opens the session via `ClientSession::connect_direct_lan` or
//! `ClientSession::connect_via_cluster`, waits up to 10 seconds for the session to report
//! `Connected` (after the `Authenticate` / `AuthResult` exchange), then configures audio and the
//! initial display selection.
//!
//! Video frames arrive through `SessionCallbacks` into the `MultiTrackSink`, which spawns one
//! decoder per `track_id`; cursor updates go to the `RemoteCursorSlot` on the fast-path channel.
//! Received clipboard payloads are only queued for explicit pulls, and keyframe recovery for a
//! damaged track is requested through `VideoFeedback`. The controller role is the default, so
//! `client-core` drops disallowed reverse control messages and filters clipboard traffic by the
//! configured `ClipboardPolicy` before these callbacks see it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use prismadesk_client_core::{
    AssembledVideoFrame, ClientCodecCapabilitiesSpec, ClientSession, ConnectOptions,
    DirectLanConnectOptions, SeamlessStateStore, SessionCallbacks, SessionConnectionState, UiEvent,
};
use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    AudioCodec, AudioPacket, ChromaFormat, ClientMonitorSpec, ClipboardPayload, ControlMessage,
    CursorFastUpdate, CursorPixelFormat, CursorShapePayload, DisplayDescriptor,
    DisplayMappingReport, DisplayMappingStatus, DisplayTopology, ServerClusterConfig,
    SessionViewMode, VideoCodec, VirtualDisplayCommand,
};

pub(crate) mod bandwidth;
pub(crate) mod connection_recovery;
#[path = "host/session/media_flow.rs"]
pub(crate) mod media_flow;
pub(crate) mod track_metrics;

use crate::config::AppConfig;
use crate::decode::{
    DecodeGate, Decoder, FrameSlot, KeyframeCallback, decode_capabilities_for_host,
};
use crate::display_profile::DisplayProfile;
use crate::local_displays::{LocalDisplay, enumerate_local_displays};
use crate::satellite_win::LocalMonitorRect;
use crate::ui::display_switch::DisplaySubscription;

/// How long to wait for the host to answer `Authenticate` before giving up.
const AUTH_WAIT: Duration = Duration::from_secs(10);
/// Monotonic request identifier for `ReconcileClientDisplays`; callers use `0` to signal that no
/// per-display report was requested (the legacy command path).
static NEXT_DISPLAY_MAPPING_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Both protocol generations must receive the same complete set of requested modes.
fn display_command(request_id: u64, displays: Vec<ClientMonitorSpec>) -> VirtualDisplayCommand {
    if request_id != 0 {
        VirtualDisplayCommand::ReconcileClientDisplays {
            request_id,
            displays,
            restore_on_disconnect: true,
        }
    } else {
        // Older hosts cannot decode the new variant. Preserve every monitor's mode, but use the
        // legacy command and acknowledge that it has no per-display result report or layout fields.
        let specs = displays
            .into_iter()
            .map(|display| prismadesk_proto::ClientDisplaySpec {
                display_index: display.display_index,
                width: display.width,
                height: display.height,
                refresh_hz: display.refresh_hz,
                dpi_scale_percent: display.dpi_scale_percent,
            })
            .collect();
        VirtualDisplayCommand::MatchClientDisplays {
            specs,
            restore_on_disconnect: true,
        }
    }
}

/// Bounded capacity of the incoming `AudioPacket` queue (non-blocking `try_send`).
///
/// Overflow packets are dropped and counted in `ViewerSession::audio_packets_dropped`.
pub const AUDIO_QUEUE_CAPACITY: usize = 256;
/// Maximum queued remote clipboard payloads retained for inspection / explicit pull.
///
/// The oldest payload is discarded once the inbox is full.
const CLIPBOARD_QUEUE_CAPACITY: usize = 64;
/// Per-track encoded video bounds; reliable input and control never pass through this queue.
const VIEWER_VIDEO_QUEUE_LIMITS: media_flow::QueueLimits = media_flow::QueueLimits {
    max_frames: 4,
    max_bytes: 64 * 1024 * 1024,
    max_age: Duration::from_millis(100),
};
const QUEUE_RECOVERY_COOLDOWN: Duration = Duration::from_secs(1);

/// One encoded frame (including optional Dual-NV12 chroma substream) delivered to a per-track decoder.
#[derive(Debug, Clone)]
pub struct EncodedChunk {
    /// Remote display track this frame belongs to.
    pub track_id: u16,
    /// Host-assigned frame sequence number for the track.
    pub frame_id: u32,
    /// Primary encoded bitstream.
    pub bitstream: Bytes,
    /// Auxiliary chroma substream (`substream_id` 1) paired with `bitstream` for Dual-NV12 4:4:4.
    pub aux_chroma_bitstream: Option<Bytes>,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Whether the host marked this frame as a keyframe.
    pub is_keyframe: bool,
    /// Whether the host marked this frame as an intra-refresh frame.
    pub is_intra_refresh: bool,
    /// Video codec of `bitstream`.
    pub codec: VideoCodec,
    /// Chroma layout of the frame.
    pub chroma: ChromaFormat,
}

/// Live per-track metadata maintained by [`MultiTrackSink`] for HUD badges and multi-screen wall layout.
#[derive(Debug, Clone)]
pub struct TrackMetadata {
    /// Remote display track identifier.
    pub track_id: u16,
    /// Monotonically increasing local generation for this track id.
    pub generation: u64,
    /// Whether a configuration event has formally bound this decoder slot and its generation.
    pub bound: bool,
    /// Most recent frame width in pixels.
    pub width: u32,
    /// Most recent frame height in pixels.
    pub height: u32,
    /// Codec of the most recent frame.
    pub codec: VideoCodec,
    /// Chroma layout of the most recent frame.
    pub chroma: ChromaFormat,
    /// Arrival rate in frames per second over the trailing one-second window.
    pub fps: f32,
    /// Most recent host frame sequence number.
    pub frame_id: u32,
    /// Host `capture_pts_us` of the most recent frame, or `0` when unknown.
    pub capture_pts_us: u64,
    /// Total chunks routed to this track since the sink created it.
    pub frames_routed: u64,
    /// Number of routed chunks that carried a non-empty auxiliary chroma substream.
    pub aux_chroma_frames: u64,
}

/// Non-blocking encoded-frame sender owned by one track.
pub struct TrackFrameSender {
    inner: TrackFrameSenderInner,
}

enum TrackFrameSenderInner {
    Bounded(media_flow::SyncVideoSender<EncodedChunk>),
    #[cfg(test)]
    Unbounded(std_mpsc::Sender<EncodedChunk>),
}

impl TrackFrameSender {
    fn push(&self, chunk: EncodedChunk, now: Instant) -> bool {
        match &self.inner {
            TrackFrameSenderInner::Bounded(tx) => {
                let bytes = chunk.bitstream.len()
                    + chunk.aux_chroma_bitstream.as_ref().map_or(0, Bytes::len);
                let is_keyframe = chunk.is_keyframe;
                tx.push(chunk, bytes, is_keyframe, now)
            }
            #[cfg(test)]
            TrackFrameSenderInner::Unbounded(tx) => tx.send(chunk).is_ok(),
        }
    }

    #[cfg(test)]
    pub(crate) fn unbounded(tx: std_mpsc::Sender<EncodedChunk>) -> Self {
        Self {
            inner: TrackFrameSenderInner::Unbounded(tx),
        }
    }
}

/// Hands frames to the decoder by rendezvous, retaining unsent frames in the bounded policy queue.
#[cfg(test)]
pub(crate) fn bounded_decoder_queue() -> (TrackFrameSender, std_mpsc::Receiver<EncodedChunk>) {
    let (tx, consumer) = media_flow::sync_video_queue(VIEWER_VIDEO_QUEUE_LIMITS);
    let (decode_tx, decode_rx) = std_mpsc::sync_channel::<EncodedChunk>(0);
    std::thread::Builder::new()
        .name("prisma-video-queue".into())
        .spawn(move || {
            loop {
                if let Some((id, chunk)) = consumer.front(Instant::now()) {
                    match decode_tx.try_send(chunk) {
                        Ok(()) => {
                            consumer.acknowledge(id, Instant::now());
                        }
                        Err(std_mpsc::TrySendError::Full(_)) => {
                            consumer.wait_for_work(Duration::from_millis(2));
                        }
                        Err(std_mpsc::TrySendError::Disconnected(_)) => break,
                    }
                } else if !consumer.wait_for_work(Duration::from_millis(2)) {
                    break;
                }
            }
        })
        .expect("spawn bounded video queue pump");
    (
        TrackFrameSender {
            inner: TrackFrameSenderInner::Bounded(tx),
        },
        decode_rx,
    )
}

/// Hands frames directly to the decoder through the bounded policy queue without a rendezvous pump thread.
pub(crate) fn direct_bounded_decoder_queue() -> (TrackFrameSender, crate::decode::ChunkReceiver) {
    let (tx, consumer) = media_flow::sync_video_queue(VIEWER_VIDEO_QUEUE_LIMITS);
    (
        TrackFrameSender {
            inner: TrackFrameSenderInner::Bounded(tx),
        },
        crate::decode::ChunkReceiver::Bounded(consumer),
    )
}

/// Spawns a per-track consumer returning `(Sender<EncodedChunk>, Arc<FrameSlot>, Option<Decoder>)`.
///
/// The sender receives every chunk routed to the track, the frame slot holds the decoded output
/// for the UI, and the optional `Decoder` handle is stored by the sink for the lifetime of the
/// track.
pub type TrackDecoderSpawner =
    Arc<dyn Fn(u16) -> (TrackFrameSender, Arc<FrameSlot>, Option<Decoder>) + Send + Sync>;

/// Per-track routing state owned by [`MultiTrackSink`].
struct TrackSink {
    /// Channel to the track's decoder or test worker.
    tx: TrackFrameSender,
    /// Latest decoded frame slot shared with the UI renderer.
    slot: Arc<FrameSlot>,
    /// Decoder handle kept alive while the track exists; `None` with custom test spawners.
    _decoder: Option<Decoder>,
    /// Live metadata recomputed on each routed chunk.
    meta: TrackMetadata,
    /// Decoder generation awaiting the one-time satellite replay of its preserved pending
    /// frame; set atomically by the first compatible `allow_track` takeover and consumed by
    /// the UI under the `tracks` lock.
    takeover_generation: Option<u64>,
    /// Arrival timestamps within the trailing one-second FPS window.
    recent_arrivals: VecDeque<Instant>,
    /// Independent receive, decode, upload and paint-submit accounting.
    metrics: track_metrics::TrackMetrics,
    /// Last local queue-overflow recovery request, rate-limited independently per track.
    last_queue_recovery: Option<Instant>,
}

impl TrackSink {
    /// Returns whether this slot still belongs to `generation`.
    fn matches_generation(&self, generation: u64) -> bool {
        self.meta.generation == generation
    }
}

/// Concurrent multi-track video sink: automatically spawns and feeds a dedicated `Decoder` +
/// `FrameSlot` + `TrackMetadata` for **every** incoming `track_id` (`0..N` monitors simultaneously).
///
/// Lock order is `removed_tracks` before `tracks` (see `push_chunk` and `remove_track`), so a
/// frame racing with track removal cannot recreate a decoder for a closed track.
pub struct MultiTrackSink {
    /// Active tracks keyed by `track_id`; the ordered map keeps `track_ids()` sorted.
    tracks: Mutex<BTreeMap<u16, TrackSink>>,
    /// Tombstones for removed tracks that reject late frames until `allow_track` clears them.
    removed_tracks: Mutex<BTreeSet<u16>>,
    /// Local generations survive decoder removal so a reused numeric track id is distinguishable.
    generations: Mutex<BTreeMap<u16, u64>>,
    /// Locally observed `VideoTrackConfigured` ids whose next decoder slot is formally bound.
    configured_tracks: Mutex<BTreeSet<u16>>,
    /// Factory that creates a per-track consumer, slot, and decoder on first frame.
    spawner: TrackDecoderSpawner,
    /// Session keyframe/RFI recovery callback, attached after the session connects.
    keyframe_cb: Arc<Mutex<Option<KeyframeCallback>>>,
    /// Session-local gate that sees the original shard tag before decoder creation.
    decode_gate: Mutex<DecodeGate>,
    /// Connection-owned snapshot copied into each decoder thread at creation.
    decoder_capabilities: Arc<Mutex<Option<ClientCodecCapabilitiesSpec>>>,
}

impl MultiTrackSink {
    /// Creates a production multi-track sink that spawns a dedicated hardware/FFmpeg [`Decoder`]
    /// for every active remote display track.
    pub fn new(ffmpeg: Option<PathBuf>, repaint: Option<Arc<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        let keyframe_cb: Arc<Mutex<Option<KeyframeCallback>>> = Arc::new(Mutex::new(None));
        let kf_shared = Arc::clone(&keyframe_cb);
        let decoder_capabilities = Arc::new(Mutex::new(None));
        let thread_capabilities = Arc::clone(&decoder_capabilities);
        let spawner: TrackDecoderSpawner = Arc::new(move |_track_id| {
            let (tx, rx) = direct_bounded_decoder_queue();
            let repaint_box: Option<Box<dyn Fn() + Send + Sync>> = repaint.as_ref().map(|cb| {
                let cb = Arc::clone(cb);
                Box::new(move || cb()) as Box<dyn Fn() + Send + Sync>
            });
            let kf_slot = Arc::clone(&kf_shared);
            let kf_proxy: KeyframeCallback = Arc::new(move |tid, damaged_fid| {
                if let Some(cb) = kf_slot.lock().clone() {
                    cb(tid, damaged_fid);
                }
            });
            let decoder = Decoder::spawn_with_recovery_and_capabilities(
                rx,
                ffmpeg.clone(),
                repaint_box,
                Some(kf_proxy),
                *thread_capabilities.lock(),
            );
            let slot = Arc::clone(decoder.slot());
            (tx, slot, Some(decoder))
        });

        Arc::new(Self {
            tracks: Mutex::new(BTreeMap::new()),
            removed_tracks: Mutex::new(BTreeSet::new()),
            generations: Mutex::new(BTreeMap::new()),
            configured_tracks: Mutex::new(BTreeSet::new()),
            spawner,
            keyframe_cb,
            decode_gate: Mutex::new(DecodeGate::permissive()),
            decoder_capabilities,
        })
    }

    /// Creates a multi-track sink backed by a custom per-track spawner (used in deterministic unit tests).
    #[cfg(test)]
    pub fn with_spawner(spawner: TrackDecoderSpawner) -> Arc<Self> {
        Arc::new(Self {
            tracks: Mutex::new(BTreeMap::new()),
            removed_tracks: Mutex::new(BTreeSet::new()),
            generations: Mutex::new(BTreeMap::new()),
            configured_tracks: Mutex::new(BTreeSet::new()),
            spawner,
            keyframe_cb: Arc::new(Mutex::new(None)),
            decode_gate: Mutex::new(DecodeGate::permissive()),
            decoder_capabilities: Arc::new(Mutex::new(None)),
        })
    }

    /// Clears the advertised snapshot and restores the permissive pre-authentication gate.
    ///
    /// Decoder threads created before the final host view is known inherit `None`, so their local
    /// gates cannot be stricter than the final view installed by `set_decode_capabilities`.
    pub fn clear_decode_capabilities(&self) {
        *self.decoder_capabilities.lock() = None;
        *self.decode_gate.lock() = DecodeGate::permissive();
    }

    /// Installs this connection's advertised decode formats before its first frame is routed.
    pub fn set_decode_capabilities(&self, spec: ClientCodecCapabilitiesSpec) {
        *self.decoder_capabilities.lock() = Some(spec);
        self.decode_gate.lock().set_declared(spec);
    }

    /// Attaches the session's keyframe/RFI recovery callback once `ClientSession` is established.
    pub fn set_keyframe_callback(&self, cb: KeyframeCallback) {
        *self.keyframe_cb.lock() = Some(cb);
    }

    /// Demultiplexes an [`AssembledVideoFrame`] from `client-core` into its track's dedicated decoder.
    ///
    /// Uses the host `capture_pts_us` as the sync timestamp; zero remains unknown rather than
    /// substituting a local wall-clock estimate from a different clock domain.
    pub fn push_assembled_frame(&self, frame: &AssembledVideoFrame) {
        let pts_us = frame.capture_pts_us;
        let chunk = EncodedChunk {
            track_id: frame.track_id,
            frame_id: frame.frame_id,
            bitstream: frame.primary_bitstream.clone(),
            aux_chroma_bitstream: frame.aux_chroma_bitstream.clone(),
            width: frame.width,
            height: frame.height,
            is_keyframe: frame.is_keyframe,
            is_intra_refresh: frame.is_intra_refresh,
            codec: frame.codec,
            chroma: frame.chroma,
        };
        let accepted = {
            let mut gate = self.decode_gate.lock();
            match frame.aux_format_tag {
                Some(aux_tag) => {
                    gate.accepts_dual_with_format_tags(&chunk, frame.format_tag, aux_tag)
                }
                None => gate.accepts_with_format_tag(&chunk, frame.format_tag),
            }
        };
        if !accepted {
            return;
        }
        self.push_chunk(chunk, pts_us);
    }

    /// Routes an [`EncodedChunk`] to `chunk.track_id`'s dedicated decoder channel without blocking other tracks.
    ///
    /// Creates the track's decoder on first sight. Arrival timestamps are trimmed to a trailing
    /// one-second window to compute `TrackMetadata::fps`, and a non-zero `capture_pts_us` is
    /// recorded as the PTS hint on the track's `FrameSlot`. A send to a closed decoder is ignored.
    pub fn push_chunk(&self, chunk: EncodedChunk, capture_pts_us: u64) {
        let now = Instant::now();
        let track_id = chunk.track_id;
        let frame_id = chunk.frame_id;
        let has_aux = chunk
            .aux_chroma_bitstream
            .as_ref()
            .is_some_and(|b| !b.is_empty());
        let request_keyframe = {
            // Hold the tombstone lock before the map lock (the same order as remove_track) so a
            // late frame cannot recreate a decoder while its removal is being committed.
            let removed = self.removed_tracks.lock();
            if removed.contains(&track_id) {
                return;
            }
            let mut generations = self.generations.lock();
            let configured = self.configured_tracks.lock();
            let is_configured = configured.contains(&track_id);
            let mut guard = self.tracks.lock();
            let sink = guard.entry(track_id).or_insert_with(|| {
                // Media can arrive before its configuration event for a preconfigured slot.
                // Reserve a nonzero generation for that prebound slot so the UI never sees
                // generation 0, and so the first compatible takeover can reuse this decoder
                // and advance its generation instead of rebuilding it.
                let entry = generations.entry(track_id).or_insert(0);
                let generation = if is_configured {
                    if *entry == 0 {
                        *entry = 1;
                    }
                    *entry
                } else {
                    *entry = entry.saturating_add(1).max(1);
                    *entry
                };
                let (tx, slot, decoder) = (self.spawner)(track_id);
                TrackSink {
                    tx,
                    slot,
                    _decoder: decoder,
                    meta: TrackMetadata {
                        track_id,
                        generation,
                        bound: is_configured,
                        width: chunk.width,
                        height: chunk.height,
                        codec: chunk.codec,
                        chroma: chunk.chroma,
                        fps: 0.0,
                        frame_id,
                        capture_pts_us,
                        frames_routed: 0,
                        aux_chroma_frames: 0,
                    },
                    takeover_generation: None,
                    recent_arrivals: VecDeque::with_capacity(256),
                    metrics: track_metrics::TrackMetrics::default(),
                    last_queue_recovery: None,
                }
            });

            sink.metrics.note_received(now);
            sink.recent_arrivals.push_back(now);
            let cutoff = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
            while sink.recent_arrivals.front().is_some_and(|&t| t < cutoff) {
                sink.recent_arrivals.pop_front();
            }

            sink.meta.track_id = track_id;
            sink.meta.frame_id = frame_id;
            sink.meta.width = chunk.width;
            sink.meta.height = chunk.height;
            sink.meta.codec = chunk.codec;
            sink.meta.chroma = chunk.chroma;
            sink.meta.fps = sink.recent_arrivals.len() as f32;
            sink.meta.capture_pts_us = capture_pts_us;
            sink.meta.frames_routed += 1;
            if has_aux {
                sink.meta.aux_chroma_frames += 1;
            }
            if capture_pts_us > 0 {
                sink.slot
                    .record_pts_hint(track_id, frame_id, capture_pts_us);
            }

            let accepted = sink.tx.push(chunk, now);
            let request = !accepted
                && sink.last_queue_recovery.is_none_or(|last| {
                    now.saturating_duration_since(last) >= QUEUE_RECOVERY_COOLDOWN
                });
            if request {
                sink.last_queue_recovery = Some(now);
            }
            request
        };
        if request_keyframe && let Some(cb) = self.keyframe_cb.lock().clone() {
            cb(track_id, frame_id);
        }
    }

    /// Ordered list of all active `track_id`s that have received frames.
    pub fn track_ids(&self) -> Vec<u16> {
        self.tracks.lock().keys().copied().collect()
    }

    /// Snapshot of `(track_id, TrackMetadata, Arc<FrameSlot>)` for every active track.
    pub fn track_snapshots(&self) -> Vec<(u16, TrackMetadata, Arc<FrameSlot>)> {
        let now = Instant::now();
        let mut tracks = self.tracks.lock();
        tracks
            .iter_mut()
            .map(|(&tid, sink)| {
                sink.meta.fps = sink.metrics.snapshot(now).received.fps;
                (tid, sink.meta.clone(), Arc::clone(&sink.slot))
            })
            .collect()
    }

    /// Returns a snapshot of one track's metadata, or `None` if the track has no frames yet.
    #[cfg(test)]
    pub fn track_metadata(&self, track_id: u16) -> Option<TrackMetadata> {
        let now = Instant::now();
        self.tracks.lock().get_mut(&track_id).map(|sink| {
            sink.meta.fps = sink.metrics.snapshot(now).received.fps;
            sink.meta.clone()
        })
    }

    /// Samples all four stages independently; a quiet track's trailing rates expire to zero.
    pub fn track_metrics(&self, track_id: u16) -> Option<track_metrics::TrackMetricsSnapshot> {
        let now = Instant::now();
        self.tracks
            .lock()
            .get_mut(&track_id)
            .map(|sink| sink.metrics.snapshot(now))
    }

    /// Records the decoder's cumulative publish counter without inferring decode from arrival.
    ///
    /// The commit is rejected when the live slot no longer belongs to `expected_generation`,
    /// verified under the same `tracks` lock that guards the metric write.
    pub fn observe_decoded(&self, track_id: u16, total: u64, expected_generation: u64) -> bool {
        let mut tracks = self.tracks.lock();
        let Some(sink) = tracks.get_mut(&track_id) else {
            return false;
        };
        if !sink.matches_generation(expected_generation) {
            return false;
        }
        sink.metrics.observe_decoded(total, Instant::now());
        true
    }

    /// Records a completed texture upload for one track.
    ///
    /// Returns `false` without committing when the slot generation no longer equals
    /// `expected_generation`.
    pub fn note_uploaded(&self, track_id: u16, expected_generation: u64) -> bool {
        let mut tracks = self.tracks.lock();
        let Some(sink) = tracks.get_mut(&track_id) else {
            return false;
        };
        if !sink.matches_generation(expected_generation) {
            return false;
        }
        sink.metrics.note_uploaded(Instant::now());
        true
    }

    /// Records a new frame's first paint submission, returning false for an old-texture
    /// repaint or when the slot generation no longer equals `expected_generation`.
    pub fn note_submitted(&self, track_id: u16, expected_generation: u64) -> bool {
        let mut tracks = self.tracks.lock();
        let Some(sink) = tracks.get_mut(&track_id) else {
            return false;
        };
        if !sink.matches_generation(expected_generation) {
            return false;
        }
        sink.metrics.note_submitted(Instant::now())
    }

    /// Returns the decoded-frame slot for one active track (used by tests).
    #[cfg(test)]
    pub fn slot_for(&self, track_id: u16) -> Option<Arc<FrameSlot>> {
        self.tracks
            .lock()
            .get(&track_id)
            .map(|s| Arc::clone(&s.slot))
    }

    /// Starts a newly configured generation for `track_id`.
    ///
    /// Only the first compatible takeover of a prebound slot (`reset_decoder == false` on a
    /// slot that received media before configuration) keeps the decoder, slot and pending
    /// frame, marks the slot as formally bound, advances its generation and atomically
    /// registers a one-time takeover replay marker carrying that generation. An incompatible
    /// `Restarted` configuration (`reset_decoder == true`) or a later configuration for an
    /// already bound or absent slot discards the decoder, slot and pending frame so the next
    /// frame builds a decoder under the new bound generation and the session's fresh keyframe
    /// recovery supplies the first frame.
    pub fn allow_track(&self, track_id: u16, reset_decoder: bool) {
        let mut removed = self.removed_tracks.lock();
        let mut generations = self.generations.lock();
        let mut configured = self.configured_tracks.lock();
        let entry = generations.entry(track_id).or_insert(0);
        *entry = entry.saturating_add(1).max(1);
        let generation = *entry;
        configured.insert(track_id);
        let mut tracks = self.tracks.lock();
        if !reset_decoder
            && let Some(sink) = tracks.get_mut(&track_id)
            && !sink.meta.bound
        {
            // First compatible takeover: keep the decoder, slot and pending frame, bind the
            // generation, and register the takeover replay marker in the same locked section.
            sink.meta.bound = true;
            sink.meta.generation = generation;
            sink.takeover_generation = Some(generation);
        } else {
            // Incompatible restart or later configuration: drop the slot, decoder and any
            // pending frame instead of replaying pre-restart geometry under the new generation.
            tracks.remove(&track_id);
        }
        removed.remove(&track_id);
    }

    /// Consumes the one-time takeover replay marker for `expected_generation`.
    ///
    /// Returns `true` only when the live slot still belongs to `expected_generation` and its
    /// preserved pending frame has not yet been replayed to a satellite window.
    pub fn take_takeover_replay(&self, track_id: u16, expected_generation: u64) -> bool {
        let mut tracks = self.tracks.lock();
        let Some(sink) = tracks.get_mut(&track_id) else {
            return false;
        };
        if !sink.matches_generation(expected_generation)
            || sink.takeover_generation != Some(expected_generation)
        {
            return false;
        }
        sink.takeover_generation = None;
        true
    }

    /// Returns the active generation for a track, or `None` after it was removed.
    pub fn track_generation(&self, track_id: u16) -> Option<u64> {
        self.tracks
            .lock()
            .get(&track_id)
            .map(|sink| sink.meta.generation)
    }

    /// Removes a closed track, stops its decoder thread, and rejects all late frames.
    pub fn remove_track(&self, track_id: u16) {
        self.removed_tracks.lock().insert(track_id);
        let mut generations = self.generations.lock();
        let entry = generations.entry(track_id).or_insert(0);
        *entry = entry.saturating_add(1).max(1);
        self.configured_tracks.lock().remove(&track_id);
        self.tracks.lock().remove(&track_id);
    }

    /// Tears down one track's decoder so the next arriving frame spawns a fresh one, without
    /// affecting any other track or the underlying session.
    ///
    /// Used to recover a single display whose decoder reported an error (for example after a
    /// rotation or hot-plug) instead of disconnecting the whole session. When a decoder handle
    /// was removed, the session keyframe callback is invoked to request an IDR for the track.
    pub fn reset_track(&self, track_id: u16) -> bool {
        let removed = {
            // Clear any tombstone so the next frame may recreate the decoder, keeping the
            // documented lock order (`removed_tracks` before `tracks`).
            let mut removed_tracks = self.removed_tracks.lock();
            removed_tracks.remove(&track_id);
            let mut generations = self.generations.lock();
            let entry = generations.entry(track_id).or_insert(0);
            *entry = entry.saturating_add(1).max(1);
            let mut tracks = self.tracks.lock();
            tracks.remove(&track_id)
        };
        let had_track = removed.is_some();
        drop(removed);
        if had_track {
            if let Some(cb) = self.keyframe_cb.lock().clone() {
                cb(track_id, 0);
            }
        }
        had_track
    }
}

/// Decoded RGBA8888 cursor bitmap cached by `shape_hash`.
#[derive(Debug, Clone)]
pub struct DecodedCursorShape {
    /// Cursor bitmap width in pixels.
    pub width: u16,
    /// Cursor bitmap height in pixels (half the reported height for monochrome cursors).
    pub height: u16,
    /// Hotspot x coordinate relative to the bitmap origin.
    pub hotspot_x: u16,
    /// Hotspot y coordinate relative to the bitmap origin.
    pub hotspot_y: u16,
    /// Packed RGBA8888 pixels, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// Latest fast-path remote cursor position and shape.
#[derive(Debug, Clone, Default)]
pub struct RemoteCursorSnapshot {
    /// Whether at least one cursor update has been received.
    pub has_updates: bool,
    /// Target surface identifier supplied by the host.
    pub surface_id: u64,
    /// Cursor x position in surface coordinates.
    pub x: i32,
    /// Cursor y position in surface coordinates.
    pub y: i32,
    /// Whether the cursor is currently visible.
    pub visible: bool,
    /// Host-provided shape hash identifying the current bitmap.
    pub shape_hash: u64,
    /// Decoded bitmap for `shape_hash`, when known.
    pub shape: Option<Arc<DecodedCursorShape>>,
}

/// Thread-safe cursor state updated on the 0ms `CursorFastPath` channel.
pub struct RemoteCursorSlot {
    /// Locked snapshot and shape cache.
    state: Mutex<CursorInner>,
    /// When `true`, pure pointer-motion updates do not trigger UI repaints because the local OS
    /// hardware cursor (`CustomCursorImage` / `NSCursor`) already tracks pointer motion at 0 ms.
    hardware_cursor_active: AtomicBool,
    /// Optional UI callback invoked after each update, outside the lock.
    repaint: Option<Box<dyn Fn() + Send + Sync>>,
}

/// Locked cursor state: latest snapshot plus decoded shapes keyed by `shape_hash`.
#[derive(Default)]
struct CursorInner {
    /// Latest cursor state reported by the host.
    snapshot: RemoteCursorSnapshot,
    /// Decoded cursor bitmaps kept in sender-matching FIFO order.
    cache: crate::ui::cursor_cache::CursorShapeFifo<Arc<DecodedCursorShape>>,
}

impl RemoteCursorSlot {
    /// Creates a cursor slot with an optional repaint callback invoked after each update.
    pub fn new(repaint: Option<Box<dyn Fn() + Send + Sync>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CursorInner::default()),
            hardware_cursor_active: AtomicBool::new(false),
            repaint,
        })
    }

    /// Enables or disables repaint suppression for pure position updates when an OS-native
    /// hardware cursor is actively tracking the remote pointer.
    pub fn set_hardware_cursor_active(&self, active: bool) {
        self.hardware_cursor_active.store(active, Ordering::Relaxed);
    }

    /// Applies a fast-path cursor update, decoding and caching the shape bitmap when present.
    ///
    /// Decoded shapes are stored in a 64-entry FIFO cache matching the host sender's eviction
    /// policy: a new hash evicts only the oldest entry instead of clearing the table. When an
    /// update carries no decodable payload, the shape for `shape_hash` is always resolved
    /// through the cache (falling back to the previous snapshot only when the hash is unchanged)
    /// so a lost first shape packet leaves `snapshot.shape` empty until a refresh arrives rather
    /// than depending on stale snapshot state. Pure position updates skip `repaint` while
    /// `hardware_cursor_active` is set so high-frequency echo packets never stall VSync.
    pub fn update(&self, pkt: &CursorFastUpdate) {
        let mut inner = self.state.lock();
        let pure_position_only = inner.snapshot.has_updates
            && inner.snapshot.visible == pkt.visible
            && inner.snapshot.surface_id == pkt.surface_id
            && inner.snapshot.shape_hash == pkt.shape_hash
            && pkt.shape.is_none();
        if let Some(payload) = &pkt.shape
            && let Some(decoded) = decode_cursor_shape(payload)
        {
            let arc = Arc::new(decoded);
            inner.cache.insert(pkt.shape_hash, Arc::clone(&arc));
            inner.snapshot.shape = Some(arc);
        } else {
            let cached = inner.cache.get(pkt.shape_hash).cloned();
            let retained = if inner.snapshot.shape_hash == pkt.shape_hash {
                inner.snapshot.shape.clone()
            } else {
                None
            };
            inner.snapshot.shape = cached.or(retained);
        }
        inner.snapshot.has_updates = true;
        inner.snapshot.surface_id = pkt.surface_id;
        inner.snapshot.x = pkt.x;
        inner.snapshot.y = pkt.y;
        inner.snapshot.visible = pkt.visible;
        inner.snapshot.shape_hash = pkt.shape_hash;
        drop(inner);

        if !(pure_position_only && self.hardware_cursor_active.load(Ordering::Relaxed))
            && let Some(repaint) = &self.repaint
        {
            repaint();
        }
    }

    /// Returns a cloned snapshot of the latest cursor state.
    pub fn snapshot(&self) -> RemoteCursorSnapshot {
        self.state.lock().snapshot.clone()
    }
}

/// Converts DXGI / Win32 cursor shapes (`Rgba8`, `MonochromeAndXor`, `MaskedColor`) into crisp RGBA8.
///
/// Returns `None` for zero-sized or truncated payloads. `MaskedColor` treats alpha 0 as an
/// opaque RGB pixel and alpha != 0 as a screen-XOR pixel; `MonochromeAndXor` accepts both the
/// DXGI layout (`height == 2 * real_height`) and the Win32 `GetIconInfo` fallback layout
/// (`height == real_height` with `2 * real_height` rows).
fn decode_cursor_shape(payload: &CursorShapePayload) -> Option<DecodedCursorShape> {
    let w = payload.width as usize;
    if w == 0 || payload.height == 0 {
        return None;
    }
    match payload.format {
        CursorPixelFormat::Rgba8 => {
            let h = payload.height as usize;
            let needed = w.checked_mul(h)?.checked_mul(4)?;
            if payload.pixels.len() < needed {
                return None;
            }
            Some(DecodedCursorShape {
                width: payload.width,
                height: payload.height,
                hotspot_x: payload.hotspot_x,
                hotspot_y: payload.hotspot_y,
                rgba: payload.pixels[..needed].to_vec(),
            })
        }
        CursorPixelFormat::MaskedColor => {
            let h = payload.height as usize;
            let needed = w.checked_mul(h)?.checked_mul(4)?;
            if payload.pixels.len() < needed {
                return None;
            }
            let mut rgba = payload.pixels[..needed].to_vec();
            for px in rgba.chunks_exact_mut(4) {
                if px[3] == 0 {
                    // Alpha == 0 in DXGI MaskedColor means direct opaque RGB pixel.
                    px[3] = 255;
                } else {
                    // Alpha != 0 means screen-XOR pixel: render high-contrast inverted outline/fill.
                    let lum = (u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) / 3;
                    if lum > 127 {
                        px[0] = 255;
                        px[1] = 255;
                        px[2] = 255;
                        px[3] = 230;
                    } else {
                        px[3] = 0;
                    }
                }
            }
            Some(DecodedCursorShape {
                width: payload.width,
                height: payload.height,
                hotspot_x: payload.hotspot_x,
                hotspot_y: payload.hotspot_y,
                rgba,
            })
        }
        CursorPixelFormat::MonochromeAndXor => {
            // DXGI reports `height == 2 * real_height` (AND rows stacked above XOR rows), whereas
            // Win32 `GetIconInfo` fallback reports `height == real_height` with `2 * real_height` rows.
            let raw_h = payload.height as usize;
            let pitch = ((w + 31) / 32) * 4;
            let real_h = if payload.pixels.len() >= pitch.saturating_mul(raw_h).saturating_mul(2) {
                raw_h
            } else if raw_h >= 2 && raw_h % 2 == 0 {
                raw_h / 2
            } else {
                return None;
            };
            let plane_bytes = pitch.checked_mul(real_h)?;
            if payload.pixels.len() < plane_bytes.checked_mul(2)? {
                return None;
            }
            let (and_plane, xor_plane) = payload.pixels.split_at(plane_bytes);
            let mut rgba = vec![0u8; w * real_h * 4];
            for y in 0..real_h {
                for x in 0..w {
                    let byte_idx = y * pitch + (x / 8);
                    let bit = 7 - (x % 8);
                    let and_bit = (and_plane[byte_idx] >> bit) & 1;
                    let xor_bit = (xor_plane[byte_idx] >> bit) & 1;
                    let out = &mut rgba[(y * w + x) * 4..][..4];
                    match (and_bit, xor_bit) {
                        (0, 0) => out.copy_from_slice(&[0, 0, 0, 255]), // opaque black
                        (0, 1) => out.copy_from_slice(&[255, 255, 255, 255]), // opaque white
                        (1, 1) => out.copy_from_slice(&[255, 255, 255, 220]), // XOR I-beam highlight
                        _ => out.copy_from_slice(&[0, 0, 0, 0]),              // transparent
                    }
                }
            }
            Some(DecodedCursorShape {
                width: payload.width,
                height: real_h as u16,
                hotspot_x: payload.hotspot_x,
                hotspot_y: payload.hotspot_y.min(real_h.saturating_sub(1) as u16),
                rgba,
            })
        }
    }
}

/// Path used to reach a peer.
#[derive(Debug, Clone)]
pub enum Route {
    /// Direct UDP to the peer's LAN listener; needs no server.
    Lan {
        /// Host LAN listener socket address.
        addr: SocketAddr,
        /// Device id presented to the host during the LAN handshake.
        host_device_id: String,
        /// Host's X25519 public key discovered via LAN beacon for true ECDH E2EE.
        host_pubkey_x25519: Option<[u8; 32]>,
    },
    /// Through a signaling server, by device id.
    Cluster {
        /// Signaling, STUN, and relay configuration for the cluster.
        cluster: ServerClusterConfig,
        /// Device id of the target host registered with signaling.
        device_id: String,
    },
}

/// Resolves a command-line target: "lan:IP:PORT" dials a peer's LAN listener directly,
/// anything else is a device id reached through the configured signaling server.
///
/// LAN targets use the placeholder device id `lan-host` and no pre-known host key.
///
/// # Errors
/// Returns an error message when the target is not a `lan:` address and no signaling server is
/// configured.
pub fn route_for(cfg: &AppConfig, target: &str) -> Result<Route, String> {
    if let Some(addr) = target
        .strip_prefix("lan:")
        .and_then(|s| s.parse::<SocketAddr>().ok())
    {
        return Ok(Route::Lan {
            addr,
            host_device_id: "lan-host".into(),
            host_pubkey_x25519: None,
        });
    }
    let cluster = cfg
        .server
        .to_cluster()
        .ok_or_else(|| "按设备号连接需要先配置信令服务器（或用 lan:IP:端口 直连）".to_string())?;
    Ok(Route::Cluster {
        cluster,
        device_id: target.to_string(),
    })
}

impl Route {
    /// Discovered and saved peers share their device ID. A raw LAN address has no known ID.
    pub fn display_profile_key(&self) -> String {
        match self {
            Route::Lan {
                host_device_id,
                addr,
                ..
            } if host_device_id == "lan-host" => {
                format!("lan:{addr}")
            }
            Route::Lan { host_device_id, .. } => host_device_id.clone(),
            Route::Cluster { device_id, .. } => device_id.clone(),
        }
    }

    /// Returns a short human-readable route label (Chinese) for display in the UI.
    ///
    /// LAN routes show the peer address; cluster routes show the signaling endpoint and device id.
    pub fn describe(&self) -> String {
        match self {
            Route::Lan { addr, .. } => format!("局域网直连 {addr}"),
            Route::Cluster { cluster, device_id } => {
                format!("信令服务器 {} · {device_id}", cluster.signaling_endpoint)
            }
        }
    }
}

/// Parameters for opening a viewer session, assembled by the UI before calling [`connect`].
#[derive(Debug, Clone)]
pub struct ConnectRequest {
    /// Transport route: direct LAN or signaling cluster.
    pub route: Route,
    /// Access password sent in the `Authenticate` exchange.
    pub password: String,
    /// Name shown in the window title / cockpit tab while connected.
    pub label: String,
    /// Optional TOFU-pinned 32-byte X25519 host public key for cluster connections.
    ///
    /// When `Some`, [`connect`] passes it as `ConnectOptions::expected_host_pubkey` so a
    /// signaling-supplied key mismatch fails with `HostKeyMismatch` before any cipher,
    /// transport, or authentication traffic. `None` trusts the first-use key; callers then
    /// record [`ClientSession::host_pubkey_x25519`] for subsequent connections. Direct-LAN
    /// routes keep verifying the beacon key through `Route::Lan::host_pubkey_x25519`.
    pub pinned_host_pubkey: Option<[u8; 32]>,
    /// Explicitly advertised LAN beacon platform, if any (never inferred from device/GPU names).
    pub known_lan_platform: Option<prismadesk_proto::HostPlatform>,
}

/// Parses an explicit OS identifier advertised by a LAN discovery beacon.
pub fn parse_beacon_platform(raw: &str) -> Option<prismadesk_proto::HostPlatform> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "windows" | "win" | "win10" | "win11" => Some(prismadesk_proto::HostPlatform::Windows),
        "macos" | "mac" | "darwin" | "osx" => Some(prismadesk_proto::HostPlatform::MacOs),
        "linux" => Some(prismadesk_proto::HostPlatform::Linux),
        _ => None,
    }
}

impl ConnectRequest {
    /// Retains a first-use negotiated key so every later retry verifies the same cluster host.
    fn pin_first_use_host_key(&mut self, host_pubkey: Option<[u8; 32]>) {
        if matches!(&self.route, Route::Cluster { .. }) && self.pinned_host_pubkey.is_none() {
            self.pinned_host_pubkey = host_pubkey;
        }
    }
}

/// Sinks supplied when establishing a [`ViewerSession`].
pub struct ViewerSinks {
    /// Concurrent multi-track decoder map (decodes all remote screens `0..N` simultaneously).
    pub tracks: Arc<MultiTrackSink>,
    /// Connection state changes and errors for the UI.
    pub events: Arc<Mutex<Vec<UiEvent>>>,
    /// Optional 0ms fast-path cursor sink.
    pub cursor: Option<Arc<RemoteCursorSlot>>,
    /// Optional direct audio sink invoked on the media receive thread (bypasses UI polling).
    pub audio_sink: Option<Arc<dyn Fn(AudioPacket) + Send + Sync>>,
}

/// Connected viewer session bundling the underlying [`ClientSession`], simultaneous multi-track
/// video decoders, fast-path cursor, bounded non-blocking audio queue, and clipboard inbox.
pub struct ViewerSession {
    /// Underlying client-core session handling transport, encryption, and the control channel.
    pub session: Arc<ClientSession>,
    /// Multi-track video sink feeding one decoder per active remote display.
    pub tracks: Arc<MultiTrackSink>,
    /// Fast-path cursor state slot.
    pub cursor: Arc<RemoteCursorSlot>,
    /// Bounded UI event log (capped at 256 entries by [`build_callbacks`]).
    pub events: Arc<Mutex<Vec<UiEvent>>>,
    /// Received clipboard payloads retained for explicit pulls
    /// (capped at `CLIPBOARD_QUEUE_CAPACITY`).
    pub clipboard_inbox: Arc<Mutex<VecDeque<ClipboardPayload>>>,
    /// Pending `PasteCompleted` receipts drained by the UI thread in arrival order.
    pub paste_results_inbox: Arc<Mutex<VecDeque<(u64, prismadesk_proto::PasteTextStatus)>>>,
    /// Explicit platform from the LAN beacon used to open this session, if any.
    pub known_lan_platform: Option<prismadesk_proto::HostPlatform>,
    /// Receiving end of the bounded audio packet channel.
    pub audio_rx: Mutex<std_mpsc::Receiver<AudioPacket>>,
    /// Total audio packets delivered by the session callbacks.
    pub audio_packets_received: Arc<AtomicU64>,
    /// Audio packets dropped because the bounded channel was full.
    pub audio_packets_dropped: Arc<AtomicU64>,
    /// `capture_pts_us` of the most recently delivered audio packet.
    #[allow(dead_code)]
    pub audio_last_pts_us: Arc<AtomicU64>,
    /// Persistent phase, failure and bounded retry policy for this viewer.
    pub recovery: connection_recovery::RecoveryState,
    /// Last route and credentials retained solely for explicit or policy-approved reconnects.
    retry_request: ConnectRequest,
    /// Independent remote/local display state generations and mapping report validity.
    display_state: Mutex<DisplayStateTracker>,
    /// Actual display set currently subscribed on the host session.
    display_subscription: Mutex<DisplaySubscription>,
    /// Closed-loop WAN / Tailscale bandwidth cap & ABR controller.
    bandwidth: Mutex<bandwidth::WanAbrController>,
}

impl ViewerSession {
    /// Evaluates current route & config and pushes a `StreamControl` update (or legacy capability
    /// fallback) when forced or when the desired budget changes meaningfully.
    pub(crate) fn refresh_bandwidth_control(
        &self,
        cfg: &AppConfig,
        audio_enabled: bool,
        force: bool,
    ) {
        let stats = self.session.stats();
        let maybe_spec = self.bandwidth.lock().evaluate(
            cfg,
            &self.retry_request.route,
            &stats,
            audio_enabled,
            Instant::now(),
            force,
        );
        if let Some(spec) = maybe_spec {
            let _ = self.session.apply_stream_control(spec);
        }
    }

    /// Periodic 1 Hz hook driving route-promotion detection and RTT/loss ABR backoff/recovery.
    pub(crate) fn poll_bandwidth_control(
        &self,
        cfg: &AppConfig,
        audio_enabled: bool,
        now: Instant,
    ) {
        let stats = self.session.stats();
        if stats.state != SessionConnectionState::Connected {
            return;
        }
        let maybe_spec = self.bandwidth.lock().evaluate(
            cfg,
            &self.retry_request.route,
            &stats,
            audio_enabled,
            now,
            false,
        );
        if let Some(spec) = maybe_spec {
            let _ = self.session.apply_stream_control(spec);
        }
    }

    /// Returns the latest bandwidth budget snapshot for display in the live connection popover.
    pub(crate) fn bandwidth_status(
        &self,
        cfg: &AppConfig,
        audio_enabled: bool,
    ) -> bandwidth::BandwidthStatusSnapshot {
        self.bandwidth.lock().status_snapshot(cfg, audio_enabled)
    }
}

/// Returns the applied display IDs from a reconciliation report in client layout order.
///
/// Failed entries, entries without an applied display, and seamless sandbox displays are
/// skipped; duplicate display IDs are collapsed to their first occurrence.
pub fn display_ids_from_mapping_report(report: &DisplayMappingReport) -> Vec<u32> {
    let mut seen = std::collections::BTreeSet::new();
    report
        .entries
        .iter()
        .filter(|entry| entry.status != DisplayMappingStatus::Failed)
        .filter_map(|entry| entry.applied.as_ref())
        .filter(|display| !display.is_seamless_sandbox)
        .map(|display| display.display_id)
        .filter(|display_id| seen.insert(*display_id))
        .collect()
}

/// Result of observing remote display topology and local monitor state for one poll iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DisplayStateDelta {
    /// Remote display topology changed since the previous observation.
    pub remote_changed: bool,
    /// Local monitor identity or geometry changed since the previous observation.
    pub local_changed: bool,
    /// A new mapping report receipt was bound to the current display state.
    pub mapping_receipt_changed: bool,
}

/// Generations and fingerprints a mapping report receipt was received under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MappingReportBinding {
    /// Report request id bound to this state snapshot.
    request_id: u64,
    /// Remote display topology generation at binding time.
    remote_generation: u64,
    /// Local monitor topology generation at binding time.
    local_generation: u64,
    /// Fingerprint of the remote display topology at binding time.
    remote_fingerprint: Option<u64>,
    /// Fingerprint of the local monitor layout at binding time.
    local_fingerprint: Option<u64>,
}

/// Maintains independent remote/local display generations and the validity of the latest
/// display-mapping report receipt.
#[derive(Debug, Default)]
struct DisplayStateTracker {
    /// Monotonic generation of the observed remote display topology.
    remote_generation: u64,
    /// Monotonic generation of the observed local monitor layout.
    local_generation: u64,
    /// Fingerprint of the last observed remote display topology.
    remote_fingerprint: Option<u64>,
    /// Fingerprint of the last observed local monitor layout.
    local_fingerprint: Option<u64>,
    /// Request id of the most recent mapping report receipt already observed.
    last_report_request_id: Option<u64>,
    /// Display state snapshot the most recent mapping report receipt is valid for.
    bound_report: Option<MappingReportBinding>,
    /// The host sees the requested resolution, but satellite windows need the original rectangles.
    pending_layout: Option<(u64, Vec<LocalDisplay>)>,
    bound_layout: Vec<LocalDisplay>,
    /// Last accepted satellite placement report kept alive across remote-only primary/layout swaps
    /// (cleared immediately on local changes or when any mapped display ID disappears).
    retained_satellite_report: Option<DisplayMappingReport>,
    /// Accepted display IDs kept alive across remote-only primary/layout swaps when the host's
    /// non-sandbox display ID set is unchanged.
    retained_mapped_ids: Option<Vec<u32>>,
    /// Remote non-sandbox display ID set observed on the previous `observe` call.
    last_remote_non_sandbox_ids: Option<BTreeSet<u32>>,
}

impl DisplayStateTracker {
    /// Observes the current remote topology, local monitors and cached mapping report.
    ///
    /// The first observed remote/local snapshot establishes a baseline generation without
    /// reporting a change. Later identity or geometry changes bump their own generation and
    /// clear the mapping report binding; a mapping report with a new request id is then bound
    /// to the current generations and fingerprints.
    fn observe(
        &mut self,
        topology: Option<&DisplayTopology>,
        local_monitors: &[LocalMonitorRect],
        report: Option<&DisplayMappingReport>,
    ) -> DisplayStateDelta {
        let next_remote = topology.map(remote_topology_fingerprint);
        let next_local = local_monitors_fingerprint(local_monitors);
        let remote_ids: Option<BTreeSet<u32>> = topology.map(|topo| {
            topo.displays
                .iter()
                .filter(|d| !d.is_seamless_sandbox)
                .map(|d| d.display_id)
                .collect()
        });
        let remote_changed = update_display_fingerprint(
            &mut self.remote_fingerprint,
            &mut self.remote_generation,
            next_remote,
        );
        let local_changed = update_display_fingerprint(
            &mut self.local_fingerprint,
            &mut self.local_generation,
            next_local,
        );
        if remote_changed || local_changed {
            self.bound_report = None;
        }
        if local_changed {
            self.retained_satellite_report = None;
            self.retained_mapped_ids = None;
        } else if remote_changed {
            let ids_unchanged = remote_ids.is_some()
                && self.last_remote_non_sandbox_ids.is_some()
                && remote_ids == self.last_remote_non_sandbox_ids;
            let mapped_still_present = match (&self.retained_mapped_ids, &remote_ids) {
                (Some(mapped), Some(present)) if !mapped.is_empty() => {
                    mapped.iter().all(|id| present.contains(id))
                }
                _ => false,
            };
            if !ids_unchanged || !mapped_still_present {
                self.retained_satellite_report = None;
                self.retained_mapped_ids = None;
            }
        }
        self.last_remote_non_sandbox_ids = remote_ids;
        let mut mapping_receipt_changed = false;
        if let Some(report) = report
            && self.last_report_request_id != Some(report.request_id)
            && self
                .pending_layout
                .as_ref()
                .is_none_or(|(id, _)| *id == report.request_id)
        {
            self.bound_layout = self
                .pending_layout
                .take()
                .map(|(_, layout)| layout)
                .unwrap_or_default();
            self.last_report_request_id = Some(report.request_id);
            self.bound_report = Some(MappingReportBinding {
                request_id: report.request_id,
                remote_generation: self.remote_generation,
                local_generation: self.local_generation,
                remote_fingerprint: self.remote_fingerprint,
                local_fingerprint: self.local_fingerprint,
            });
            let mapped_ids = display_ids_from_mapping_report(report);
            if mapped_ids.is_empty() {
                self.retained_satellite_report = None;
                self.retained_mapped_ids = None;
            } else {
                self.retained_mapped_ids = Some(mapped_ids);
                self.retained_satellite_report = self.for_satellites(report.clone());
            }
            mapping_receipt_changed = true;
        }
        DisplayStateDelta {
            remote_changed,
            local_changed,
            mapping_receipt_changed,
        }
    }

    /// Returns whether the mapping report with `request_id` still matches the current state.
    fn report_is_valid(&self, request_id: u64) -> bool {
        self.bound_report.is_some_and(|binding| {
            binding.request_id == request_id
                && binding.remote_generation == self.remote_generation
                && binding.local_generation == self.local_generation
                && binding.remote_fingerprint == self.remote_fingerprint
                && binding.local_fingerprint == self.local_fingerprint
        })
    }

    /// Adjust a private copy for window placement. Preserve the original report for the UI.
    fn for_satellites(&self, mut report: DisplayMappingReport) -> Option<DisplayMappingReport> {
        if !self.report_is_valid(report.request_id) {
            return None;
        }
        for entry in &mut report.entries {
            if let Some(local) = self.bound_layout.get(entry.display_index as usize) {
                let rect = &mut entry.requested;
                rect.desktop_x = local.desktop_x;
                rect.desktop_y = local.desktop_y;
                rect.width = local.width;
                rect.height = local.height;
            }
        }
        Some(report)
    }

    /// Returns the retained mapped IDs only when the live remote non-sandbox display ID set is
    /// unchanged and still contains every mapped display.
    fn retained_mapped_ids_for(&self, topology: &DisplayTopology) -> Option<Vec<u32>> {
        let mapped = self.retained_mapped_ids.as_ref()?;
        if mapped.is_empty() {
            return None;
        }
        let present: BTreeSet<u32> = topology
            .displays
            .iter()
            .filter(|d| !d.is_seamless_sandbox)
            .map(|d| d.display_id)
            .collect();
        let ids_unchanged = self
            .last_remote_non_sandbox_ids
            .as_ref()
            .is_some_and(|last| last == &present);
        if ids_unchanged && mapped.iter().all(|id| present.contains(id)) {
            Some(mapped.clone())
        } else {
            None
        }
    }
}

/// Updates a display fingerprint/generation pair and reports whether an established state changed.
///
/// The first fingerprint establishes a baseline generation without reporting a change; a state
/// that disappears or reappears after a baseline exists counts as a change.
fn update_display_fingerprint(
    fingerprint: &mut Option<u64>,
    generation: &mut u64,
    next: Option<u64>,
) -> bool {
    match (*fingerprint, next) {
        (None, None) => false,
        (None, Some(next)) => {
            *fingerprint = Some(next);
            if *generation == 0 {
                *generation = 1;
                false
            } else {
                *generation += 1;
                true
            }
        }
        (Some(current), Some(next)) if current == next => false,
        (Some(_), Some(next)) => {
            *fingerprint = Some(next);
            *generation += 1;
            true
        }
        (Some(_), None) => {
            *fingerprint = None;
            *generation += 1;
            true
        }
    }
}

/// Mixes bytes into an FNV-1a 64-bit hash accumulator.
fn fingerprint_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

/// Fingerprints the remote display topology geometry and capabilities.
fn remote_topology_fingerprint(topology: &DisplayTopology) -> u64 {
    let mut displays: Vec<&DisplayDescriptor> = topology.displays.iter().collect();
    displays.sort_by_key(|display| display.display_id);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    fingerprint_bytes(&mut hash, &(displays.len() as u64).to_le_bytes());
    for display in displays {
        fingerprint_bytes(&mut hash, &display.display_id.to_le_bytes());
        fingerprint_bytes(
            &mut hash,
            &[
                u8::from(display.is_primary),
                u8::from(display.is_virtual_idd),
                u8::from(display.is_seamless_sandbox),
            ],
        );
        fingerprint_bytes(&mut hash, &display.desktop_x.to_le_bytes());
        fingerprint_bytes(&mut hash, &display.desktop_y.to_le_bytes());
        fingerprint_bytes(&mut hash, &display.width.to_le_bytes());
        fingerprint_bytes(&mut hash, &display.height.to_le_bytes());
        fingerprint_bytes(&mut hash, &display.refresh_hz.to_le_bytes());
        fingerprint_bytes(&mut hash, &display.dpi_scale_percent.to_le_bytes());
        fingerprint_bytes(&mut hash, &[u8::from(display.hdr_enabled)]);
    }
    hash
}

/// Fingerprints local monitor identities, rectangles, work areas and primary flags.
fn local_monitors_fingerprint(monitors: &[LocalMonitorRect]) -> Option<u64> {
    if monitors.is_empty() {
        return None;
    }
    let mut monitors = monitors.to_vec();
    monitors.sort_by_key(|monitor| (monitor.left, monitor.top, monitor.device_id));
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    fingerprint_bytes(&mut hash, &(monitors.len() as u64).to_le_bytes());
    for monitor in monitors {
        fingerprint_bytes(&mut hash, &monitor.device_id.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.left.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.top.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.right.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.bottom.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.work_left.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.work_top.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.work_right.to_le_bytes());
        fingerprint_bytes(&mut hash, &monitor.work_bottom.to_le_bytes());
        fingerprint_bytes(&mut hash, &[u8::from(monitor.is_primary)]);
    }
    Some(hash)
}

impl ViewerSession {
    pub fn display_profile_key(&self) -> String {
        self.retry_request.route.display_profile_key()
    }

    /// Return the exact local snapshot submitted, so an open editor follows hotplug changes.
    /// A zero request ID indicates a legacy host without receipts.
    pub fn reconcile_local_displays(
        &self,
        profile: &DisplayProfile,
    ) -> Result<(u64, Vec<LocalDisplay>), String> {
        let local = enumerate_local_displays()?;
        let id = if self.session.supports_display_reconciliation() {
            NEXT_DISPLAY_MAPPING_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        } else {
            0
        };
        self.session
            .send_virtual_display(display_command(id, profile.specs(&local)))
            .map_err(|err| err.to_string())?;
        if id != 0 {
            self.display_state.lock().pending_layout = Some((id, local.clone()));
        }
        Ok((id, local))
    }

    pub fn satellite_mapping_report(&self) -> Option<DisplayMappingReport> {
        let tracker = self.display_state.lock();
        if let Some(report) = self.session.display_mapping_report()
            && let Some(projected) = tracker.for_satellites(report)
        {
            return Some(projected);
        }
        tracker.retained_satellite_report.clone()
    }

    /// Match receipts to the outputs visible in the editor, even after a change in numbering.
    pub fn projection_report(&self, screens: &[LocalDisplay]) -> Option<DisplayMappingReport> {
        let report = self.active_display_mapping_report()?;
        let tracker = self.display_state.lock();
        (tracker.bound_layout == screens).then_some(report)
    }

    /// Clones the last route for a reconnect; a successful retry creates a fresh session.
    pub fn retry_request(&self) -> ConnectRequest {
        self.retry_request.clone()
    }

    /// Drops queued media so a failed session cannot replay old input-adjacent clipboard data.
    pub fn clear_pending_media(&self) {
        self.clipboard_inbox.lock().clear();
        self.paste_results_inbox.lock().clear();
        while self.audio_rx.lock().try_recv().is_ok() {}
    }

    /// Drains all newly received remote clipboard payloads queued from `UiEvent::ClipboardReceived`.
    pub fn drain_clipboard(&self) -> Vec<ClipboardPayload> {
        let mut guard = self.clipboard_inbox.lock();
        guard.drain(..).collect()
    }

    /// Drains all newly received `PasteCompleted` receipts in arrival order.
    pub fn drain_paste_results(&self) -> Vec<(u64, prismadesk_proto::PasteTextStatus)> {
        let mut guard = self.paste_results_inbox.lock();
        guard.drain(..).collect()
    }

    /// Returns the explicitly declared host platform from `AuthResult`, falling back only to an
    /// explicit LAN beacon platform field. Never infers a platform from device names or GPU strings.
    pub fn effective_host_platform(&self) -> Option<prismadesk_proto::HostPlatform> {
        self.session
            .declared_host_platform()
            .or(self.known_lan_platform)
    }

    /// Drains buffered `AudioPacket`s from the bounded 256-packet receiver without blocking.
    pub fn drain_audio_packets(&self) -> Vec<AudioPacket> {
        let rx = self.audio_rx.lock();
        let mut out = Vec::new();
        while let Ok(pkt) = rx.try_recv() {
            out.push(pkt);
        }
        out
    }

    /// Returns the newest mapping report only while it still matches the observed display state.
    ///
    /// A report receipt stays valid until either the remote display topology or the local
    /// monitor layout changes after it was bound; stale reports are ignored so a mapped display
    /// subset can never survive a hotplug or monitor move.
    pub fn active_display_mapping_report(&self) -> Option<DisplayMappingReport> {
        let report = self.session.display_mapping_report()?;
        let tracker = self.display_state.lock();
        tracker.report_is_valid(report.request_id).then_some(report)
    }

    /// Observes the current remote topology and local monitors for one poll iteration.
    ///
    /// Returns which independent state changed and binds any new mapping report receipt to the
    /// current remote/local generations and fingerprints.
    pub fn observe_display_state(
        &self,
        topology: Option<&DisplayTopology>,
        local_monitors: &[LocalMonitorRect],
    ) -> DisplayStateDelta {
        let report = self.session.display_mapping_report();
        let mut tracker = self.display_state.lock();
        tracker.observe(topology, local_monitors, report.as_ref())
    }

    /// Returns the display set currently subscribed on the host session.
    pub fn display_subscription(&self) -> DisplaySubscription {
        self.display_subscription.lock().clone()
    }

    /// Sends an explicit full-desktop display subscription and records it as the active set.
    ///
    /// The recorded subscription is updated only after the host command was queued
    /// successfully, so a failed send never makes callers believe the new set is active.
    pub fn set_display_subscription(&self, display_ids: Vec<u32>) -> Result<(), String> {
        self.session
            .switch_view_mode(SessionViewMode::FullDesktop {
                active_display_ids: display_ids.clone(),
            })
            .map_err(|err| err.to_string())?;
        *self.display_subscription.lock() = DisplaySubscription::from_active_ids(display_ids);
        Ok(())
    }

    /// Returns the displays accepted by a still-valid topology reconciliation, in client layout
    /// order. `Some(vec![])` is meaningful: the host answered, but none of the requested screens
    /// could map.
    pub fn mapped_display_ids(&self) -> Option<Vec<u32>> {
        let report = self.active_display_mapping_report()?;
        Some(display_ids_from_mapping_report(&report))
    }

    /// Uses a valid reconciled session subset when present (or the retained subset across
    /// remote-only primary/layout swaps with the same display ID set); otherwise exposes every
    /// non-sandbox display.
    pub fn preferred_display_ids(&self, topology: &DisplayTopology) -> Vec<u32> {
        self.mapped_display_ids()
            .or_else(|| self.display_state.lock().retained_mapped_ids_for(topology))
            .unwrap_or_else(|| all_non_sandbox_display_ids(topology))
    }

    /// Requests the active display set without re-adding physical screens excluded by reconciliation.
    ///
    /// Returns `None` when the session has no topology yet; otherwise returns the preferred
    /// display IDs, sending `SwitchViewMode` only when the list is non-empty.
    pub fn request_all_displays(&self) -> Option<Vec<u32>> {
        let topo = self.session.topology()?;
        let ids = self.preferred_display_ids(&topo);
        if !ids.is_empty() {
            let _ = self.set_display_subscription(ids.clone());
        }
        Some(ids)
    }
}

/// Returns all non-sandbox display IDs ordered spatially by `(desktop_y, desktop_x, display_id)`.
pub fn all_non_sandbox_display_ids(topology: &DisplayTopology) -> Vec<u32> {
    let mut displays: Vec<_> = topology
        .displays
        .iter()
        .filter(|d| !d.is_seamless_sandbox)
        .collect();
    displays.sort_by_key(|d| (d.desktop_y, d.desktop_x, d.display_id));
    displays.into_iter().map(|d| d.display_id).collect()
}

/// Builds a per-track decoder keyframe-recovery callback wired to `session` (without closing
/// any concurrently active display tracks!).
///
/// Holds only a `Weak` reference so the callback does not keep the session alive. On decode
/// damage it sends `InvalidateReferenceFrame` (with `last_good_frame_id` 0) followed by
/// `RequestKeyframe` for the affected track, ignoring send errors.
pub fn keyframe_requester(session: &Arc<ClientSession>) -> KeyframeCallback {
    let weak = Arc::downgrade(session);
    Arc::new(move |track_id, damaged_frame_id| {
        let Some(sess) = weak.upgrade() else {
            return;
        };
        let _ = sess.request_keyframe_recovery(track_id, damaged_frame_id);
    })
}

#[cfg(not(target_os = "macos"))]
mod codec_capabilities;

/// Advertises the client's true hardware and shader decoding capabilities (`15..=360` Hz).
///
/// `max_fps` is clamped to `15..=360`. On macOS, HEVC 4:4:4 uses VideoToolbox when available or
/// FFmpeg otherwise, AV1 4:4:4 requires VideoToolbox hardware support, and
/// `PRISMADESK_FORCE_DUAL_NV12=1` disables the 4:4:4 hardware codecs in favor of Dual-NV12.
/// Elsewhere, 4:4:4 support requires Windows with FFmpeg and is disabled when D3D11 Dual-NV12 is
/// available unless `PRISMADESK_FORCE_FFMPEG_444=1` forces the software path. HDR10 is not
/// advertised on any platform. `supports_420` carries explicit 4:2:0 bits only when they differ
/// from the legacy inference: a codec is declared only when its probe confirmed support, and an
/// unknown HEVC or AV1 probe is never declared. With no confirmed support at all, an unknown
/// H.264 probe keeps the legacy optimistic advertisement. See `viewer::codec_capabilities`.
pub fn capabilities(max_fps: u16, has_ffmpeg: bool) -> ClientCodecCapabilitiesSpec {
    #[cfg(target_os = "macos")]
    {
        let force_dual = std::env::var("PRISMADESK_FORCE_DUAL_NV12")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let hevc_444 =
            !force_dual && (crate::decode::videotoolbox::supports_hevc_444_hw() || has_ffmpeg);
        let av1_444 = !force_dual && crate::decode::videotoolbox::supports_av1_444_hw();
        let dual_nv12 = crate::decode::videotoolbox::supports_metal_dual_nv12();
        let caps = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: hevc_444,
            supports_av1_444_hw: av1_444,
            supports_dual_nv12_shader: dual_nv12,
            supports_hdr10: false,
            max_refresh_hz: max_fps.clamp(15, 360),
            // VideoToolbox (or FFmpeg) decodes H.264 4:2:0 on macOS.
            supports_420: None,
        };
        caps
    }
    #[cfg(not(target_os = "macos"))]
    {
        let force_ffmpeg_444 = std::env::var("PRISMADESK_FORCE_FFMPEG_444")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let hw_dual_nv12 = crate::decode::supports_d3d11_dual_nv12();
        let decoder_420 = crate::decode::probe_420_decoders();
        codec_capabilities::non_macos(
            max_fps,
            has_ffmpeg,
            hw_dual_nv12,
            force_ffmpeg_444,
            decoder_420,
        )
    }
}

/// Opens a session, waits until the host accepts authentication, wires per-track keyframe recovery,
/// configures audio, and activates simultaneous multi-screen streaming when `multi_screen_all_at_once` is set.
///
/// The request's route selects `ClientSession::connect_direct_lan` or `connect_via_cluster`;
/// cluster routes enforce `ConnectRequest::pinned_host_pubkey` as the TOFU expected host key
/// before the handshake, while direct-LAN routes keep using `Route::Lan::host_pubkey_x25519`.
/// Both start with an empty full-desktop view mode because the active display set is chosen after
/// the topology is known. The function polls the session state every 50ms for up to 10 seconds
/// until it is `Connected`; `Failed`/`Disconnected` or a timeout disconnects and returns a
/// user-facing error. On success it attaches the keyframe requester, applies
/// `cfg.clipboard_policy`, sends an initial 48kHz stereo lossless PCM `AudioConfig`, and then
/// selects the primary display (when `multi_screen_all_at_once` is off), reconciles local displays
/// (when the device's effective profile enables automatic matching), or requests all displays.
///
/// # Errors
/// Returns a user-facing message when the session cannot be established, authentication is
/// rejected, the wait times out, or local display enumeration fails while
/// automatic display matching is enabled.
pub async fn connect(
    cfg: &AppConfig,
    identity: &DeviceIdentity,
    request: ConnectRequest,
    sinks: ViewerSinks,
) -> Result<ViewerSession, String> {
    connect_with_recovery(cfg, identity, request, sinks, None).await
}

/// Like [`connect`], but carries a previous failed attempt's recovery state (including its
/// automatic-retry budget) into this attempt. Authentication success keeps the budget; it only
/// resets after a valid first frame stays stable (see `RecoveryState::tick`).
pub(crate) async fn connect_with_recovery(
    cfg: &AppConfig,
    identity: &DeviceIdentity,
    request: ConnectRequest,
    sinks: ViewerSinks,
    carried_recovery: Option<connection_recovery::RecoveryState>,
) -> Result<ViewerSession, String> {
    let mut retry_request = request.clone();
    let capabilities = capabilities(
        cfg.max_fps,
        crate::decode::find_ffmpeg(&cfg.ffmpeg).is_some(),
    );
    // Threads may start before the auth poll; their inherited gates must stay permissive.
    sinks.tracks.clear_decode_capabilities();
    let view_mode = SessionViewMode::FullDesktop {
        active_display_ids: Vec::new(),
    };
    let seamless = Arc::new(SeamlessStateStore::new());
    let cursor = sinks
        .cursor
        .clone()
        .unwrap_or_else(|| RemoteCursorSlot::new(None));
    let tracks = Arc::clone(&sinks.tracks);
    let events = Arc::clone(&sinks.events);
    let clipboard_inbox = Arc::new(Mutex::new(VecDeque::with_capacity(16)));
    let paste_results_inbox = Arc::new(Mutex::new(VecDeque::with_capacity(16)));
    let (audio_tx, audio_rx) = std_mpsc::sync_channel::<AudioPacket>(AUDIO_QUEUE_CAPACITY);
    let audio_packets_received = Arc::new(AtomicU64::new(0));
    let audio_packets_dropped = Arc::new(AtomicU64::new(0));
    let audio_last_pts_us = Arc::new(AtomicU64::new(0));

    let mut callbacks = build_callbacks_with_audio_sink(
        Arc::clone(&tracks),
        Arc::clone(&events),
        Some(Arc::clone(&cursor)),
        Arc::clone(&clipboard_inbox),
        Arc::clone(&paste_results_inbox),
        audio_tx,
        Arc::clone(&audio_packets_received),
        Arc::clone(&audio_packets_dropped),
        Arc::clone(&audio_last_pts_us),
        sinks.audio_sink.clone(),
    );
    // Remember the session's own failure detail so a handshake-stage host failure (for example
    // encoder initialization) is reported as a host failure instead of a rejected password.
    let last_failure_detail: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    if let Some(on_ui_event) = callbacks.on_ui_event.take() {
        let failure_sink = Arc::clone(&last_failure_detail);
        callbacks.on_ui_event = Some(Arc::new(move |event: UiEvent| {
            if let UiEvent::ConnectionStateChanged {
                state: SessionConnectionState::Failed,
                detail,
            } = &event
            {
                *failure_sink.lock() = Some(detail.clone());
            }
            on_ui_event(event);
        }));
    }

    let session = match request.route {
        Route::Lan {
            addr,
            host_device_id,
            host_pubkey_x25519,
        } => {
            ClientSession::connect_direct_lan(
                identity,
                &cfg.viewer_device_id(),
                DirectLanConnectOptions {
                    host_addr: addr,
                    host_device_id,
                    host_pubkey_x25519,
                    // Non-zero session id for this connection attempt (the low bit is forced set).
                    session_id: rand::random::<u64>() | 1,
                    password: request.password,
                    view_mode,
                    capabilities,
                },
                seamless,
                callbacks,
            )
            .await
        }
        Route::Cluster { cluster, device_id } => {
            ClientSession::connect_via_cluster(
                &cluster,
                identity,
                &cfg.viewer_device_id(),
                &cfg.device_name,
                ConnectOptions {
                    target_device_id: device_id,
                    password: request.password,
                    view_mode,
                    capabilities,
                    prefer_relay_standby: true,
                    // TOFU: verify the signaling-supplied host key against the persisted pin
                    // before deriving a cipher, installing a transport, or sending `Authenticate`.
                    expected_host_pubkey: request.pinned_host_pubkey,
                },
                seamless,
                callbacks,
            )
            .await
        }
    }
    .map_err(|err| describe_error(&err.to_string()))?;

    // Poll until client-core reports the session as connected; `Failed`/`Disconnected` means the
    // host rejected authentication or ended the session.
    let deadline = Instant::now() + AUTH_WAIT;
    loop {
        // One snapshot per poll so `state` and `last_failure_detail` come from the same stats
        // write; the callback copy above is only a fallback.
        let snapshot = session.stats();
        match snapshot.state {
            SessionConnectionState::Connected => {
                tracks.set_decode_capabilities(decode_capabilities_for_host(
                    capabilities,
                    Some(&snapshot.host_gpu_name),
                ));
                break;
            }
            SessionConnectionState::Failed | SessionConnectionState::Disconnected => {
                session.disconnect();
                let detail = snapshot
                    .last_failure_detail
                    .or_else(|| last_failure_detail.lock().take())
                    .unwrap_or_default();
                return Err(describe_handshake_failure(&detail).into());
            }
            _ if Instant::now() >= deadline => {
                session.disconnect();
                return Err(
                    "连接失败：对方没有响应（请确认对方已开启「受控主机模式」且地址、端口可达）"
                        .into(),
                );
            }
            _ => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }

    // Do not let a later recovery silently repeat first-use trust after this connection succeeded.
    retry_request.pin_first_use_host_key(session.host_pubkey_x25519());

    tracks.set_keyframe_callback(keyframe_requester(&session));
    session.set_clipboard_policy(cfg.clipboard_policy);

    // Apply initial low-latency 48kHz stereo PCM audio configuration from operator preferences.
    let _ = session.send_control(ControlMessage::AudioConfig {
        enabled: cfg.audio_enabled,
        codec: AudioCodec::PcmI16Lossless,
        sample_rate_hz: 48_000,
        channels: 2,
    });

    let now = Instant::now();
    let recovery = match carried_recovery {
        Some(mut recovery) => {
            recovery.authenticating(now);
            recovery.authenticated(now);
            recovery
        }
        None => {
            let mut recovery =
                connection_recovery::RecoveryState::new(retry_request.route.describe(), now);
            recovery.authenticating(now);
            recovery.authenticated(now);
            recovery
        }
    };
    let known_lan_platform = retry_request.known_lan_platform;
    let viewer_session = ViewerSession {
        session,
        tracks,
        cursor,
        events,
        clipboard_inbox,
        paste_results_inbox,
        known_lan_platform,
        audio_rx: Mutex::new(audio_rx),
        audio_packets_received,
        audio_packets_dropped,
        audio_last_pts_us,
        recovery,
        retry_request,
        display_state: Mutex::new(DisplayStateTracker::default()),
        display_subscription: Mutex::new(DisplaySubscription::All),
        bandwidth: Mutex::new(bandwidth::WanAbrController::default()),
    };

    // Push the initial WAN/Tailscale bandwidth & FPS budget before subscribing displays so the
    // very first keyframe burst already respects the controller's upload limit.
    viewer_session.refresh_bandwidth_control(cfg, cfg.audio_enabled, true);

    if !cfg.multi_screen_all_at_once {
        let primary = viewer_session
            .session
            .topology()
            .and_then(|topology| crate::ui::display_switch::initial_single_display(&topology));
        if let Some(display_id) = primary {
            let _ = viewer_session.set_display_subscription(vec![display_id]);
        }
    }

    // Submit topology before any legacy all-output request. Once reconciliation is enabled the
    // host owns the selected subset; a following SwitchViewMode(all) would otherwise undo it.
    let profile = cfg.display_profile(&viewer_session.display_profile_key());
    if profile.auto_match {
        if let Err(err) = viewer_session.reconcile_local_displays(&profile) {
            viewer_session.session.disconnect();
            return Err(format!("无法枚举并提交本机真实显示器拓扑：{err}"));
        }
    } else if cfg.multi_screen_all_at_once {
        let _ = viewer_session.request_all_displays();
    }

    Ok(viewer_session)
}

/// Builds the [`SessionCallbacks`] that wire a `ClientSession` to the viewer's sinks.
///
/// Video frames go to `tracks`; cursor updates to `cursor` when present; audio packets are pushed
/// into the bounded `audio_tx` channel with drops counted in `audio_packets_dropped`; UI events
/// are appended to `events` (capped at 256 entries, dropping the oldest). Clipboard events are
/// also copied into `clipboard_inbox` (capped at `CLIPBOARD_QUEUE_CAPACITY`, dropping the oldest),
/// and `VideoTrackConfigured` / `VideoTrackRemoved` events clear or set track tombstones on
/// `tracks`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn build_callbacks(
    tracks: Arc<MultiTrackSink>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    cursor: Option<Arc<RemoteCursorSlot>>,
    clipboard_inbox: Arc<Mutex<VecDeque<ClipboardPayload>>>,
    audio_tx: std_mpsc::SyncSender<AudioPacket>,
    audio_packets_received: Arc<AtomicU64>,
    audio_packets_dropped: Arc<AtomicU64>,
    audio_last_pts_us: Arc<AtomicU64>,
) -> SessionCallbacks {
    let paste_results_inbox = Arc::new(Mutex::new(VecDeque::new()));
    build_callbacks_with_audio_sink(
        tracks,
        events,
        cursor,
        clipboard_inbox,
        paste_results_inbox,
        audio_tx,
        audio_packets_received,
        audio_packets_dropped,
        audio_last_pts_us,
        None,
    )
}

/// Same as [`build_callbacks`], optionally delivering accepted audio packets directly to
/// `audio_sink` instead of buffering them in `audio_tx` for UI-thread polling.
#[allow(clippy::too_many_arguments)]
pub fn build_callbacks_with_audio_sink(
    tracks: Arc<MultiTrackSink>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    cursor: Option<Arc<RemoteCursorSlot>>,
    clipboard_inbox: Arc<Mutex<VecDeque<ClipboardPayload>>>,
    paste_results_inbox: Arc<Mutex<VecDeque<(u64, prismadesk_proto::PasteTextStatus)>>>,
    audio_tx: std_mpsc::SyncSender<AudioPacket>,
    audio_packets_received: Arc<AtomicU64>,
    audio_packets_dropped: Arc<AtomicU64>,
    audio_last_pts_us: Arc<AtomicU64>,
    audio_sink: Option<Arc<dyn Fn(AudioPacket) + Send + Sync>>,
) -> SessionCallbacks {
    let on_cursor = cursor.map(|slot| -> Arc<dyn Fn(&CursorFastUpdate) + Send + Sync> {
        Arc::new(move |pkt| {
            slot.update(pkt);
        })
    });

    let track_control = Arc::clone(&tracks);
    let audio_generation = Arc::new(Mutex::new(None::<u32>));
    SessionCallbacks {
        on_video_frame: Some(Arc::new(move |frame| {
            tracks.push_assembled_frame(frame);
        })),
        on_cursor,
        on_audio: Some(Arc::new(move |pkt| {
            if pkt.generation != 0 {
                let mut current = audio_generation.lock();
                match *current {
                    Some(generation) if pkt.generation < generation => return,
                    Some(generation) if pkt.generation == generation => {}
                    Some(_) | None => *current = Some(pkt.generation),
                }
            }
            audio_packets_received.fetch_add(1, Ordering::Relaxed);
            audio_last_pts_us.store(pkt.capture_pts_us, Ordering::Relaxed);
            if let Some(sink) = &audio_sink {
                sink(pkt.clone());
            } else if audio_tx.try_send(pkt.clone()).is_err() {
                audio_packets_dropped.fetch_add(1, Ordering::Relaxed);
            }
        })),
        on_ui_event: Some(Arc::new(move |event| {
            match event {
                UiEvent::VideoTrackConfigured {
                    track_id,
                    reset_decoder,
                } => {
                    track_control.allow_track(track_id, reset_decoder);
                }
                UiEvent::VideoTrackRemoved { track_id } => {
                    track_control.remove_track(track_id);
                }
                _ => {}
            }
            if let UiEvent::ClipboardReceived { payload } = &event {
                let mut inbox = clipboard_inbox.lock();
                if inbox.len() >= CLIPBOARD_QUEUE_CAPACITY {
                    inbox.pop_front();
                }
                inbox.push_back(payload.clone());
            }
            if let UiEvent::PasteCompleted { request_id, status } = &event {
                let mut inbox = paste_results_inbox.lock();
                if inbox.len() >= CLIPBOARD_QUEUE_CAPACITY {
                    inbox.pop_front();
                }
                inbox.push_back((*request_id, *status));
            }
            let mut guard = events.lock();
            if guard.len() >= 256 {
                guard.remove(0);
            }
            guard.push(event);
        })),
    }
}

/// Maps the detail carried by a session that failed before reaching `Connected` to a
/// user-facing message.
///
/// Host capture/encoder failures and other host terminations share the host-failure text;
/// actual password rejections keep the password hint, identity failures show their dedicated
/// identity/pinning message without the password hint, and every other class shows the concrete
/// failure detail.
fn describe_handshake_failure(detail: &str) -> String {
    match connection_recovery::classify_failure(detail) {
        connection_recovery::FailureClass::HostFailure => {
            format!("连接失败：宿主采集或编码失败（{detail}）")
        }
        connection_recovery::FailureClass::Authentication => {
            "连接失败：对方拒绝了访问密码（请核对对方设备页显示的访问密码）或会话已结束".to_string()
        }
        connection_recovery::FailureClass::Identity => format!(
            "连接失败：对方设备身份校验异常（主机身份或钉扎公钥不匹配，请核对设备与钉扎公钥；{detail}）"
        ),
        _ => format!("连接失败：{detail}"),
    }
}

/// Maps raw `client-core` connect error strings to user-facing Chinese messages.
///
/// Unrecognised errors keep their original text behind a Chinese failure prefix.
fn describe_error(raw: &str) -> String {
    if raw.contains("offline") {
        format!("对方不在线（{raw}）")
    } else if raw.contains("handshake transcript authentication failed") {
        "连接失败：访问密码不一致。请在「连接密码」填入对方设备页显示的访问密码（可直接复制）。"
            .to_string()
    } else if raw.contains("pinned fingerprint") {
        format!(
            "连接失败：主机公钥指纹不匹配（{raw}）。对方设备密钥可能已变更，或存在中间人风险；\
             若确认是对方重装/更换了密钥，请在设备页该对等体上点击「重置钉扎」后重新连接。"
        )
    } else if raw.contains("host identity public key mismatch") {
        "连接失败：对方设备身份校验失败（对方可能刚重启或发现信息已过期，请稍后重试）。".to_string()
    } else if raw.contains("handshake timed out")
        || raw.contains("forward-secret LAN handshake failed")
    {
        "连接失败：对方没有响应。请确认对方已开启「受控主机模式」、与你在同一局域网，".to_string()
            + "且防火墙允许 prismadesk-desktop 的 UDP 21120/21121 端口。"
    } else if connection_recovery::classify_failure(raw)
        == connection_recovery::FailureClass::HostFailure
    {
        format!("连接失败：宿主采集或编码失败（{raw}）")
    } else if raw.contains("invalid access password") || raw.contains("Authentication rejected") {
        "连接失败：对方拒绝了访问密码，请核对对方设备页显示的访问密码。".to_string()
    } else {
        format!("连接失败：{raw}")
    }
}

/// Builds a minimal viewer session around an already-established session for UI tests.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn test_viewer_session(
    session: Arc<ClientSession>,
    tracks: Arc<MultiTrackSink>,
    cursor: Arc<RemoteCursorSlot>,
    events: Arc<Mutex<Vec<UiEvent>>>,
    clipboard_inbox: Arc<Mutex<VecDeque<ClipboardPayload>>>,
    audio_rx: std_mpsc::Receiver<AudioPacket>,
    audio_packets_received: Arc<AtomicU64>,
    audio_packets_dropped: Arc<AtomicU64>,
    audio_last_pts_us: Arc<AtomicU64>,
    retry_request: ConnectRequest,
) -> ViewerSession {
    let now = Instant::now();
    let mut recovery = connection_recovery::RecoveryState::new(retry_request.route.describe(), now);
    recovery.authenticating(now);
    recovery.authenticated(now);
    let known_lan_platform = retry_request.known_lan_platform;
    ViewerSession {
        session,
        tracks,
        cursor,
        events,
        clipboard_inbox,
        paste_results_inbox: Arc::new(Mutex::new(VecDeque::new())),
        known_lan_platform,
        audio_rx: Mutex::new(audio_rx),
        audio_packets_received,
        audio_packets_dropped,
        audio_last_pts_us,
        recovery,
        retry_request,
        display_state: Mutex::new(DisplayStateTracker::default()),
        display_subscription: Mutex::new(DisplaySubscription::All),
        bandwidth: Mutex::new(bandwidth::WanAbrController::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::DecodedFrame;
    use prismadesk_proto::{
        AudioCaptureScope, AudioCodec, ClientMonitorSpec, DisplayDescriptor, DisplayMappingEntry,
    };

    #[test]
    fn display_profile_key_shares_known_device_ids_and_separates_raw_lan_addresses() {
        let mut cfg = AppConfig::default();
        cfg.server.signaling = "127.0.0.1:21116".into();
        let known = Route::Lan {
            addr: "127.0.0.1:21121".parse().unwrap(),
            host_device_id: "office".into(),
            host_pubkey_x25519: None,
        };
        let cluster = route_for(&cfg, "office").unwrap();
        assert_eq!(known.display_profile_key(), "office");
        assert_eq!(cluster.display_profile_key(), known.display_profile_key());
        for addr in ["lan:127.0.0.1:21121", "lan:127.0.0.1:21122"] {
            assert_eq!(route_for(&cfg, addr).unwrap().display_profile_key(), addr);
        }
    }

    fn custom_display_request() -> (Vec<LocalDisplay>, Vec<ClientMonitorSpec>) {
        let primary = LocalDisplay {
            device_key: "main".into(),
            display_index: 0,
            desktop_x: 0,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            is_primary: true,
        };
        let left = LocalDisplay {
            device_key: "left".into(),
            display_index: 1,
            desktop_x: -1920,
            is_primary: false,
            ..primary.clone()
        };
        let local = vec![primary, left];
        let mut profile = DisplayProfile::default();
        profile.monitors.insert(
            "left".into(),
            crate::display_profile::MonitorMode {
                refresh_hz: Some(144),
                resolution: Some([2560, 1440]),
                dpi_scale_percent: Some(125),
            },
        );
        let specs = profile.specs(&local);
        (local, specs)
    }

    #[test]
    fn display_command_preserves_each_mode_and_restores_on_both_protocols() {
        let (_, displays) = custom_display_request();
        let legacy = display_command(0, displays.clone());
        assert_eq!(
            display_command(7, displays.clone()),
            VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 7,
                displays,
                restore_on_disconnect: true,
            }
        );
        let VirtualDisplayCommand::MatchClientDisplays {
            specs,
            restore_on_disconnect: true,
        } = legacy
        else {
            panic!("expected a legacy request with automatic restoration");
        };
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].refresh_hz, 60);
        assert_eq!(
            specs[1],
            prismadesk_proto::ClientDisplaySpec {
                display_index: 1,
                width: 2560,
                height: 1440,
                refresh_hz: 144,
                dpi_scale_percent: 125,
            }
        );
    }

    #[test]
    fn pending_display_request_ignores_old_receipts_and_restores_only_satellite_geometry() {
        let (local, specs) = custom_display_request();
        let mut tracker = DisplayStateTracker {
            pending_layout: Some((8, local)),
            ..Default::default()
        };
        let stale = DisplayMappingReport::failed(7, &specs, "late reply");
        let delta = tracker.observe(None, &[], Some(&stale));
        assert!(!delta.mapping_receipt_changed);
        assert!(tracker.for_satellites(stale).is_none());

        let mut report = DisplayMappingReport::failed(8, &specs, "mode unavailable");
        report.entries.reverse();
        let delta = tracker.observe(None, &[], Some(&report));
        assert!(delta.mapping_receipt_changed);
        let projected = tracker.for_satellites(report.clone()).unwrap();
        let left = &projected.entries[0].requested;
        assert_eq!((left.desktop_x, left.desktop_y), (-1920, 0));
        assert_eq!((left.width, left.height), (1920, 1080));
        assert_eq!((left.refresh_hz, left.dpi_scale_percent), (144, 125));
        assert_eq!(report.entries[0].requested, specs[1]);
        assert_eq!(report.entries[0].requested.desktop_x, -2560);
    }

    #[test]
    fn mapping_report_selects_only_successful_unique_outputs_in_client_order() {
        let spec = |display_index: u32| ClientMonitorSpec {
            display_index,
            desktop_x: display_index as i32 * 1920 - 1920,
            desktop_y: 0,
            width: 1280 + display_index * 640,
            height: 720 + display_index * 360,
            refresh_hz: 60 + display_index as u16 * 60,
            dpi_scale_percent: 100 + display_index as u16 * 25,
            is_primary: display_index == 0,
        };
        let applied = |display_id: u32, display_index: u32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_index == 0,
            is_virtual_idd: true,
            is_seamless_sandbox: false,
            desktop_x: display_index as i32 * 1920 - 1920,
            desktop_y: 0,
            width: 1280 + display_index * 640,
            height: 720 + display_index * 360,
            refresh_hz: 60 + display_index as u16 * 60,
            dpi_scale_percent: 100 + display_index as u16 * 25,
            hdr_enabled: false,
        };
        let report = DisplayMappingReport {
            request_id: 42,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: spec(0),
                    applied: Some(applied(100, 0)),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: spec(1),
                    applied: None,
                    status: DisplayMappingStatus::Failed,
                    detail: "driver unavailable".into(),
                },
                DisplayMappingEntry {
                    display_index: 2,
                    requested: spec(2),
                    applied: Some(applied(101, 2)),
                    status: DisplayMappingStatus::Degraded,
                    detail: "closest mode".into(),
                },
                DisplayMappingEntry {
                    display_index: 3,
                    requested: spec(3),
                    applied: Some(applied(100, 3)),
                    status: DisplayMappingStatus::Exact,
                    detail: "duplicate must not create two tracks".into(),
                },
            ],
        };
        assert_eq!(display_ids_from_mapping_report(&report), vec![100, 101]);

        let failed = DisplayMappingReport {
            entries: vec![report.entries[1].clone()],
            ..report
        };
        assert!(display_ids_from_mapping_report(&failed).is_empty());
    }

    #[test]
    fn removed_decoder_track_rejects_late_frames_until_reconfigured() {
        let sink = MultiTrackSink::with_spawner(Arc::new(|_track_id| {
            let (tx, _rx) = std_mpsc::channel::<EncodedChunk>();
            (TrackFrameSender::unbounded(tx), FrameSlot::new(None), None)
        }));
        let chunk = EncodedChunk {
            track_id: 7,
            frame_id: 1,
            bitstream: Bytes::from_static(&[0]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };
        sink.push_chunk(chunk.clone(), 100);
        assert_eq!(sink.track_ids(), vec![7]);
        let first_generation = sink.track_generation(7).expect("active generation");
        let first_slot = sink.slot_for(7).expect("first decoder slot");

        sink.remove_track(7);
        assert!(sink.track_ids().is_empty());
        assert_eq!(sink.track_generation(7), None);
        sink.push_chunk(chunk.clone(), 101);
        assert!(
            sink.track_ids().is_empty(),
            "a late frame must not recreate a removed decoder"
        );

        sink.allow_track(7, false);
        sink.push_chunk(chunk.clone(), 102);
        assert_eq!(sink.track_ids(), vec![7]);
        let second_generation = sink.track_generation(7).expect("new generation");
        assert!(second_generation > first_generation);
        let second_slot = sink.slot_for(7).expect("second decoder slot");
        assert!(!Arc::ptr_eq(&first_slot, &second_slot));

        // Re-allowing the same numeric id also invalidates its decoder and all prior PTS state.
        sink.allow_track(7, false);
        assert_eq!(sink.track_generation(7), None);
        sink.push_chunk(chunk, 103);
        assert!(sink.track_generation(7).unwrap() > second_generation);
        assert!(!Arc::ptr_eq(
            &second_slot,
            &sink.slot_for(7).expect("third decoder slot")
        ));
    }

    #[test]
    fn prebound_slot_takeover_keeps_decoder_and_advances_generation_on_first_configure() {
        let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let spawn_counter = Arc::clone(&spawns);
        let sink = MultiTrackSink::with_spawner(Arc::new(move |_track_id| {
            spawn_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, _rx) = std_mpsc::channel::<EncodedChunk>();
            (TrackFrameSender::unbounded(tx), FrameSlot::new(None), None)
        }));
        let chunk = |frame_id: u32| EncodedChunk {
            track_id: 7,
            frame_id,
            bitstream: Bytes::from_static(&[0]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };

        // Media arrives before its configuration event: the prebound slot gets a nonzero
        // generation and is marked unbound.
        sink.push_chunk(chunk(1), 100);
        let prebound = sink.track_metadata(7).expect("prebound metadata");
        assert_ne!(
            prebound.generation, 0,
            "a prebound slot must never expose generation 0"
        );
        assert!(!prebound.bound);
        assert_eq!(sink.track_generation(7), Some(prebound.generation));
        let prebound_slot = sink.slot_for(7).expect("prebound slot");
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 1);

        // The first configuration event takes over the existing decoder slot in place and
        // advances its generation instead of rebuilding the decoder.
        sink.allow_track(7, false);
        let bound = sink.track_metadata(7).expect("bound metadata");
        assert!(bound.bound);
        assert!(bound.generation > prebound.generation);
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            Arc::ptr_eq(&prebound_slot, &sink.slot_for(7).expect("retained slot")),
            "first compatible takeover must keep the decoder slot and its pending frame"
        );
        assert!(
            !sink.take_takeover_replay(7, prebound.generation),
            "takeover replay marker must target the newly bound generation"
        );
        assert!(
            sink.take_takeover_replay(7, bound.generation),
            "first compatible takeover registers the pending replay at the binding transition"
        );
        assert!(
            !sink.take_takeover_replay(7, bound.generation),
            "takeover replay marker is consumed exactly once"
        );

        // A later configuration event for an already bound slot invalidates it so the next
        // frame rebuilds the decoder and starts a new bound generation.
        sink.allow_track(7, false);
        assert_eq!(sink.track_generation(7), None);
        sink.push_chunk(chunk(2), 200);
        let rebuilt = sink.track_metadata(7).expect("rebuilt metadata");
        assert!(rebuilt.bound);
        assert!(rebuilt.generation > bound.generation);
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(!Arc::ptr_eq(
            &prebound_slot,
            &sink.slot_for(7).expect("rebuilt slot")
        ));

        // Removal drops the bound flag; the next configuration is a fresh bound slot that
        // rejects frames arriving in between.
        sink.remove_track(7);
        assert!(sink.track_metadata(7).is_none());
        sink.push_chunk(chunk(3), 300);
        assert!(
            sink.track_metadata(7).is_none(),
            "removed track rejects late frames"
        );
        sink.allow_track(7, false);
        sink.push_chunk(chunk(4), 400);
        let reconfigured = sink.track_metadata(7).expect("reconfigured metadata");
        assert!(reconfigured.bound);
        assert!(reconfigured.generation > rebuilt.generation);
    }

    #[test]
    fn incompatible_restart_discards_prebound_slot_without_registering_takeover() {
        let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let spawn_counter = Arc::clone(&spawns);
        let sink = MultiTrackSink::with_spawner(Arc::new(move |_track_id| {
            spawn_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, _rx) = std_mpsc::channel::<EncodedChunk>();
            (TrackFrameSender::unbounded(tx), FrameSlot::new(None), None)
        }));
        let chunk = |frame_id: u32| EncodedChunk {
            track_id: 7,
            frame_id,
            bitstream: Bytes::from_static(&[0]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe: true,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };

        // Media arrives before configuration, creating the unbound prebound slot.
        sink.push_chunk(chunk(1), 100);
        let prebound = sink.track_metadata(7).expect("prebound metadata");
        assert!(!prebound.bound);
        let old_slot = sink.slot_for(7).expect("prebound slot");
        old_slot.publish_color32_with_meta(
            7,
            1,
            500,
            2,
            2,
            vec![egui::Color32::from_rgb(1, 2, 3); 4],
        );
        assert_eq!(old_slot.decoded(), 1);
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 1);

        // An incompatible Restarted configuration (reset_decoder = true) discards the
        // pre-bound decoder, its slot and the pending frame instead of keeping them.
        sink.allow_track(7, true);
        assert!(sink.track_ids().is_empty());
        assert_eq!(sink.track_generation(7), None);
        assert!(sink.slot_for(7).is_none());
        assert!(
            !sink.take_takeover_replay(7, prebound.generation),
            "an incompatible restart must not register a replay marker"
        );
        assert_eq!(
            spawns.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a restart does not spawn a decoder before the next frame"
        );

        // The next frame builds a fresh bound decoder under the new configuration; no
        // takeover marker is armed and no old pending frame survives in the new slot.
        sink.push_chunk(chunk(2), 900);
        let restarted = sink.track_metadata(7).expect("restarted metadata");
        assert!(restarted.bound);
        assert!(restarted.generation > prebound.generation);
        assert_eq!(spawns.load(std::sync::atomic::Ordering::SeqCst), 2);
        let new_slot = sink.slot_for(7).expect("restarted slot");
        assert!(!Arc::ptr_eq(&old_slot, &new_slot));
        assert!(
            !sink.take_takeover_replay(7, restarted.generation),
            "restarted tracks rely on keyframe recovery, not a preserved-frame replay"
        );
        assert!(new_slot.take().is_none());
        assert_eq!(
            old_slot
                .take()
                .expect("detached prebound frame stays out of the viewer")
                .capture_pts_us,
            500
        );
    }

    #[test]
    fn s04_bounded_decoder_queue_waits_for_consumer_and_jumps_to_keyframe() {
        let (tx, rx) = bounded_decoder_queue();
        let chunk = |frame_id: u32, is_keyframe: bool| EncodedChunk {
            track_id: 1,
            frame_id,
            bitstream: Bytes::from_static(&[1, 2, 3, 4]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };
        assert!(tx.push(chunk(1, true), Instant::now()));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1))
                .expect("rendezvous delivery")
                .frame_id,
            1
        );
        // No receiver is waiting now, so the pump cannot drain the bounded queue. Four predicted
        // frames fit; the fifth would break the configured frame budget and invalidate successors.
        for frame_id in 2..=5 {
            assert!(tx.push(chunk(frame_id, false), Instant::now()));
        }
        assert!(!tx.push(chunk(6, false), Instant::now()));
        assert!(tx.push(chunk(7, true), Instant::now()));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1))
                .expect("keyframe jumps stale backlog")
                .frame_id,
            7
        );
    }

    #[test]
    fn direct_bounded_decoder_queue_wakes_immediately_and_jumps_to_keyframe() {
        let (tx, rx) = direct_bounded_decoder_queue();
        let chunk = |frame_id: u32, is_keyframe: bool| EncodedChunk {
            track_id: 1,
            frame_id,
            bitstream: Bytes::from_static(&[1, 2, 3, 4]),
            aux_chroma_bitstream: None,
            width: 640,
            height: 480,
            is_keyframe,
            is_intra_refresh: false,
            codec: VideoCodec::Hevc,
            chroma: ChromaFormat::Yuv420,
        };
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            assert!(tx.push(chunk(1, true), Instant::now()));
            tx
        });
        let started = Instant::now();
        let got = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("direct wakeup delivery");
        let elapsed = started.elapsed();
        let tx = producer.join().expect("producer join");
        assert_eq!(got.frame_id, 1);
        assert!(
            elapsed < Duration::from_millis(500),
            "expected prompt condvar wakeup, got {elapsed:?}"
        );

        for frame_id in 2..=5 {
            assert!(tx.push(chunk(frame_id, false), Instant::now()));
        }
        assert!(!tx.push(chunk(6, false), Instant::now()));
        assert!(tx.push(chunk(7, true), Instant::now()));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(1))
                .expect("keyframe jumps stale backlog")
                .frame_id,
            7
        );
    }

    fn assemble_raw_format_frame(
        track_id: u16,
        configured: bool,
        format_tag: u16,
    ) -> AssembledVideoFrame {
        let mut demuxer = prismadesk_client_core::MultiTrackVideoDemuxer::new();
        if configured {
            demuxer.configure_track(prismadesk_proto::VideoTrackConfig {
                track_id,
                target_id: u64::from(track_id),
                codec: VideoCodec::Hevc,
                chroma: ChromaFormat::Yuv420,
                bit_depth: prismadesk_proto::ColorBitDepth::Bit8Sdr,
                quality_mode: prismadesk_proto::EncodeQualityMode::AdaptiveWan,
                width: 640,
                height: 480,
                target_fps: 60,
                max_bitrate_kbps: 4_000,
                intra_refresh: false,
            });
        }
        let shards = prismadesk_net::FecVideoPacketizer::new(0)
            .packetize_frame(
                track_id,
                0,
                1,
                true,
                false,
                7,
                format_tag,
                &[0, 0, 0, 1, 0x65],
            )
            .expect("packetize one raw-tagged frame");
        let mut frames = Vec::new();
        for shard in shards {
            frames.extend(
                demuxer
                    .push_shard(100, 120, shard.header, shard.payload)
                    .expect("assemble raw-tagged frame")
                    .frames,
            );
        }
        assert_eq!(frames.len(), 1);
        frames.remove(0)
    }

    fn sink_with_decoder_observer() -> (
        Arc<MultiTrackSink>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<std_mpsc::Receiver<EncodedChunk>>>>,
    ) {
        let spawns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let receivers = Arc::new(Mutex::new(Vec::new()));
        let sink = MultiTrackSink::with_spawner({
            let spawns = Arc::clone(&spawns);
            let receivers = Arc::clone(&receivers);
            Arc::new(move |_track_id| {
                spawns.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = std_mpsc::channel::<EncodedChunk>();
                receivers.lock().push(rx);
                (TrackFrameSender::unbounded(tx), FrameSlot::new(None), None)
            })
        });
        (sink, spawns, receivers)
    }

    #[test]
    fn missing_host_capture_pts_remains_unknown_without_local_clock_substitution() {
        let (sink, _, _) = sink_with_decoder_observer();
        let mut frame = assemble_raw_format_frame(7, false, 0x02);
        frame.capture_pts_us = 0;
        frame.network_transit_us = 500;
        frame.host_encode_us = 700;
        sink.push_assembled_frame(&frame);
        assert_eq!(
            sink.track_metadata(7)
                .expect("track metadata")
                .capture_pts_us,
            0
        );
    }

    fn assemble_raw_dual_format_frame(
        track_id: u16,
        primary_tag: u16,
        aux_tag: u16,
        aux_first: bool,
    ) -> AssembledVideoFrame {
        let packetizer = prismadesk_net::FecVideoPacketizer::new(0);
        let primary = packetizer
            .packetize_frame(track_id, 0, 1, true, false, 7, primary_tag, &[1, 2, 3])
            .expect("packetize Dual-NV12 primary");
        let auxiliary = packetizer
            .packetize_frame(track_id, 1, 1, true, false, 8, aux_tag, &[4, 5, 6])
            .expect("packetize Dual-NV12 auxiliary");
        let shards: Vec<_> = if aux_first {
            auxiliary.into_iter().chain(primary).collect()
        } else {
            primary.into_iter().chain(auxiliary).collect()
        };
        let mut demuxer = prismadesk_client_core::MultiTrackVideoDemuxer::new();
        let mut frames = Vec::new();
        for (index, shard) in shards.into_iter().enumerate() {
            frames.extend(
                demuxer
                    .push_shard(100, 120 + index as u32, shard.header, shard.payload)
                    .expect("assemble Dual-NV12 pair")
                    .frames,
            );
        }
        assert_eq!(frames.len(), 1);
        frames.remove(0)
    }

    #[test]
    fn raw_shard_format_tag_is_gated_before_tolerant_codec_mapping() {
        let declared = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(prismadesk_proto::Chroma420Caps {
                h264: true,
                hevc: false,
                av1: false,
            }),
        };
        let (sink, spawns, receivers) = sink_with_decoder_observer();
        sink.set_decode_capabilities(declared);

        // An unconfigured track tolerantly maps 0x32 to H.264 4:2:0, but the declared gate must
        // reject the original unknown codec nibble before a decoder can be constructed.
        let unknown = assemble_raw_format_frame(9, false, 0x32);
        assert_eq!(unknown.format_tag, 0x32);
        assert_eq!(unknown.codec, VideoCodec::H264);
        assert_eq!(unknown.chroma, ChromaFormat::Yuv420);
        sink.push_assembled_frame(&unknown);
        assert_eq!(spawns.load(Ordering::Relaxed), 0);
        assert!(sink.track_ids().is_empty());

        // Configured tracks retain their existing valid-tag path.
        let known = assemble_raw_format_frame(10, true, 0x22);
        sink.push_assembled_frame(&known);
        assert_eq!(spawns.load(Ordering::Relaxed), 1);
        let chunk = receivers.lock()[0].try_recv().expect("known H.264 chunk");
        assert_eq!(chunk.codec, VideoCodec::H264);
        assert_eq!(chunk.chroma, ChromaFormat::Yuv420);

        // Raw validation also applies after configuration; no second decoder is created.
        let configured_unknown = assemble_raw_format_frame(11, true, 0x32);
        sink.push_assembled_frame(&configured_unknown);
        assert_eq!(spawns.load(Ordering::Relaxed), 1);
        assert!(!sink.track_ids().contains(&11));

        // Without an advertisement, preserve both the tolerant unconfigured mapping and the
        // configured-track fallback used by legacy peers.
        let (legacy, legacy_spawns, legacy_receivers) = sink_with_decoder_observer();
        let legacy_unknown = assemble_raw_format_frame(21, false, 0x32);
        legacy.push_assembled_frame(&legacy_unknown);
        assert_eq!(legacy_spawns.load(Ordering::Relaxed), 1);
        let chunk = legacy_receivers.lock()[0]
            .try_recv()
            .expect("legacy tolerant chunk");
        assert_eq!(chunk.codec, VideoCodec::H264);
        assert_eq!(chunk.chroma, ChromaFormat::Yuv420);

        let configured_legacy = assemble_raw_format_frame(22, true, 0x32);
        legacy.push_assembled_frame(&configured_legacy);
        assert_eq!(legacy_spawns.load(Ordering::Relaxed), 2);
        let chunk = legacy_receivers.lock()[1]
            .try_recv()
            .expect("legacy configured fallback chunk");
        assert_eq!(chunk.codec, VideoCodec::Hevc);
        assert_eq!(chunk.chroma, ChromaFormat::Yuv420);
    }

    #[test]
    fn dual_nv12_aux_raw_tag_is_gated_in_both_arrival_orders() {
        let declared = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: None,
        };
        let (sink, spawns, receivers) = sink_with_decoder_observer();
        sink.set_decode_capabilities(declared);

        for (index, aux_first) in [false, true].into_iter().enumerate() {
            let track_id = 30 + index as u16;
            let frame = assemble_raw_dual_format_frame(track_id, 0x21, 0x32, aux_first);
            assert_eq!(frame.format_tag, 0x21);
            assert_eq!(frame.aux_format_tag, Some(0x32));
            sink.push_assembled_frame(&frame);
            assert_eq!(spawns.load(Ordering::Relaxed), 0);
            assert!(!sink.track_ids().contains(&track_id));
        }

        // Both tags are individually decodable here, but different Dual codecs are invalid.
        let mismatched = assemble_raw_dual_format_frame(32, 0x21, 0x01, false);
        sink.push_assembled_frame(&mismatched);
        assert_eq!(spawns.load(Ordering::Relaxed), 0);

        let normal = assemble_raw_dual_format_frame(33, 0x21, 0x21, true);
        sink.push_assembled_frame(&normal);
        assert_eq!(spawns.load(Ordering::Relaxed), 1);
        let chunk = receivers.lock()[0]
            .try_recv()
            .expect("normal Dual-NV12 chunk");
        assert_eq!(chunk.chroma, ChromaFormat::Yuv444DualNv12);
        assert!(chunk.aux_chroma_bitstream.is_some());

        // No declaration preserves tolerant pairing for either arrival order.
        let (legacy, legacy_spawns, legacy_receivers) = sink_with_decoder_observer();
        for (index, aux_first) in [false, true].into_iter().enumerate() {
            let frame = assemble_raw_dual_format_frame(40 + index as u16, 0x21, 0x32, aux_first);
            legacy.push_assembled_frame(&frame);
            assert_eq!(legacy_spawns.load(Ordering::Relaxed), index + 1);
            let chunk = legacy_receivers.lock()[index]
                .try_recv()
                .expect("legacy tolerant Dual-NV12 chunk");
            assert_eq!(chunk.chroma, ChromaFormat::Yuv444DualNv12);
            assert!(chunk.aux_chroma_bitstream.is_some());
        }
    }

    #[test]
    fn pre_auth_decoder_gate_cannot_be_stricter_than_final_v2_view() {
        let previous_rejection = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(prismadesk_proto::Chroma420Caps {
                h264: false,
                hevc: false,
                av1: false,
            }),
        };
        let (sink, spawns, receivers) = sink_with_decoder_observer();
        sink.set_decode_capabilities(previous_rejection);
        sink.clear_decode_capabilities();

        // This HEVC 4:2:0 frame arrives before the auth poll installs the final V2 view.
        let early = assemble_raw_format_frame(50, false, 0x02);
        sink.push_assembled_frame(&early);
        assert_eq!(spawns.load(Ordering::Relaxed), 1);
        let early_chunk = receivers.lock()[0]
            .try_recv()
            .expect("pre-auth HEVC must pass the permissive routing gate");
        let inherited = *sink.decoder_capabilities.lock();
        assert_eq!(inherited, None, "pre-auth decoder snapshot must be None");
        let mut early_thread_gate = DecodeGate::from_capabilities(inherited);

        let final_v2 = ClientCodecCapabilitiesSpec {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: false,
            supports_hdr10: false,
            max_refresh_hz: 60,
            supports_420: Some(prismadesk_proto::Chroma420Caps {
                h264: false,
                hevc: true,
                av1: false,
            }),
        };
        let mut legacy_gate = DecodeGate::from_capabilities(Some(decode_capabilities_for_host(
            final_v2,
            Some("Legacy GPU"),
        )));
        assert!(
            !legacy_gate.accepts(&early_chunk),
            "the old legacy thread gate would reject this stream"
        );

        sink.set_decode_capabilities(decode_capabilities_for_host(
            final_v2,
            Some("Test GPU;caps=420v2"),
        ));
        let after_auth = assemble_raw_format_frame(50, false, 0x02);
        sink.push_assembled_frame(&after_auth);
        assert_eq!(
            spawns.load(Ordering::Relaxed),
            1,
            "the pre-auth decoder thread must remain in use"
        );
        receivers.lock()[0]
            .try_recv()
            .expect("the final V2 routing gate must allow HEVC 4:2:0");
        assert!(
            early_thread_gate.accepts(&early_chunk),
            "the inherited pre-auth thread gate must not drop V2-only HEVC"
        );
    }

    #[test]
    fn capabilities_reflect_platform_hardware_and_360hz_ceiling() {
        let caps = capabilities(60, true);
        #[cfg(target_os = "macos")]
        {
            assert!(caps.supports_hevc_444_hw);
            assert!(caps.supports_dual_nv12_shader);
        }
        #[cfg(windows)]
        {
            let hw_dual = crate::decode::supports_d3d11_dual_nv12();
            assert_eq!(caps.supports_dual_nv12_shader, hw_dual);
            if hw_dual {
                // When D3D11 Dual-NV12 GPU compute shader hardware decode is available, Windows
                // prefers GPU Dual-NV12 4:4:4 over external CPU FFmpeg pipes by default.
                assert!(!caps.supports_hevc_444_hw);
                assert!(!caps.supports_av1_444_hw);
            } else {
                assert!(caps.supports_hevc_444_hw);
                assert!(caps.supports_av1_444_hw);
            }
            assert!(!capabilities(60, false).supports_hevc_444_hw);
        }
        assert_eq!(caps.max_refresh_hz, 60);
        // FFmpeg covers H.264 4:2:0, so the legacy-only capability advertisement is kept and any
        // extended 4:2:0 declaration must never claim H.264 support.
        assert_eq!(caps.supports_420, None);
        assert!(!capabilities(60, false).supports_420.is_some_and(|c| c.h264));
        assert_eq!(capabilities(5, true).max_refresh_hz, 15);
        assert_eq!(capabilities(160, true).max_refresh_hz, 160);
        assert_eq!(capabilities(360, true).max_refresh_hz, 360);
    }

    #[test]
    fn multi_track_sink_routes_mixed_display_modes_without_dropping_any_track() {
        // Synthetic per-track decoder worker that decodes every received chunk into its track's FrameSlot.
        let sink = MultiTrackSink::with_spawner(Arc::new(|track_id| {
            let (tx, rx) = std_mpsc::channel::<EncodedChunk>();
            let slot = FrameSlot::new(None);
            let slot_worker = Arc::clone(&slot);
            std::thread::spawn(move || {
                while let Ok(chunk) = rx.recv() {
                    assert_eq!(chunk.track_id, track_id);
                    // Publish a compact synthetic proof frame tagged with `track_id` and `frame_id`.
                    slot_worker.publish(DecodedFrame::rgba(
                        4,
                        4,
                        vec![track_id as u8, chunk.frame_id as u8, 0xFF, 255].repeat(16),
                    ));
                }
            });
            (TrackFrameSender::unbounded(tx), slot, None)
        }));

        let events = Arc::new(Mutex::new(Vec::new()));
        let clipboard_inbox = Arc::new(Mutex::new(VecDeque::new()));
        let (audio_tx, audio_rx) = std_mpsc::sync_channel(AUDIO_QUEUE_CAPACITY);
        let audio_recv = Arc::new(AtomicU64::new(0));
        let audio_drop = Arc::new(AtomicU64::new(0));
        let audio_pts = Arc::new(AtomicU64::new(0));

        let callbacks = build_callbacks(
            Arc::clone(&sink),
            Arc::clone(&events),
            None,
            Arc::clone(&clipboard_inbox),
            audio_tx,
            Arc::clone(&audio_recv),
            Arc::clone(&audio_drop),
            Arc::clone(&audio_pts),
        );

        let video_cb = callbacks.on_video_frame.as_ref().expect("video callback");
        // Synthetic tracks have independent modes and capture periods. The tiny decoded
        // frames below test routing, not hardware throughput.
        let modes = [
            (0u16, 3840, 2160, 6_250u64),
            (1, 1080, 1920, 16_667),
            (2, 3440, 1440, 8_333),
            (3, 1280, 1024, 20_000),
        ];
        for frame_id in 1..=10u32 {
            for (track_id, width, height, period_us) in modes {
                let assembled = AssembledVideoFrame {
                    track_id,
                    frame_id,
                    codec: VideoCodec::Hevc,
                    chroma: ChromaFormat::Yuv444DualNv12,
                    format_tag: crate::host::backend::format_tag(
                        VideoCodec::Hevc,
                        ChromaFormat::Yuv444DualNv12,
                    ),
                    aux_format_tag: Some(crate::host::backend::format_tag(
                        VideoCodec::Hevc,
                        ChromaFormat::Yuv444DualNv12,
                    )),
                    width,
                    height,
                    is_keyframe: frame_id == 1,
                    is_intra_refresh: frame_id > 1,
                    primary_bitstream: Bytes::from(vec![track_id as u8; 128]),
                    aux_chroma_bitstream: Some(Bytes::from(vec![0xCC; 64])),
                    dirty_tile_payload: None,
                    host_encode_us: 450,
                    network_transit_us: 300,
                    capture_pts_us: u64::from(frame_id) * period_us,
                    fec_recovered: false,
                };
                video_cb(&assembled);
            }
        }

        assert_eq!(sink.track_ids(), modes.map(|mode| mode.0));
        for (track_id, width, height, period_us) in modes {
            let meta = sink.track_metadata(track_id).expect("track metadata");
            assert_eq!((meta.width, meta.height), (width, height));
            assert_eq!(meta.capture_pts_us, 10 * period_us);
            assert_eq!(meta.frame_id, 10);
            assert_eq!(meta.frames_routed, 10);
            assert_eq!(meta.aux_chroma_frames, 10);

            let slot = sink.slot_for(track_id).expect("track frame slot");
            let deadline = Instant::now() + Duration::from_secs(2);
            while slot.decoded() < 10 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                slot.decoded(),
                10,
                "track {track_id} must decode all 10 frames concurrently"
            );
            let ready = slot.take().expect("latest ready frame");
            assert_eq!(ready.image.as_raw()[0], track_id as u8);
            assert_eq!(ready.image.as_raw()[1], 10);
        }

        // Also verify audio bounded queue and clipboard inbox capture instead of dropping!
        let audio_cb = callbacks.on_audio.as_ref().expect("audio callback");
        audio_cb(&AudioPacket {
            sequence: 7,
            codec: AudioCodec::Opus,
            scope: AudioCaptureScope::SystemGlobal,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us: 987_654,
            payload: vec![1, 2, 3, 4],
            generation: 2,
        });
        assert_eq!(audio_recv.load(Ordering::Relaxed), 1);
        assert_eq!(audio_pts.load(Ordering::Relaxed), 987_654);
        assert_eq!(audio_rx.try_recv().expect("queued audio").sequence, 7);

        // A direct callback regression check: stale generations do not update counters or PTS.
        audio_cb(&AudioPacket {
            sequence: 8,
            codec: AudioCodec::Opus,
            scope: AudioCaptureScope::SystemGlobal,
            sample_rate_hz: 48_000,
            channels: 2,
            frame_duration_us: 10_000,
            capture_pts_us: 999_999_999,
            payload: vec![5, 6],
            generation: 1,
        });
        assert_eq!(audio_recv.load(Ordering::Relaxed), 1);
        assert_eq!(audio_pts.load(Ordering::Relaxed), 987_654);
        assert!(audio_rx.try_recv().is_err());

        callbacks.emit_ui(UiEvent::ClipboardReceived {
            payload: ClipboardPayload::PlainText("matrix-clipboard".into()),
        });
        assert_eq!(
            clipboard_inbox.lock().pop_front(),
            Some(ClipboardPayload::PlainText("matrix-clipboard".into()))
        );
    }

    #[test]
    fn monochrome_and_xor_cursor_decodes_to_half_height_rgba() {
        // 4x2 real cursor -> DXGI reports height = 4 (2 AND rows + 2 XOR rows), pitch = 4 bytes/row.
        let mut pixels = vec![0u8; 4 * 4];
        // Row 0 AND = 0x00 (opaque), Row 0 XOR = 0x80 (first pixel white, rest black)
        pixels[0] = 0x00;
        pixels[8] = 0x80;
        let shape = decode_cursor_shape(&CursorShapePayload {
            format: CursorPixelFormat::MonochromeAndXor,
            width: 4,
            height: 4,
            hotspot_x: 1,
            hotspot_y: 1,
            pixels,
        })
        .expect("decoded monochrome cursor");
        assert_eq!(shape.width, 4);
        assert_eq!(shape.height, 2);
        assert_eq!(&shape.rgba[0..4], &[255, 255, 255, 255]);
        assert_eq!(&shape.rgba[4..8], &[0, 0, 0, 255]);
    }

    #[test]
    fn first_use_retry_request_keeps_pin_and_changed_key_never_auto_retries() {
        let saved_key = [0x11; 32];
        let changed_key = [0x22; 32];
        let mut cfg = AppConfig::default();
        cfg.server.signaling = "127.0.0.1:21116".into();
        let mut request = ConnectRequest {
            route: route_for(&cfg, "host-device").expect("cluster route"),
            password: "test-password".into(),
            label: "host".into(),
            pinned_host_pubkey: None,
            known_lan_platform: None,
        };

        request.pin_first_use_host_key(Some(saved_key));
        assert_eq!(request.pinned_host_pubkey, Some(saved_key));

        let mut same_key_retry = request.clone();
        same_key_retry.pin_first_use_host_key(Some(saved_key));
        assert_eq!(same_key_retry.pinned_host_pubkey, Some(saved_key));

        let mut changed_key_retry = request.clone();
        changed_key_retry.pin_first_use_host_key(Some(changed_key));
        assert_eq!(changed_key_retry.pinned_host_pubkey, Some(saved_key));

        let raw = "host identity public key does not match the pinned fingerprint";
        let reason = describe_error(raw);
        let failure = connection_recovery::classify_failure(&reason);
        assert_eq!(failure, connection_recovery::FailureClass::Identity);
        let now = Instant::now();
        let mut recovery = connection_recovery::RecoveryState::new(request.route.describe(), now);
        recovery.authenticated(now);
        recovery.fail(failure, reason, now);
        assert_eq!(recovery.retry_at(), None);
        assert_eq!(
            recovery.tick(now + Duration::from_secs(60)),
            connection_recovery::RecoveryAction::None
        );
    }

    #[test]
    fn pinned_host_key_mismatch_error_is_explained_with_reset_guidance() {
        let raw = "host identity public key does not match the pinned fingerprint";
        let rendered = describe_error(raw);
        assert!(rendered.contains("主机公钥指纹不匹配"));
        assert!(rendered.contains("重置钉扎"));
        assert!(rendered.contains(raw));
    }

    #[test]
    fn host_capture_or_encode_failure_is_not_explained_as_a_rejected_password() {
        let raw =
            "Authentication rejected: host capture/encode failed: encoder initialization failed";
        let rendered = describe_error(raw);
        assert!(rendered.contains("宿主采集或编码失败"));
        assert!(rendered.contains(raw));
        assert!(!rendered.contains("访问密码"));
    }

    #[test]
    fn host_terminated_session_is_not_explained_as_a_rejected_password() {
        let raw = "Host terminated the session: video track 1 (display 0) configuration failed: encoder unavailable";
        let rendered = describe_error(raw);
        assert!(rendered.contains("宿主采集或编码失败"));
        assert!(rendered.contains(raw));
        assert!(!rendered.contains("访问密码"));
    }

    #[test]
    fn handshake_failure_message_distinguishes_host_failures_from_password_rejections() {
        let capture =
            "Authentication rejected: host capture/encode failed: encoder initialization failed";
        let rendered = describe_handshake_failure(capture);
        assert!(rendered.contains("宿主采集或编码失败"));
        assert!(rendered.contains(capture));
        assert!(!rendered.contains("访问密码"));

        let terminated = "Host terminated the session: video track 1 (display 0) configuration failed: encoder unavailable";
        let rendered = describe_handshake_failure(terminated);
        assert!(rendered.contains("宿主采集或编码失败"));
        assert!(rendered.contains(terminated));
        assert!(!rendered.contains("访问密码"));

        let rejected = "Authentication rejected: invalid access password";
        let rendered = describe_handshake_failure(rejected);
        assert!(rendered.contains("对方拒绝了访问密码"));
        assert!(!rendered.contains("宿主采集或编码失败"));
    }

    #[test]
    fn handshake_failure_message_shows_non_auth_detail_instead_of_password_hint() {
        let unsupported = "application capture is not supported yet; choose full desktop mode";
        assert_eq!(
            connection_recovery::classify_failure(unsupported),
            connection_recovery::FailureClass::Capture
        );
        let rendered = describe_handshake_failure(unsupported);
        assert_eq!(rendered, format!("连接失败：{unsupported}"));
        assert!(
            !rendered.contains("访问密码"),
            "non-auth capture rejection must not show the password hint: {rendered}"
        );

        let identity = "host identity public key mismatch";
        assert_eq!(
            connection_recovery::classify_failure(identity),
            connection_recovery::FailureClass::Identity
        );
        let rendered = describe_handshake_failure(identity);
        assert!(rendered.contains("身份校验异常"), "{rendered}");
        assert!(rendered.contains(identity), "{rendered}");
        assert!(
            !rendered.contains("访问密码"),
            "identity failures must not show the password hint: {rendered}"
        );
        assert_eq!(
            connection_recovery::classify_failure(&rendered),
            connection_recovery::FailureClass::Identity,
            "rendered identity message must keep its classification for the UI"
        );
    }

    #[test]
    fn display_state_generations_are_independent_and_mapping_report_expires_on_change() {
        use crate::satellite_win::LocalMonitorRect;
        use prismadesk_proto::{DisplayMappingReport, DisplayTopology};

        let descriptor =
            |display_id: u32, desktop_x: i32, width: u32, height: u32| DisplayDescriptor {
                display_id,
                name: format!("DISPLAY{display_id}"),
                gpu_adapter_name: "test".into(),
                is_primary: display_id == 10,
                is_virtual_idd: false,
                is_seamless_sandbox: false,
                desktop_x,
                desktop_y: 0,
                width,
                height,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr_enabled: false,
            };
        let topology = |displays: Vec<DisplayDescriptor>| DisplayTopology {
            displays,
            privacy_blank_screen: false,
        };
        let monitor = |device_id: u64, left: i32, top: i32| LocalMonitorRect {
            device_id,
            left,
            top,
            right: left + 1920,
            bottom: top + 1080,
            work_left: left,
            work_top: top,
            work_right: left + 1920,
            work_bottom: top + 1040,
            is_primary: left == 0,
            os_monitor_index: None,
        };
        let report = |request_id: u64| DisplayMappingReport {
            request_id,
            entries: Vec::new(),
        };

        let mut tracker = DisplayStateTracker::default();
        let mut displays = vec![
            descriptor(10, 0, 1920, 1080),
            descriptor(20, 1920, 1920, 1080),
        ];
        let topo = topology(displays.clone());
        let monitors = vec![monitor(1, 0, 0), monitor(2, 1920, 0)];

        // The first observation establishes independent baselines without reporting a change.
        let delta = tracker.observe(Some(&topo), &monitors, None);
        assert_eq!(delta, DisplayStateDelta::default());
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (1, 1)
        );
        assert!(!tracker.report_is_valid(7));

        // A new report request id binds to the current remote/local generations.
        let receipt = report(7);
        let delta = tracker.observe(Some(&topo), &monitors, Some(&receipt));
        assert_eq!(
            delta,
            DisplayStateDelta {
                mapping_receipt_changed: true,
                ..Default::default()
            }
        );
        assert!(tracker.report_is_valid(7));
        assert!(!tracker.report_is_valid(8));

        // Re-observing the same state and same report id is not a new receipt.
        let delta = tracker.observe(Some(&topo), &monitors, Some(&receipt));
        assert_eq!(delta, DisplayStateDelta::default());
        assert!(tracker.report_is_valid(7));

        // A remote geometry change bumps only the remote generation and expires the report.
        displays[1].desktop_x = 2560;
        let changed_topo = topology(displays.clone());
        let delta = tracker.observe(Some(&changed_topo), &monitors, Some(&receipt));
        assert!(delta.remote_changed);
        assert!(!delta.local_changed);
        assert!(!delta.mapping_receipt_changed);
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (2, 1)
        );
        assert!(!tracker.report_is_valid(7));
        // Satellite placement and mapped IDs stay stable across remote-only layout swaps when
        // the non-sandbox display ID set is unchanged. Note `report(7)` had empty entries, so
        // test with a populated report separately below.
        assert!(tracker.retained_satellite_report.is_none());
        assert_eq!(tracker.retained_mapped_ids_for(&changed_topo), None);

        // A fresh report after the remote change binds to the new remote generation.
        let receipt_after_remote = report(8);
        let delta = tracker.observe(Some(&changed_topo), &monitors, Some(&receipt_after_remote));
        assert_eq!(
            delta,
            DisplayStateDelta {
                mapping_receipt_changed: true,
                ..Default::default()
            }
        );
        assert!(tracker.report_is_valid(8));
        assert!(!tracker.report_is_valid(7));

        // A local monitor move bumps only the local generation and expires the report.
        let moved_monitors = vec![monitor(1, 0, 0), monitor(2, 1920, 120)];
        let delta = tracker.observe(
            Some(&changed_topo),
            &moved_monitors,
            Some(&receipt_after_remote),
        );
        assert!(!delta.remote_changed);
        assert!(delta.local_changed);
        assert!(!delta.mapping_receipt_changed);
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (2, 2)
        );
        assert!(!tracker.report_is_valid(8));

        // Replacing a monitor with another physical display at the same rectangle also expires.
        let replaced_monitors = vec![monitor(1, 0, 0), monitor(3, 1920, 120)];
        let delta = tracker.observe(
            Some(&changed_topo),
            &replaced_monitors,
            Some(&receipt_after_remote),
        );
        assert!(delta.local_changed);
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (2, 3)
        );
        assert!(!tracker.report_is_valid(8));

        // A new report binds to the local-changed state; reordering remote displays or toggling
        // privacy_blank_screen is not a topology change and keeps the report valid.
        let receipt_after_local = report(9);
        let delta = tracker.observe(
            Some(&changed_topo),
            &replaced_monitors,
            Some(&receipt_after_local),
        );
        assert!(delta.mapping_receipt_changed);
        assert!(tracker.report_is_valid(9));
        let mut reordered = topology(displays.clone());
        reordered.displays.reverse();
        reordered.privacy_blank_screen = true;
        let delta = tracker.observe(
            Some(&reordered),
            &replaced_monitors,
            Some(&receipt_after_local),
        );
        assert_eq!(delta, DisplayStateDelta::default());
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (2, 3)
        );
        assert!(tracker.report_is_valid(9));

        // Removing local monitors clears the local fingerprint; reappearing after a baseline
        // bumps the local generation again and counts as a change.
        let delta = tracker.observe(Some(&reordered), &[], Some(&receipt_after_local));
        assert!(delta.local_changed);
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (2, 4)
        );
        assert!(!tracker.report_is_valid(9));
        let delta = tracker.observe(
            Some(&reordered),
            &replaced_monitors,
            Some(&receipt_after_local),
        );
        assert!(delta.local_changed);
        assert_eq!(
            (tracker.remote_generation, tracker.local_generation),
            (2, 5)
        );
    }

    #[test]
    fn retained_satellite_mapping_survives_remote_primary_swap_and_clears_on_local_or_id_change() {
        let descriptor = |display_id: u32, desktop_x: i32, is_primary: bool| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary,
            is_virtual_idd: display_id >= 100,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let topology = |displays: Vec<DisplayDescriptor>| DisplayTopology {
            displays,
            privacy_blank_screen: false,
        };
        let monitor = |device_id: u64, left: i32| LocalMonitorRect {
            device_id,
            left,
            top: 0,
            right: left + 1920,
            bottom: 1080,
            work_left: left,
            work_top: 0,
            work_right: left + 1920,
            work_bottom: 1040,
            is_primary: left == 0,
            os_monitor_index: None,
        };
        let spec = |idx: u32, x: i32, is_primary: bool| ClientMonitorSpec {
            display_index: idx,
            desktop_x: x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            is_primary,
        };
        let initial_displays = vec![
            descriptor(100, 0, true),
            descriptor(101, 1920, false),
            descriptor(0, 3840, false), // excluded physical monitor
        ];
        let initial_topo = topology(initial_displays.clone());
        let monitors = vec![monitor(1, 0), monitor(2, 1920)];
        let report = DisplayMappingReport {
            request_id: 21,
            entries: vec![
                DisplayMappingEntry {
                    display_index: 0,
                    requested: spec(0, 0, true),
                    applied: Some(initial_displays[0].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
                DisplayMappingEntry {
                    display_index: 1,
                    requested: spec(1, 1920, false),
                    applied: Some(initial_displays[1].clone()),
                    status: DisplayMappingStatus::Exact,
                    detail: String::new(),
                },
            ],
        };

        let mut tracker = DisplayStateTracker::default();
        let _ = tracker.observe(Some(&initial_topo), &monitors, Some(&report));
        assert!(tracker.report_is_valid(21));
        assert!(tracker.retained_satellite_report.is_some());
        assert_eq!(
            tracker.retained_mapped_ids_for(&initial_topo),
            Some(vec![100, 101])
        );

        // Remote-only primary swap keeps the exact same display ID set: receipt expires per
        // contract, while retained satellite report & mapped ID subset stay intact.
        let swapped_topo = topology(vec![
            descriptor(100, -1920, false),
            descriptor(101, 0, true),
            descriptor(0, 1920, false),
        ]);
        let delta = tracker.observe(Some(&swapped_topo), &monitors, Some(&report));
        assert!(delta.remote_changed);
        assert!(!delta.local_changed);
        assert!(!tracker.report_is_valid(21));
        assert!(tracker.retained_satellite_report.is_some());
        assert_eq!(
            tracker.retained_mapped_ids_for(&swapped_topo),
            Some(vec![100, 101])
        );

        // Local monitor move invalidates retained satellite placement immediately.
        let moved_monitors = vec![monitor(1, 0), monitor(2, -1920)];
        let delta_local = tracker.observe(Some(&swapped_topo), &moved_monitors, Some(&report));
        assert!(delta_local.local_changed);
        assert!(tracker.retained_satellite_report.is_none());
        assert_eq!(tracker.retained_mapped_ids_for(&swapped_topo), None);

        // Re-bind and verify removing a remote display also clears retained placement.
        let report2 = DisplayMappingReport {
            request_id: 22,
            ..report
        };
        let _ = tracker.observe(Some(&swapped_topo), &moved_monitors, Some(&report2));
        assert!(tracker.retained_satellite_report.is_some());
        let shrunk_topo = topology(vec![descriptor(100, 0, true)]);
        let delta_shrink = tracker.observe(Some(&shrunk_topo), &moved_monitors, Some(&report2));
        assert!(delta_shrink.remote_changed);
        assert!(tracker.retained_satellite_report.is_none());
        assert_eq!(tracker.retained_mapped_ids_for(&shrunk_topo), None);
    }

    #[test]
    fn local_monitor_move_resize_and_work_area_changes_only_expire_the_local_generation() {
        use crate::satellite_win::LocalMonitorRect;
        use prismadesk_proto::{DisplayMappingReport, DisplayTopology};

        let descriptor = |display_id: u32, desktop_x: i32| DisplayDescriptor {
            display_id,
            name: format!("DISPLAY{display_id}"),
            gpu_adapter_name: "test".into(),
            is_primary: display_id == 10,
            is_virtual_idd: false,
            is_seamless_sandbox: false,
            desktop_x,
            desktop_y: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            dpi_scale_percent: 100,
            hdr_enabled: false,
        };
        let topology = DisplayTopology {
            displays: vec![descriptor(10, 0), descriptor(20, 1920)],
            privacy_blank_screen: false,
        };
        let monitor =
            |device_id: u64, left: i32, top: i32, right: i32, bottom: i32, work_bottom: i32| {
                LocalMonitorRect {
                    device_id,
                    left,
                    top,
                    right,
                    bottom,
                    work_left: left,
                    work_top: top,
                    work_right: right,
                    work_bottom,
                    is_primary: left == 0,
                    os_monitor_index: None,
                }
            };
        let report = |request_id: u64| DisplayMappingReport {
            request_id,
            entries: Vec::new(),
        };
        let mut tracker = DisplayStateTracker::default();
        let baseline = vec![
            monitor(1, 0, 0, 1920, 1080, 1040),
            monitor(2, 1920, 0, 3840, 1080, 1040),
        ];
        assert_eq!(
            tracker.observe(Some(&topology), &baseline, None),
            DisplayStateDelta::default()
        );
        let first = report(11);
        let delta = tracker.observe(Some(&topology), &baseline, Some(&first));
        assert_eq!(
            delta,
            DisplayStateDelta {
                mapping_receipt_changed: true,
                ..Default::default()
            }
        );
        assert!(tracker.report_is_valid(11));

        // Moving a local monitor expires only local state and the bound mapping report.
        let moved = vec![
            monitor(1, 0, 0, 1920, 1080, 1040),
            monitor(2, 1920, 60, 3840, 1140, 1100),
        ];
        let delta = tracker.observe(Some(&topology), &moved, Some(&first));
        assert!(delta.local_changed && !delta.remote_changed && !delta.mapping_receipt_changed);
        assert!(!tracker.report_is_valid(11));

        // Resizing a local monitor after a fresh report does the same.
        let second = report(12);
        let delta = tracker.observe(Some(&topology), &moved, Some(&second));
        assert!(delta.mapping_receipt_changed);
        let resized = vec![
            monitor(1, 0, 0, 1920, 1080, 1040),
            monitor(2, 1920, 60, 4480, 1380, 1340),
        ];
        let delta = tracker.observe(Some(&topology), &resized, Some(&second));
        assert!(delta.local_changed && !delta.remote_changed && !delta.mapping_receipt_changed);
        assert!(!tracker.report_is_valid(12));

        // Changing only a work area (for example a taskbar) also expires only local state.
        let third = report(13);
        let delta = tracker.observe(Some(&topology), &resized, Some(&third));
        assert!(delta.mapping_receipt_changed);
        let work_area = vec![
            monitor(1, 0, 0, 1920, 1080, 1020),
            monitor(2, 1920, 60, 4480, 1380, 1340),
        ];
        let delta = tracker.observe(Some(&topology), &work_area, Some(&third));
        assert!(delta.local_changed && !delta.remote_changed && !delta.mapping_receipt_changed);
        assert!(!tracker.report_is_valid(13));
    }

    #[test]
    fn dxgi_identity_word_in_host_failure_is_not_explained_as_identity_or_password() {
        let detail = "Authentication rejected: host capture/encode failed: no DXGI output identity could be resolved: adapter lost";
        let rendered = describe_handshake_failure(detail);
        assert!(rendered.contains("宿主采集或编码失败"), "{rendered}");
        assert!(!rendered.contains("访问密码"), "{rendered}");
        assert!(!rendered.contains("身份校验异常"), "{rendered}");
        assert_eq!(
            connection_recovery::classify_failure(&rendered),
            connection_recovery::FailureClass::HostFailure,
            "rendered host-failure message must keep its classification for the UI"
        );
    }
}
