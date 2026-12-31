//! Controller-side WAN / Tailscale bandwidth budget calculation and closed-loop ABR.
//!
//! Translates the user's selected [`BandwidthProfile`] into an explicit net video encoder budget
//! targeting the configured physical upload rate (e.g. `20 Mbps ± 50%`, i.e. `10–30 Mbps`),
//! deducting uncompressed PCM audio when active and accounting for transport framing + FEC
//! overhead. Detects overlay/tunnel paths (such as Tailscale CGNAT `100.64.0.0/10`) and adjusts
//! smoothly on sustained queuing delay or loss without collapsing to a 2 Mbps floor or getting
//! permanently pinned by a shifted baseline RTT.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use prismadesk_client_core::{SessionStats, StreamControlSpec};
use prismadesk_proto::{EncodeQualityMode, TransportTier};

use super::Route;
use crate::config::{AppConfig, BandwidthProfile};

/// Uncompressed 48 kHz stereo 16-bit PCM bitrate plus small packetization overhead (~1.664 Mbps).
const PCM_AUDIO_RESERVE_KBPS: u32 = 1_664;
/// Wire overhead multiplier for tunnel/WAN paths (1180B MTU + 10% FEC + AEAD/UDP/WG headers).
const TUNNEL_OVERHEAD_FACTOR: f64 = 1.18;
/// Wire overhead multiplier for direct LAN/high-MTU paths (1400B MTU + 5% FEC + headers).
const DIRECT_OVERHEAD_FACTOR: f64 = 1.10;
/// Minimum net video bitrate floor (kbps) so control remains readable even under severe loss.
const MIN_NET_VIDEO_KBPS: u32 = 2_500;
/// Lower ABR scale bound (`52%` of target physical cap): keeps the `20 Mbps` tier strictly inside
/// the `±50%` band (`≥ 10.4 Mbps` physical total) instead of collapsing down to 2 Mbps per track.
pub(crate) const ABR_MIN_SCALE: f32 = 0.52;
/// Peak VBR headroom multiplier advertised alongside the average target (`+45%`, inside `+50%`).
pub(crate) const VBR_PEAK_HEADROOM_FACTOR: f64 = 1.45;
/// Minimum interval between automatic ABR updates (prevents oscillation; host applies bitrate
/// adjustments in-place via NVENC/VideoToolbox without rebuilding encoders).
const ABR_UPDATE_MIN_INTERVAL: Duration = Duration::from_millis(2_000);
/// Minimum interval between periodic link/ABR polls.
const ABR_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Interval after which `base_rtt_ms` slowly adapts toward sustained higher RTT (e.g. route shift)
/// so a permanent +35 ms routing change never pins ABR to the floor forever.
const BASE_RTT_DECAY_INTERVAL: Duration = Duration::from_secs(30);
/// Hysteresis thresholds for promoting a private-IP path (such as an unknown `10.x` corporate VPN)
/// to WAN mode after sustained high RTT, and demoting it back to LAN once RTT recovers.
const LAN_PROMOTE_WAN_RTT_MS: f64 = 35.0;
const LAN_DEMOTE_WAN_RTT_MS: f64 = 20.0;
const LAN_WAN_HYSTERESIS_TICKS: u32 = 3;

/// Returns the wire-to-net-video overhead multiplier for `is_wan`.
pub(crate) fn overhead_factor(is_wan: bool) -> f64 {
    if is_wan {
        TUNNEL_OVERHEAD_FACTOR
    } else {
        DIRECT_OVERHEAD_FACTOR
    }
}

/// Converts megabits per second (`Mbps`) to megabytes per second (`MB/s`).
pub(crate) fn mbps_to_mbytes_per_sec(mbps: f32) -> f32 {
    (mbps.max(0.0)) / 8.0
}

/// Estimates total physical wire upload (`Mbps`) from measured net video payload throughput,
/// audio state, and path overhead.
pub(crate) fn estimate_wire_mbps(net_video_mbps: f32, audio_enabled: bool, is_wan: bool) -> f32 {
    let video_wire = f64::from(net_video_mbps.max(0.0)) * overhead_factor(is_wan);
    let audio_wire = if audio_enabled {
        f64::from(PCM_AUDIO_RESERVE_KBPS) / 1_000.0
    } else {
        0.0
    };
    (video_wire + audio_wire) as f32
}

/// Returns the target `±50%` physical wire band `(min_mbps, max_mbps)` for `wire_budget_kbps`.
pub(crate) fn wire_band_mbps(wire_budget_kbps: u32) -> (f32, f32) {
    let target = wire_budget_kbps as f32 / 1_000.0;
    (target * 0.5, target * 1.5)
}

/// Returns `true` when `ip` is a private, loopback, or link-local LAN address and NOT a known
/// overlay/tunnel range (such as Tailscale CGNAT `100.64.0.0/10` or `fd7a:115c:a1e0::/48`).
fn is_private_lan_ip(ip: std::net::IpAddr) -> bool {
    if prismadesk_proto::is_overlay_or_tunnel_ip(ip) {
        return false;
    }
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_lan_ip(std::net::IpAddr::V4(v4));
            }
            v6.is_loopback() || v6.is_unicast_link_local() || v6.is_unique_local()
        }
    }
}

/// Resolves the remote peer IP, preferring the active transport endpoint reported by `stats`.
fn session_remote_ip(route: &Route, stats: &SessionStats) -> Option<std::net::IpAddr> {
    if let Ok(addr) = stats.remote_endpoint.parse::<SocketAddr>() {
        return Some(addr.ip());
    }
    if let Route::Lan { addr, .. } = route {
        return Some(addr.ip());
    }
    None
}

/// Returns `true` when the active session traverses Tailscale/overlay, hole-punch, relay, or a
/// non-private WAN-latency link (`rtt_ms >= 12.0`). Direct private-LAN sessions are never
/// downgraded solely due to initial handshake RTT or a transient Wi-Fi spike.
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
    if session_remote_ip(route, stats).is_some_and(is_private_lan_ip) {
        return false;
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
        BandwidthProfile::Custom => {
            Some(u32::from(cfg.remote_bandwidth_cap_mbps.clamp(3, 300)) * 1_000)
        }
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

    let scale = f64::from(abr_scale.clamp(ABR_MIN_SCALE, 1.0));
    let scaled_wire = (f64::from(wire_budget_kbps) * scale).round() as u32;
    let audio_kbps = if audio_enabled {
        PCM_AUDIO_RESERVE_KBPS
    } else {
        0
    };
    let factor = overhead_factor(is_wan);
    let net_video_kbps = (((scaled_wire.saturating_sub(audio_kbps)) as f64 / factor).round()
        as u32)
        .max(MIN_NET_VIDEO_KBPS);

    // Performance-oriented FPS ceilings: never hard-lock 20M Auto to 60 fps (allow up to 120 fps
    // for crisp motion), keep 10M saver up to 60 fps, and honor explicit operator presets up to
    // 360 fps.
    let target_fps = if wire_budget_kbps <= 10_000 {
        cfg.max_fps.clamp(15, 60)
    } else if cfg.bandwidth_profile == BandwidthProfile::Auto && is_wan {
        cfg.max_fps.clamp(15, 120)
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
    pub wire_min_mbps: Option<f32>,
    pub wire_max_mbps: Option<f32>,
    pub abr_scale: f32,
    pub effective_video_kbps: u32,
    pub peak_video_kbps: u32,
    pub target_fps: u16,
    pub prefer_yuv420: bool,
}

/// Closed-loop RTT-gradient and packet-loss adaptive bitrate controller.
#[derive(Debug)]
pub(crate) struct WanAbrController {
    abr_scale: f32,
    base_rtt_ms: Option<f64>,
    smoothed_rtt_ms: Option<f64>,
    last_base_decay_at: Option<Instant>,
    last_nacks: u64,
    last_rfi: u64,
    congested_ticks: u32,
    stable_ticks: u32,
    last_poll_at: Option<Instant>,
    last_sent_at: Option<Instant>,
    last_sent_spec: Option<StreamControlSpec>,
    last_is_wan: bool,
    lan_high_rtt_ticks: u32,
    lan_low_rtt_ticks: u32,
    lan_promoted_wan: bool,
}

impl Default for WanAbrController {
    fn default() -> Self {
        Self {
            abr_scale: 1.0,
            base_rtt_ms: None,
            smoothed_rtt_ms: None,
            last_base_decay_at: None,
            last_nacks: 0,
            last_rfi: 0,
            congested_ticks: 0,
            stable_ticks: 0,
            last_poll_at: None,
            last_sent_at: None,
            last_sent_spec: None,
            last_is_wan: false,
            lan_high_rtt_ticks: 0,
            lan_low_rtt_ticks: 0,
            lan_promoted_wan: false,
        }
    }
}

impl WanAbrController {
    /// Returns the latest computed display snapshot without mutating controller state.
    pub(crate) fn status_snapshot(
        &self,
        cfg: &AppConfig,
        audio_enabled: bool,
    ) -> BandwidthStatusSnapshot {
        let spec =
            compute_stream_control_spec(cfg, self.last_is_wan, audio_enabled, self.abr_scale);
        let wire_budget_kbps = resolve_wire_budget_kbps(cfg, self.last_is_wan);
        let (wire_min_mbps, wire_max_mbps) = match wire_budget_kbps {
            Some(kbps) => {
                let (lo, hi) = wire_band_mbps(kbps);
                (Some(lo), Some(hi))
            }
            None => (None, None),
        };
        let peak_video_kbps = if spec.max_total_bitrate_kbps > 0 {
            (f64::from(spec.max_total_bitrate_kbps) * VBR_PEAK_HEADROOM_FACTOR).round() as u32
        } else {
            0
        };
        BandwidthStatusSnapshot {
            is_wan: self.last_is_wan,
            wire_budget_kbps,
            wire_min_mbps,
            wire_max_mbps,
            abr_scale: self.abr_scale,
            effective_video_kbps: spec.max_total_bitrate_kbps,
            peak_video_kbps,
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
        let base_is_wan = is_wan_or_tunnel_session(route, stats);
        let is_wan;

        if !force {
            if self
                .last_poll_at
                .is_some_and(|at| now.saturating_duration_since(at) < ABR_POLL_INTERVAL)
            {
                return None;
            }
            self.last_poll_at = Some(now);

            let rtt = stats.rtt_ms;
            let smoothed = if rtt > 0.0 {
                let s = self
                    .smoothed_rtt_ms
                    .map_or(rtt, |prev| prev * 0.65 + rtt * 0.35);
                self.smoothed_rtt_ms = Some(s);
                Some(s)
            } else {
                None
            };

            let prev_promoted = self.lan_promoted_wan;
            if !base_is_wan {
                if let Some(s) = smoothed {
                    if s >= LAN_PROMOTE_WAN_RTT_MS {
                        self.lan_high_rtt_ticks = self.lan_high_rtt_ticks.saturating_add(1);
                        self.lan_low_rtt_ticks = 0;
                        if self.lan_high_rtt_ticks >= LAN_WAN_HYSTERESIS_TICKS {
                            self.lan_promoted_wan = true;
                        }
                    } else if self.lan_promoted_wan && s < LAN_DEMOTE_WAN_RTT_MS {
                        self.lan_low_rtt_ticks = self.lan_low_rtt_ticks.saturating_add(1);
                        self.lan_high_rtt_ticks = 0;
                        if self.lan_low_rtt_ticks >= LAN_WAN_HYSTERESIS_TICKS {
                            self.lan_promoted_wan = false;
                        }
                    } else {
                        self.lan_high_rtt_ticks = 0;
                        self.lan_low_rtt_ticks = 0;
                    }
                }
            } else {
                self.lan_high_rtt_ticks = 0;
                self.lan_low_rtt_ticks = 0;
                self.lan_promoted_wan = false;
            }

            is_wan = base_is_wan || self.lan_promoted_wan;
            self.last_is_wan = is_wan;

            if !prev_promoted && self.lan_promoted_wan {
                // Re-anchor ABR baseline when a sustained high-RTT private-IP path promotes to WAN.
                self.abr_scale = 1.0;
                self.base_rtt_ms = smoothed;
                self.last_base_decay_at = Some(now);
                self.congested_ticks = 0;
                self.stable_ticks = 0;
                self.last_nacks = stats.nacks_sent;
                self.last_rfi = stats.rfi_sent;
            } else if resolve_wire_budget_kbps(cfg, is_wan).is_some() {
                let delta_nacks = stats.nacks_sent.saturating_sub(self.last_nacks);
                let delta_rfi = stats.rfi_sent.saturating_sub(self.last_rfi);
                self.last_nacks = stats.nacks_sent;
                self.last_rfi = stats.rfi_sent;

                let severe_loss = delta_rfi >= 2 || delta_nacks >= 16;
                if let Some(smoothed) = smoothed {
                    let mut base = self.base_rtt_ms.map_or(rtt, |b| b.min(rtt));
                    if self.last_base_decay_at.is_some_and(|at| {
                        now.saturating_duration_since(at) >= BASE_RTT_DECAY_INTERVAL
                    }) {
                        if !severe_loss && delta_rfi == 0 && delta_nacks <= 3 {
                            base = base * 0.95 + smoothed * 0.05;
                        }
                        self.last_base_decay_at = Some(now);
                    } else if self.last_base_decay_at.is_none() {
                        self.last_base_decay_at = Some(now);
                    }
                    self.base_rtt_ms = Some(base);

                    let queue_delay = (smoothed - base).max(0.0);
                    if severe_loss {
                        self.abr_scale = (self.abr_scale * 0.88).max(ABR_MIN_SCALE);
                        self.congested_ticks = 0;
                        self.stable_ticks = 0;
                    } else if queue_delay > 45.0 {
                        self.congested_ticks = self.congested_ticks.saturating_add(1);
                        self.stable_ticks = 0;
                        if self.congested_ticks >= 2 {
                            self.abr_scale = (self.abr_scale * 0.88).max(ABR_MIN_SCALE);
                            self.congested_ticks = 0;
                        }
                    } else if queue_delay <= 20.0 && delta_rfi == 0 && delta_nacks <= 3 {
                        self.congested_ticks = 0;
                        self.stable_ticks = self.stable_ticks.saturating_add(1);
                        if self.stable_ticks >= 2 {
                            self.abr_scale = (self.abr_scale + 0.10).min(1.0);
                            self.stable_ticks = 0;
                        }
                    } else {
                        self.congested_ticks = 0;
                        self.stable_ticks = 0;
                    }
                } else if severe_loss {
                    self.abr_scale = (self.abr_scale * 0.88).max(ABR_MIN_SCALE);
                    self.congested_ticks = 0;
                    self.stable_ticks = 0;
                }
            } else {
                self.abr_scale = 1.0;
                self.congested_ticks = 0;
                self.stable_ticks = 0;
                self.last_nacks = stats.nacks_sent;
                self.last_rfi = stats.rfi_sent;
            }
        } else {
            // Reset ABR ceiling and private-LAN hysteresis on explicit operator/connect refresh so
            // cold handshake RTT never downgrades a physical LAN link.
            self.abr_scale = 1.0;
            self.congested_ticks = 0;
            self.stable_ticks = 0;
            self.base_rtt_ms = None;
            self.smoothed_rtt_ms = None;
            self.last_base_decay_at = Some(now);
            self.last_nacks = stats.nacks_sent;
            self.last_rfi = stats.rfi_sent;
            self.last_poll_at = Some(now);
            self.lan_high_rtt_ticks = 0;
            self.lan_low_rtt_ticks = 0;
            self.lan_promoted_wan = false;
            is_wan = base_is_wan;
            self.last_is_wan = is_wan;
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
                    } else if prev.max_total_bitrate_kbps == 0 || next.max_total_bitrate_kbps == 0 {
                        true
                    } else {
                        let cooldown_ok = self.last_sent_at.is_none_or(|at| {
                            now.saturating_duration_since(at) >= ABR_UPDATE_MIN_INTERVAL
                        });
                        let delta = prev
                            .max_total_bitrate_kbps
                            .abs_diff(next.max_total_bitrate_kbps);
                        let reached_full_recovery = self.abr_scale >= 1.0
                            && prev.max_total_bitrate_kbps < next.max_total_bitrate_kbps;
                        cooldown_ok
                            && (reached_full_recovery
                                || u64::from(delta) * 100
                                    >= u64::from(prev.max_total_bitrate_kbps) * 10)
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

    fn public_direct_route() -> Route {
        Route::Lan {
            addr: "203.0.113.50:21121".parse().unwrap(),
            host_device_id: "wan-host".into(),
            host_pubkey_x25519: None,
        }
    }

    #[test]
    fn tailscale_and_wan_detection_and_20m_plus_minus_50_percent_budget_math() {
        let mut stats = SessionStats::default();
        assert!(is_wan_or_tunnel_session(&tailscale_route(), &stats));
        assert!(!is_wan_or_tunnel_session(&lan_route(), &stats));

        // Direct private LAN (including IPv4-mapped IPv6) stays LAN even with high handshake RTT.
        stats.rtt_ms = 18.0;
        assert!(!is_wan_or_tunnel_session(&lan_route(), &stats));
        let mut mapped_lan_stats = SessionStats {
            remote_endpoint: "[::ffff:192.168.2.42]:21129".into(),
            rtt_ms: 358.0,
            ..SessionStats::default()
        };
        assert!(!is_wan_or_tunnel_session(&lan_route(), &mapped_lan_stats));
        mapped_lan_stats.is_relayed = true;
        assert!(is_wan_or_tunnel_session(&lan_route(), &mapped_lan_stats));

        // Public direct IP still classifies as WAN immediately once RTT >= 12 ms.
        assert!(is_wan_or_tunnel_session(&public_direct_route(), &stats));

        let mut cfg = AppConfig::default();
        assert_eq!(cfg.bandwidth_profile, BandwidthProfile::Auto);
        let wan_audio = compute_stream_control_spec(&cfg, true, true, 1.0);
        // (20_000 - 1_664) / 1.18 = 15_539 kbps net video (~20 Mbps physical upload).
        assert_eq!(wan_audio.max_total_bitrate_kbps, 15_539);
        assert_eq!(wan_audio.target_fps, 120);
        assert!(wan_audio.prefer_yuv420);
        assert_eq!(wan_audio.quality_mode, EncodeQualityMode::AdaptiveWan);

        let wan_muted = compute_stream_control_spec(&cfg, true, false, 1.0);
        // 20_000 / 1.18 = 16_949 kbps net video (~20 Mbps physical upload).
        assert_eq!(wan_muted.max_total_bitrate_kbps, 16_949);

        // ABR floor stays strictly inside the -50% band (>= 10 Mbps physical, never 2 Mbps).
        let wan_floor = compute_stream_control_spec(&cfg, true, true, 0.1);
        assert!(
            wan_floor.max_total_bitrate_kbps >= 7_300,
            "20M ABR floor must keep >= 7.3 Mbps net video (~10.4 Mbps wire), got {}",
            wan_floor.max_total_bitrate_kbps
        );
        let (lo, hi) = wire_band_mbps(20_000);
        assert_eq!((lo, hi), (10.0, 30.0));
        assert!((mbps_to_mbytes_per_sec(20.0) - 2.5).abs() < 1e-5);
        assert!(
            (estimate_wire_mbps(15.539, true, true) - 20.0).abs() < 0.05,
            "estimated wire rate should match the 20 Mbps budget"
        );

        // Low manual FPS is respected even in Auto WAN mode.
        cfg.max_fps = 30;
        assert_eq!(
            compute_stream_control_spec(&cfg, true, true, 1.0).target_fps,
            30
        );

        // Explicit 20M preset unlocks up to 360 fps for performance-tier monitors.
        cfg.bandwidth_profile = BandwidthProfile::Wan20M;
        cfg.max_fps = 240;
        assert_eq!(
            compute_stream_control_spec(&cfg, true, true, 1.0).target_fps,
            240
        );

        // Physical LAN under Auto remains unconstrained.
        cfg.bandwidth_profile = BandwidthProfile::Auto;
        cfg.max_fps = 160;
        let lan = compute_stream_control_spec(&cfg, false, true, 1.0);
        assert_eq!(lan.max_total_bitrate_kbps, 0);
        assert_eq!(lan.target_fps, 160);
        assert!(!lan.prefer_yuv420);
    }

    #[test]
    fn abr_ignores_transient_single_spike_backs_off_within_50_percent_and_recovers() {
        let cfg = AppConfig::default();
        let route = tailscale_route();
        let mut stats = SessionStats {
            rtt_ms: 25.0,
            ..SessionStats::default()
        };
        let mut abr = WanAbrController::default();
        let t0 = Instant::now();

        let initial = abr.evaluate(&cfg, &route, &stats, true, t0, true).unwrap();
        assert_eq!(initial.max_total_bitrate_kbps, 15_539);

        // A single isolated RFI or small NACK burst must not collapse bitrate.
        stats.rfi_sent = 1;
        stats.nacks_sent = 5;
        assert!(
            abr.evaluate(
                &cfg,
                &route,
                &stats,
                true,
                t0 + Duration::from_secs(2),
                false
            )
            .is_none(),
            "single transient RFI / 5 NACKs must not trigger immediate backoff"
        );

        // Sustained severe loss steps down smoothly and stays strictly >= 52% scale.
        let mut t = t0 + Duration::from_secs(3);
        let mut last_spec = initial;
        for step in 1..=10 {
            stats.rfi_sent = 1 + step * 2;
            if let Some(spec) = abr.evaluate(&cfg, &route, &stats, true, t, false) {
                last_spec = spec;
            }
            t += Duration::from_secs(2);
        }
        assert!(last_spec.max_total_bitrate_kbps < initial.max_total_bitrate_kbps);
        assert!(
            last_spec.max_total_bitrate_kbps >= 7_300,
            "ABR must never drop below -50% band floor, got {} kbps",
            last_spec.max_total_bitrate_kbps
        );

        // Sustained low queue delay recovers bitrate smoothly back up.
        stats.rtt_ms = 26.0;
        let mut recovered = last_spec;
        for _ in 0..12 {
            if let Some(spec) = abr.evaluate(&cfg, &route, &stats, true, t, false) {
                recovered = spec;
            }
            t += Duration::from_secs(1);
        }
        assert_eq!(
            recovered.max_total_bitrate_kbps, initial.max_total_bitrate_kbps,
            "expected ABR recovery all the way back to the 20 Mbps target"
        );
    }

    #[test]
    fn private_lan_ignores_cold_handshake_rtt_and_only_promotes_on_sustained_vpn_latency() {
        let cfg = AppConfig::default();
        let route = Route::Lan {
            addr: "192.168.2.42:21129".parse().unwrap(),
            host_device_id: "pc-host".into(),
            host_pubkey_x25519: None,
        };
        let mut stats = SessionStats {
            remote_endpoint: "[::ffff:192.168.2.42]:21129".into(),
            active_tier: Some(TransportTier::LanDirect),
            rtt_ms: 358.0,
            ..SessionStats::default()
        };
        let mut abr = WanAbrController::default();
        let t0 = Instant::now();

        // Cold connect with 358 ms handshake RTT must keep unconstrained 4:4:4 160 fps LAN mode.
        let initial = abr.evaluate(&cfg, &route, &stats, true, t0, true).unwrap();
        assert_eq!(initial.max_total_bitrate_kbps, 0);
        assert_eq!(initial.target_fps, 160);
        assert!(!initial.prefer_yuv420);
        assert!(!abr.status_snapshot(&cfg, true).is_wan);

        // First two sustained 45 ms samples must not flip yet.
        stats.rtt_ms = 45.0;
        assert!(
            abr.evaluate(&cfg, &route, &stats, true, t0 + Duration::from_secs(1), false)
                .is_none()
        );
        assert!(
            abr.evaluate(&cfg, &route, &stats, true, t0 + Duration::from_secs(2), false)
                .is_none()
        );
        assert!(!abr.status_snapshot(&cfg, true).is_wan);

        // Third consecutive sustained high-RTT sample promotes to WAN (e.g. unknown 10.x VPN).
        let promoted = abr
            .evaluate(&cfg, &route, &stats, true, t0 + Duration::from_secs(3), false)
            .expect("sustained 45 ms on private IP should promote to WAN");
        assert!(abr.status_snapshot(&cfg, true).is_wan);
        assert!(promoted.prefer_yuv420);
        assert_eq!(promoted.max_total_bitrate_kbps, 15_539);
        assert_eq!(promoted.target_fps, 120);

        // Returning to healthy LAN latency demotes smoothly back to unconstrained LAN.
        stats.rtt_ms = 1.0;
        let mut demoted = None;
        for step in 4..=12 {
            if let Some(spec) =
                abr.evaluate(&cfg, &route, &stats, true, t0 + Duration::from_secs(step), false)
            {
                demoted = Some(spec);
                break;
            }
        }
        let demoted = demoted.expect("sustained low RTT should demote back to LAN");
        assert!(!abr.status_snapshot(&cfg, true).is_wan);
        assert_eq!(demoted.max_total_bitrate_kbps, 0);
        assert_eq!(demoted.target_fps, 160);
        assert!(!demoted.prefer_yuv420);
    }
}
