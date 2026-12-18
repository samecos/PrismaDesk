//! Session-clock rebasing for audio capturers recreated by mute transitions.

/// Maps each capturer generation onto the monotonic session timeline.
///
/// The first non-zero capturer timestamp is anchored at the current session PTS, or immediately
/// after the previous generation's last PTS when that is later. Later packets keep their original
/// relative spacing. The last emitted PTS survives restarts so a new capturer cannot make the
/// outgoing audio timeline move backwards.
pub(super) struct AudioPtsRebaser {
    capture_origin_pts_us: Option<u64>,
    session_origin_pts_us: u64,
    last_pts_us: Option<u64>,
    generation: u32,
}

impl Default for AudioPtsRebaser {
    fn default() -> Self {
        Self {
            capture_origin_pts_us: None,
            session_origin_pts_us: 0,
            last_pts_us: None,
            // The capturer created with the backend is already the first generation.
            generation: 1,
        }
    }
}

impl AudioPtsRebaser {
    /// Starts a new capturer generation without clearing the session monotonicity guard.
    pub(super) fn restart(&mut self) {
        self.capture_origin_pts_us = None;
        self.generation = self.generation.saturating_add(1);
    }

    /// Returns the non-zero generation of the current capturer.
    pub(super) fn generation(&self) -> u32 {
        self.generation
    }

    /// Returns a session-relative PTS for one captured packet.
    pub(super) fn stamp(&mut self, capture_pts_us: u64, session_pts_us: u64) -> u64 {
        let rebased = if capture_pts_us == 0 {
            session_pts_us
        } else {
            let capture_origin = match self.capture_origin_pts_us {
                Some(origin) if capture_pts_us >= origin => origin,
                _ => {
                    // A rebuilt capturer may start again from a small non-zero value. Also
                    // recover from an unexpected rewind within one generation.
                    self.capture_origin_pts_us = Some(capture_pts_us);
                    let next_pts_us = self.last_pts_us.map_or(0, |last| last.saturating_add(1));
                    self.session_origin_pts_us = session_pts_us.max(next_pts_us);
                    capture_pts_us
                }
            };
            self.session_origin_pts_us
                .saturating_add(capture_pts_us - capture_origin)
        };
        let monotonic = rebased.max(self.last_pts_us.map_or(0, |last| last.saturating_add(1)));
        self.last_pts_us = Some(monotonic);
        monotonic
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::{AudioCaptureScope, AudioCodec, AudioPacket};

    struct FakeAudioCapturer {
        next_pts_us: u64,
    }

    impl FakeAudioCapturer {
        fn next_packet(&mut self) -> AudioPacket {
            let capture_pts_us = self.next_pts_us;
            self.next_pts_us = self.next_pts_us.saturating_add(5_000);
            AudioPacket {
                sequence: 0,
                codec: AudioCodec::PcmI16Lossless,
                scope: AudioCaptureScope::SystemGlobal,
                sample_rate_hz: 48_000,
                channels: 2,
                frame_duration_us: 5_000,
                capture_pts_us,
                payload: vec![0; 960],
                generation: 0,
            }
        }
    }

    #[test]
    fn audio_pts_rebases_delayed_start_and_five_capture_restarts() {
        let mut rebaser = AudioPtsRebaser::default();
        assert_eq!(rebaser.generation(), 1);
        let mut session_pts_us = 60_000_000u64;
        let mut last_pts_us = 0u64;
        let mut stable_skews_us = Vec::new();

        // One initially delayed start followed by five mute/reopen cycles. Each generation
        // models 30 seconds of stable 5 ms packets without sleeping or opening an audio device.
        for generation in 0..=5 {
            rebaser.restart();
            assert_eq!(rebaser.generation(), generation + 2);
            let mut capturer = FakeAudioCapturer { next_pts_us: 1 };
            for packet_index in 0..6_000u64 {
                if packet_index > 0 {
                    session_pts_us += 5_000;
                }
                let mut packet = capturer.next_packet();
                packet.capture_pts_us = rebaser.stamp(packet.capture_pts_us, session_pts_us);
                packet.generation = rebaser.generation();
                assert_eq!(packet.generation, generation + 2);
                assert!(packet.capture_pts_us > last_pts_us);
                assert_eq!(packet.capture_pts_us, session_pts_us);
                last_pts_us = packet.capture_pts_us;
                stable_skews_us.push(packet.capture_pts_us.abs_diff(session_pts_us));
            }
            session_pts_us += 20_000;
        }

        stable_skews_us.sort_unstable();
        let p95 = stable_skews_us[stable_skews_us.len() * 95 / 100];
        println!(
            "E04 virtual clock: generations=6, final_pts_us={last_pts_us}, abs_av_p95_us={p95}"
        );
        assert!(p95 <= 30_000, "absolute A/V skew p95 was {p95} us");
    }

    #[test]
    fn audio_pts_rebaser_preserves_spacing_when_previous_generation_is_ahead() {
        let mut rebaser = AudioPtsRebaser::default();
        assert_eq!(rebaser.stamp(1, 60_000_000), 60_000_000);
        assert_eq!(rebaser.stamp(20_001, 60_020_000), 60_020_000);

        rebaser.restart();
        let first = rebaser.stamp(1, 60_001_000);
        let second = rebaser.stamp(5_001, 60_001_100);
        let third = rebaser.stamp(10_001, 60_001_200);

        assert_eq!(first, 60_020_001);
        assert_eq!(second, 60_025_001);
        assert_eq!(third, 60_030_001);
        assert_eq!(second - first, 5_000);
        assert_eq!(third - second, 5_000);
    }

    #[test]
    fn audio_pts_rebaser_handles_unstamped_packets_and_capture_rewind() {
        let mut rebaser = AudioPtsRebaser::default();
        assert_eq!(rebaser.stamp(0, 60_000_000), 60_000_000);
        assert_eq!(rebaser.stamp(0, 60_005_000), 60_005_000);
        assert_eq!(rebaser.stamp(100_000, 60_010_000), 60_010_000);
        assert_eq!(rebaser.stamp(105_000, 60_015_000), 60_015_000);
        assert_eq!(rebaser.stamp(5_000, 60_020_000), 60_020_000);
    }
}
