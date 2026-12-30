//! Controller-side WAN / Tailscale bandwidth budget calculation and closed-loop ABR.
//!
//! Translates the user's selected [`BandwidthProfile`] into an explicit net video encoder budget
//! (deducting uncompressed PCM audio and accounting for wire + 10% FEC framing overhead so the
//! total physical upload stays within the configured Mbps cap), detects overlay/tunnel paths
//! (such as Tailscale CGNAT `100.64.0.0/10`), and backs off smoothly when queuing RTT or packet
//! loss spikes.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use prismadesk_client_core::{SessionStats, StreamControlSpec};
use prismadesk_proto::{EncodeQualityMode, TransportTier};

use super::Route;
use crate::config::{AppConfig, BandwidthProfile};

/// Uncompressed 48 kHz stereo 16-bit PCM bitrate plus small packetization overhead (~1.664 Mbps).
const PCM_AUDIO_RESERVE_KBPS: u32 = 1_664;
/// Wire overhead multiplier covering ChaCha20-Poly1305/UDP/IP headers plus 10% tunnel FEC.
const WIRE_AND_FEC_OVERHEAD_FACTOR: f64 = 1.24;
/// Minimum net video bitrate floor (kbps) so control remains readable even under severe loss.
const MIN_NET_VIDEO_KBPS: u32 = 2_000;
/// Minimum interval between automatic ABR updates (prevents encoder reconfiguration oscillation).
const ABR_UPDATE_MIN_INTERVAL: Duration = Duration::from_millis(1_500);
/// Minimum interval between periodic link/ABR polls.
const ABR_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Returns `true` when the active session traverses Tailscale/overlay, hole-punch, relay, or a
/// WAN-latency link (`rtt_ms >= 12.0`).
pub(crate) fn is_wan_or_tunnel_session(route: &Route, stats: &SessionStats) -> bool {
    if let Route::Lan { addr, .. } = route
        && prismadesk_proto::is_overlay_or_tunnel_ip(addr.ip())
    {
        return true;
    }
    if let Ok(addr) = stats.remote_endpoint.parse::<SocketAddr>()
        && prismadesk_proto::is_overlay_or_tunnel_ip(addr.ip())
    {
        return true;
    }
    if stats.is_relayed {
        return true;
    }
    if matches!(
        stats.active_tier,
        Some(
            TransportTier::Ipv4HolePunch
                | TransportTier::UpnpMapped
                | TransportTier::RelayUdp
                | TransportTier::RelayTls443
        )
    ) {
        return true;
    }
    stats.rtt_ms >= 12.0
}

/// Resolves the total physical wire budget in kbps (`None` = unconstrained LAN default).
pub(crate) fn resolve_wire_budget_kbps(cfg: &AppConfig, is_wan: bool) -> Option<u32> {
    match cfg.bandwidth_profile {
        BandwidthProfile::Auto => is_wan.then_some(20_000),
        BandwidthProfile::Saver10M => Some(10_000),
        BandwidthProfile::Wan20M => Some(20_000),
        BandwidthProfile::Hd35M => Some(35_000),
        BandwidthProfile::Custom => Some(u32::from(cfg.remote_bandwidth_cap_mbps.clamp(3, 300)) * 1_000),
        BandwidthProfile::LanUnlimited => None,
    }
}

/// Computes the exact encoder budget, FPS cap, and chroma preference to send to the host.
pub(crate) fn compute_stream_control_spec(
    cfg: &AppConfig,
    is_wan: bool,
    audio_enabled: bool,
    abr_scale: f32,
) -> StreamControlSpec {
    let Some(wire_budget_kbps) = resolve_wire_budget_kbps(cfg, is_wan) else {
        return StreamControlSpec {
            max_total_bitrate_kbps: 0,
            target_fps: cfg.max_fps.clamp(15, 360),
            quality_mode: cfg.quality_mode(),
            prefer_yuv420: false,
        };
    };

    let scale = f64::from(abr_scale.clamp(0.35, 1.0));
    let scaled_wire = (f64::from(wire_budget_kbps) * scale).round() as u32;
    let audio_kbps = if audio_enabled {
        PCM_AUDIO_RESERVE_KBPS
    } else {
        0
    };
    let net_video_kbps = (((scaled_wire.saturating_sub(audio_kbps)) as f64
        / WIRE_AND_FEC_OVERHEAD_FACTOR)
        .round() as u32)
        .max(MIN_NET_VIDEO_KBPS);

    let target_fps = if cfg.bandwidth_profile == BandwidthProfile::Auto && is_wan {
        if wire_budget_kbps <= 10_000 {
            cfg.max_fps.clamp(15, 45)
        } else {
            cfg.max_fps.clamp(15, 60)
        }
    } else if wire_budget_kbps <= 10_000 {
        cfg.max_fps.clamp(15, 45)
    } else {
        cfg.max_fps.clamp(15, 360)
    };

    let prefer_yuv420 = cfg.wan_prefer_yuv420;
    let quality_mode = if prefer_yuv420 {
        EncodeQualityMode::AdaptiveWan
    } else {
        EncodeQualityMode::VisualLossless444
    };

    StreamControlSpec {
        max_total_bitrate_kbps: net_video_kbps,
        target_fps,
        quality_mode,
        prefer_yuv420,
    }
}

/// Snapshot shown inside the live bandwidth popover.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BandwidthStatusSnapshot {
    pub is_wan: bool,
    pub wire_budget_kbps: Option<u32>,
    pub abr_scale: f32,
    pub effective_video_kbps: u32,
    pub target_fps: u16,
    pub prefer_yuv420: bool,
}

/// Closed-loop RTT-gradient and packet-loss adaptive bitrate controller.
#[derive(Debug)]
pub(crate) struct WanAbrController {
    abr_scale: f32,
    base_rtt_ms: Option<f64>,
    last_nacks: u64,
    last_rfi: u64,
    stable_ticks: u32,
    last_poll_at: Option<Instant>,
    last_sent_at: Option<Instant>,
    last_sent_spec: Option<StreamControlSpec>,
    last_is_wan: bool,
}

impl Default for WanAbrController {
    fn default() -> Self {
        Self {
            abr_scale: 1.0,
            base_rtt_ms: None,
            last_nacks: 0,
            last_rfi: 0,
            stable_ticks: 0,
            last_poll_at: None,
            last_sent_at: None,
            last_sent_spec: None,
            last_is_wan: false,
        }
    }
}

impl WanAbrController {
    /// Returns the latest computed display snapshot without mutating controller state.
    pub(crate) fn status_snapshot(&self, cfg: &AppConfig, audio_enabled: bool) -> BandwidthStatusSnapshot {
        let spec = compute_stream_control_spec(cfg, self.last_is_wan, audio_enabled, self.abr_scale);
        BandwidthStatusSnapshot {
            is_wan: self.last_is_wan,
            wire_budget_kbps: resolve_wire_budget_kbps(cfg, self.last_is_wan),
            abr_scale: self.abr_scale,
            effective_video_kbps: spec.max_total_bitrate_kbps,
            target_fps: spec.target_fps,
            prefer_yuv420: spec.prefer_yuv420,
        }
    }

    /// Evaluates current config, route classification, and telemetry; returns `Some(spec)` only
    /// when a new `StreamControlSpec` should be transmitted to the host.
    pub(crate) fn evaluate(
        &mut self,
        cfg: &AppConfig,
        route: &Route,
        stats: &SessionStats,
        audio_enabled: bool,
        now: Instant,
        force: bool,
    ) -> Option<StreamControlSpec> {
        let is_wan = is_wan_or_tunnel_session(route, stats);
        self.last_is_wan = is_wan;

        if !force {
            if self
                .last_poll_at
                .is_some_and(|at| now.saturating_duration_since(at) < ABR_POLL_INTERVAL)
            {
                return None;
            }
            self.last_poll_at = Some(now);

            if resolve_wire_budget_kbps(cfg, is_wan).is_some() {
                let delta_nacks = stats.nacks_sent.saturating_sub(self.last_nacks);
                let delta_rfi = stats.rfi_sent.saturating_sub(self.last_rfi);
                self.last_nacks = stats.nacks_sent;
                self.last_rfi = stats.rfi_sent;

                let rtt = stats.rtt_ms;
                if rtt > 0.0 {
                    let base = self.base_rtt_ms.map_or(rtt, |b| b.min(rtt));
                    self.base_rtt_ms = Some(base);
                    let queue_delay = rtt - base;
                    if queue_delay > 30.0 || delta_rfi >= 1 || delta_nacks >= 6 {
                        self.abr_scale = (self.abr_scale * 0.80).max(0.35);
                        self.stable_ticks = 0;
                    } else if queue_delay <= 12.0 && delta_rfi == 0 && delta_nacks <= 1 {
                        self.stable_ticks = self.stable_ticks.saturating_add(1);
                        if self.stable_ticks >= 3 {
                            self.abr_scale = (self.abr_scale + 0.08).min(1.0);
                            self.stable_ticks = 0;
                        }
                    } else {
                        self.stable_ticks = 0;
                    }
                } else if delta_rfi >= 1 || delta_nacks >= 6 {
                    self.abr_scale = (self.abr_scale * 0.80).max(0.35);
                    self.stable_ticks = 0;
                }
            } else {
                self.abr_scale = 1.0;
                self.stable_ticks = 0;
                self.last_nacks = stats.nacks_sent;
                self.last_rfi = stats.rfi_sent;
            }
        } else {
            // Reset ABR ceiling on explicit operator profile/audio changes so the new cap takes
            // effect immediately rather than staying pinned to an earlier congested scale.
            self.abr_scale = 1.0;
            self.stable_ticks = 0;
            self.last_nacks = stats.nacks_sent;
            self.last_rfi = stats.rfi_sent;
            self.last_poll_at = Some(now);
        }

        let next = compute_stream_control_spec(cfg, is_wan, audio_enabled, self.abr_scale);
        let should_send = if force {
            true
        } else {
            match self.last_sent_spec {
                None => true,
                Some(prev) => {
                    let mode_changed = prev.quality_mode != next.quality_mode
                        || prev.prefer_yuv420 != next.prefer_yuv420
                        || prev.target_fps != next.target_fps;
                    if mode_changed {
                        true
                    } else if prev.max_total_bitrate_kbps == next.max_total_bitrate_kbps {
                        false
                    } else if prev.max_total_bitrate_kbps == 0 || next.max_total_bitrate_kbps == 0
                    {
                        true
                    } else {
                        let cooldown_ok = self.last_sent_at.is_none_or(|at| {
                            now.saturating_duration_since(at) >= ABR_UPDATE_MIN_INTERVAL
                        });
                        let delta = prev
                            .max_total_bitrate_kbps
                            .abs_diff(next.max_total_bitrate_kbps);
                        cooldown_ok && u64::from(delta) * 100 >= u64::from(prev.max_total_bitrate_kbps) * 15
                    }
                }
            }
        };

        if should_send {
            self.last_sent_spec = Some(next);
            self.last_sent_at = Some(now);
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tailscale_route() -> Route {
        Route::Lan {
            addr: "100.101.102.103:21121".parse().unwrap(),
            host_device_id: "win-host".into(),
            host_pubkey_x25519: None,
        }
    }

    fn lan_route() -> Route {
        Route::Lan {
            addr: "192.168.1.50:21121".parse().unwrap(),
            host_device_id: "win-host".into(),
            host_pubkey_x25519: None,
        }
    }

    #[test]
    fn tailscale_and_wan_detection_and_20m_budget_math() {
        let mut stats = SessionStats::default();
        assert!(is_wan_or_tunnel_session(&tailscale_route(), &stats));
        assert!(!is_wan_or_tunnel_session(&lan_route(), &stats));

        stats.rtt_ms = 18.0;
        assert!(is_wan_or_tunnel_session(&lan_route(), &stats));

        let mut cfg = AppConfig::default();
        assert_eq!(cfg.bandwidth_profile, BandwidthProfile::Auto);
        let wan_audio = compute_stream_control_spec(&cfg, true, true, 1.0);
        assert_eq!(wan_audio.max_total_bitrate_kbps, 14_787);
        assert_eq!(wan_audio.target_fps, 60);
        assert!(wan_audio.prefer_yuv420);
        assert_eq!(wan_audio.quality_mode, EncodeQualityMode::AdaptiveWan);

        let wan_muted = compute_stream_control_spec(&cfg, true, false, 1.0);
        assert_eq!(wan_muted.max_total_bitrate_kbps, 16_129);

        // Low manual FPS is respected even in Auto WAN mode.
        cfg.max_fps = 30;
        assert_eq!(compute_stream_control_spec(&cfg, true, true, 1.0).target_fps, 30);

        // Physical LAN under Auto remains unconstrained.
        cfg.max_fps = 160;
        let lan = compute_stream_control_spec(&cfg, false, true, 1.0);
        assert_eq!(lan.max_total_bitrate_kbps, 0);
        assert_eq!(lan.target_fps, 160);
        assert!(!lan.prefer_yuv420);
    }

    #[test]
    fn abr_backs_off_on_queue_delay_or_rfi_and_recovers_after_stability() {
        let cfg = AppConfig::default();
        let route = tailscale_route();
        let mut stats = SessionStats {
            rtt_ms: 25.0,
            ..SessionStats::default()
        };
        let mut abr = WanAbrController::default();
        let t0 = Instant::now();

        let initial = abr.evaluate(&cfg, &route, &stats, true, t0, true).unwrap();
        assert_eq!(initial.max_total_bitrate_kbps, 14_787);

        // Spike RTT by +45 ms and add 1 RFI -> immediate >=15% step-down once cooldown elapses.
        stats.rtt_ms = 70.0;
        stats.rfi_sent = 1;
        let backed_off = abr
            .evaluate(&cfg, &route, &stats, true, t0 + Duration::from_secs(2), false)
            .expect("ABR backs off on congestion");
        assert!(backed_off.max_total_bitrate_kbps < initial.max_total_bitrate_kbps);

        // Sustained low queue delay recovers bitrate upward.
        stats.rtt_ms = 27.0;
        let mut t = t0 + Duration::from_secs(3);
        let mut recovered = None;
        for _ in 0..8 {
            if let Some(spec) = abr.evaluate(&cfg, &route, &stats, true, t, false) {
                recovered = Some(spec);
            }
            t += Duration::from_secs(1);
        }
        assert!(
            recovered.is_some_and(|s| s.max_total_bitrate_kbps > backed_off.max_total_bitrate_kbps),
            "expected ABR recovery after stable RTT ticks"
        );
    }
}
