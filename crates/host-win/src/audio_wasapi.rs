//! Low-latency 48 kHz stereo WASAPI loopback audio capture, resampling and packetization.
//!
//! This module is the host audio source. It records the Windows default render endpoint (or one
//! process tree in seamless APP mode), converts the endpoint's native mix format into fixed-size
//! 48 kHz stereo `i16` [`prismadesk_proto::AudioPacket`]s, and stamps each packet with a monotonic
//`capture_pts_us`
//! that shares its clock origin with the video capture clock.
//!
//! Capture scopes:
//! - `AudioCaptureScope::SystemGlobal`: shared-mode loopback on the default render endpoint. The
//!   endpoint's rate, channel layout and sample encoding are parsed from the mix format by
//!   [`parse_waveformat_bytes`], downmixed to stereo and resampled by [`AudioResampler48kStereo`].
//! - `AudioCaptureScope::ProcessIsolated { root_pid }`: Windows 10 build 20348+ / Windows 11
//!   process loopback through `ActivateAudioInterfaceAsync` and the
//!   `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` device. When activation fails the capturer logs a
//!   warning and falls back to `SystemGlobal`.
//! - [`VirtualSilentAudioCapturer`]: `Instant`-paced silence used on non-Windows targets, when
//!   WASAPI initialization fails, and by unit tests.
//!
//! Entry point: [`create_best_audio_capturer`] returns a `WasapiAudioCapturer` on Windows and a
//! [`VirtualSilentAudioCapturer`] elsewhere. Windows capture is pull-based:
//! [`AudioCaptureBackend::read_next_packet`] drains whatever the endpoint has queued without
//! blocking, so callers poll at their own cadence.
//!
//! Invariants: emitted packets declare [`DEFAULT_AUDIO_SAMPLE_RATE_HZ`] and
//! [`DEFAULT_AUDIO_CHANNELS`], carry interleaved little-endian `i16` PCM of
//! `samples_per_packet() * 2` bytes, and have strictly increasing `capture_pts_us`.
//!
//! Platform support: real capture is `#[cfg(windows)]`; other targets compile only the
//! WAVEFORMAT parser, the resampler and the silent capturer.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use prismadesk_proto::{AudioCaptureScope, AudioCodec, AudioPacket};
use thiserror::Error;
use tracing::debug;

/// Default output sample rate in hertz (48 kHz); every emitted packet declares this rate.
pub const DEFAULT_AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
/// Default output channel count (stereo); every emitted packet declares this count.
pub const DEFAULT_AUDIO_CHANNELS: u8 = 2;
/// Default audio packet duration in microseconds (5 ms).
///
/// At 48 kHz stereo `i16` this is 240 frames, 480 samples or 960 payload bytes, which fits in
/// one 1360-byte UDP datagram after the protocol headers.
pub const DEFAULT_AUDIO_FRAME_DURATION_US: u32 = 5_000;

/// Errors returned while starting or reading a WASAPI capture stream.
#[derive(Debug, Error)]
pub enum AudioError {
    /// WASAPI or COM initialization failed; the message names the failing call or HRESULT.
    #[error("WASAPI initialization failed: {0}")]
    InitFailed(String),
    /// Reading audio from the capture client failed.
    #[error("WASAPI stream read failed: {0}")]
    CaptureFailed(String),
}

/// Configuration for an audio capture backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioCaptureConfig {
    /// Output sample rate in hertz used for packet sizing; built-in backends emit 48 kHz.
    pub sample_rate_hz: u32,
    /// Output channel count used for packet sizing; built-in backends emit 2 channels.
    pub channels: u8,
    /// Target duration of one audio packet in microseconds.
    pub frame_duration_us: u32,
    /// Codec tag copied into every emitted packet; payload bytes are raw `i16` PCM here.
    pub codec: AudioCodec,
    /// Capture source; see [`AudioCaptureScope`].
    pub scope: AudioCaptureScope,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
            channels: DEFAULT_AUDIO_CHANNELS,
            frame_duration_us: DEFAULT_AUDIO_FRAME_DURATION_US,
            codec: AudioCodec::PcmI16Lossless,
            scope: AudioCaptureScope::SystemGlobal,
        }
    }
}

impl AudioCaptureConfig {
    /// Returns the number of interleaved samples in one PCM packet.
    ///
    /// Computed as `floor(sample_rate_hz * frame_duration_us / 1_000_000)` frames (at least 1)
    /// times `max(channels, 1)`. For the 5 ms @ 48 kHz stereo default this is 240 frames, i.e.
    /// 480 `i16` samples or 960 bytes.
    pub fn samples_per_packet(&self) -> usize {
        let frames =
            ((self.sample_rate_hz as u64 * self.frame_duration_us as u64) / 1_000_000).max(1);
        (frames as usize) * (self.channels.max(1) as usize)
    }

    /// Returns the byte length of one `i16` PCM packet (`samples_per_packet() * 2`).
    pub fn pcm_i16_bytes_per_packet(&self) -> usize {
        self.samples_per_packet() * 2
    }
}

/// Pull-based source of raw audio packets.
///
/// Implementations are `Send` so the session engine can own them on its media thread. A running
/// session reconfigures its backend in place instead of recreating it when switching between
/// global and per-process loopback.
pub trait AudioCaptureBackend: Send {
    /// Switches the capture source, reinitializing OS handles as needed.
    ///
    /// On Windows a failed reinitialization does not fail the call: the requested scope is kept
    /// and the capturer falls back to `SystemGlobal` loopback or to silence.
    fn reconfigure_scope(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError>;
    /// Starts a fresh capture generation or stops capture and discards every buffered sample.
    fn set_enabled(&mut self, enabled: bool) -> Result<(), AudioError>;
    /// Returns the configured capture scope.
    ///
    /// This reflects the last requested scope even if the OS stream could not be activated.
    fn current_scope(&self) -> AudioCaptureScope;
    /// Returns the next ready packet, or `None` when no complete packet is buffered yet.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::CaptureFailed`] if the OS capture call fails.
    fn read_next_packet(&mut self) -> Result<Option<AudioPacket>, AudioError>;

    /// Synchronizes the monotonic PTS clock origin with the video capture clock.
    ///
    /// The default implementation is a no-op for backends that keep their own clock.
    fn set_pts_origin(&mut self, _origin: Instant) {}

    /// Drains up to 16 queued audio packets without blocking so bursty WASAPI buffers never fall
    /// behind.
    ///
    /// Stops early at the first `None`. Propagates the first [`AudioError`] from
    /// [`Self::read_next_packet`]; packets collected before the error are discarded.
    fn drain_packets(&mut self) -> Result<Vec<AudioPacket>, AudioError> {
        let mut out = Vec::new();
        for _ in 0..16 {
            match self.read_next_packet()? {
                Some(pkt) => out.push(pkt),
                None => break,
            }
        }
        Ok(out)
    }
}

/// Sample encoding decoded from a WASAPI `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointSampleFormat {
    /// IEEE 754 `f32` samples in `[-1.0, 1.0]` (`WAVE_FORMAT_IEEE_FLOAT`).
    Float32,
    /// Signed 16-bit little-endian integer PCM.
    Pcm16,
    /// Signed 24-bit little-endian integer PCM packed into 3 bytes.
    Pcm24,
    /// Signed 32-bit little-endian integer PCM.
    Pcm32,
}

/// Key fields of a decoded Win32 `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointWaveFormat {
    /// Sample rate in hertz (`nSamplesPerSec`, at least `8000`).
    pub sample_rate_hz: u32,
    /// Number of interleaved channels (`nChannels`, at least `1`).
    pub channels: u16,
    /// Bits per sample (`wBitsPerSample`) reported by the endpoint.
    pub bits_per_sample: u16,
    /// Size of one frame in bytes (`nBlockAlign`, at least `2`).
    pub block_align: u16,
    /// Sample encoding derived from the format tag or the `WAVEFORMATEXTENSIBLE` subformat GUID.
    pub sample_format: EndpointSampleFormat,
}

/// Parses a raw Win32 `WAVEFORMATEX` or `WAVEFORMATEXTENSIBLE` byte slice.
///
/// Reads little-endian fields at their C struct offsets. `WAVE_FORMAT_EXTENSIBLE` (`0xFFFE`)
/// resolves the encoding from the `SubFormat` GUID `Data1` field when `cbSize >= 22` and at
/// least 40 bytes are present. `channels`, `sample_rate_hz` and `block_align` are clamped to
/// at least 1, 8000 and 2 so downstream buffer arithmetic cannot divide by zero.
///
/// Returns `None` when fewer than 18 bytes are supplied.
pub fn parse_waveformat_bytes(raw: &[u8]) -> Option<EndpointWaveFormat> {
    if raw.len() < 18 {
        return None;
    }
    let format_tag = u16::from_le_bytes([raw[0], raw[1]]);
    let channels = u16::from_le_bytes([raw[2], raw[3]]).max(1);
    let sample_rate_hz = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]).max(8_000);
    let block_align = u16::from_le_bytes([raw[12], raw[13]]).max(2);
    let bits_per_sample = u16::from_le_bytes([raw[14], raw[15]]);
    let cb_size = u16::from_le_bytes([raw[16], raw[17]]) as usize;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

    let is_float = if format_tag == WAVE_FORMAT_IEEE_FLOAT {
        true
    } else if format_tag == WAVE_FORMAT_PCM {
        false
    } else if format_tag == WAVE_FORMAT_EXTENSIBLE && cb_size >= 22 && raw.len() >= 40 {
        // WAVEFORMATEXTENSIBLE::SubFormat GUID starts at offset 24 (18-byte WAVEFORMATEX + 2B Samples + 4B dwChannelMask).
        // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT has Data1 == 0x0000_0003; KSDATAFORMAT_SUBTYPE_PCM has Data1 == 0x0000_0001.
        let subformat_data1 = u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]);
        subformat_data1 == 0x0000_0003
        // Unknown format tag: treat 32-bit data as float32, anything else as integer PCM.
    } else {
        bits_per_sample == 32
    };

    let sample_format = match (is_float, bits_per_sample) {
        (true, _) => EndpointSampleFormat::Float32,
        (false, 24) => EndpointSampleFormat::Pcm24,
        (false, 32) => EndpointSampleFormat::Pcm32,
        _ => EndpointSampleFormat::Pcm16,
    };

    Some(EndpointWaveFormat {
        sample_rate_hz,
        channels,
        bits_per_sample,
        block_align,
        sample_format,
    })
}

/// Converts IEEE float32 samples into tightly packed little-endian `i16` PCM bytes.
///
/// Each sample is clamped to `[-1.0, 1.0]`, scaled by `32767.0`, rounded to nearest and stored
/// as two little-endian bytes.
pub fn float32_to_pcm_i16_le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

/// Stateful multi-channel to stereo mixer and fractional linear resampler for 48 kHz packets.
///
/// Accepts raw endpoint frames in any native rate (44.1-192 kHz), channel layout (mono, stereo,
/// 5.1, 7.1) and encoding reported by [`parse_waveformat_bytes`], and produces interleaved
/// 48 kHz stereo `i16` bytes. Output is buffered in a byte FIFO and popped in complete packets
/// whose size is fixed at construction from `frame_duration_us`, so packet boundaries never
/// split a stereo sample.
///
/// The PTS origin is seeded from the first non-empty push or any push that jumps more than
/// 50 ms ahead of the next scheduled packet PTS; subsequent packets advance by
/// `frame_duration_us`.
pub struct AudioResampler48kStereo {
    /// Endpoint sample rate in hertz after the `>= 8000` clamp.
    src_rate_hz: u32,
    /// Fixed output rate ([`DEFAULT_AUDIO_SAMPLE_RATE_HZ`]).
    dst_rate_hz: u32,
    /// Endpoint channel count after the `>= 1` clamp.
    src_channels: u16,
    /// Encoding of incoming endpoint frames.
    sample_format: EndpointSampleFormat,
    /// Packet duration after clamping to `2500..=10_000` microseconds.
    frame_duration_us: u32,
    /// Number of 48 kHz frames per output packet.
    frames_per_packet: usize,
    /// Downmixed stereo float frames awaiting resampling, stored as `(left, right)`.
    in_stereo_staging: Vec<(f32, f32)>,
    /// Fractional read cursor into `in_stereo_staging`, measured in input frames.
    resample_pos: f64,
    /// Resampled little-endian `i16` stereo bytes waiting to fill packets.
    out_pcm_bytes: VecDeque<u8>,
    /// PTS assigned to the next popped packet, in microseconds.
    next_packet_pts_us: u64,
}

impl AudioResampler48kStereo {
    /// Creates a resampler that emits 48 kHz stereo packets of `frame_duration_us` duration.
    ///
    /// `frame_duration_us` is clamped to `2500..=10_000`; `src_rate_hz` is clamped to at least
    /// `8000` and `src_channels` to at least `1`.
    pub fn new(
        src_rate_hz: u32,
        src_channels: u16,
        sample_format: EndpointSampleFormat,
        frame_duration_us: u32,
    ) -> Self {
        let dst_rate_hz = DEFAULT_AUDIO_SAMPLE_RATE_HZ;
        let clamped_dur = frame_duration_us.clamp(2_500, 10_000);
        let frames_per_packet =
            ((dst_rate_hz as u64 * clamped_dur as u64) / 1_000_000).max(1) as usize;
        Self {
            src_rate_hz: src_rate_hz.max(8_000),
            dst_rate_hz,
            src_channels: src_channels.max(1),
            sample_format,
            frame_duration_us: clamped_dur,
            frames_per_packet,
            in_stereo_staging: Vec::with_capacity(2048),
            resample_pos: 0.0,
            out_pcm_bytes: VecDeque::with_capacity(frames_per_packet * 4 * 8),
            next_packet_pts_us: 0,
        }
    }

    /// Returns the clamped packet duration in microseconds.
    pub fn frame_duration_us(&self) -> u32 {
        self.frame_duration_us
    }

    /// Returns the byte length of one complete 48 kHz stereo `i16` output packet.
    pub fn packet_byte_len(&self) -> usize {
        self.frames_per_packet * 4 // stereo (2 ch) * sizeof(i16) (2 B)
    }

    /// Clears buffered input, output and PTS state.
    ///
    /// Called before reconfiguring the capture scope so audio from the previous stream is never
    /// emitted under the new scope.
    pub fn reset(&mut self) {
        self.in_stereo_staging.clear();
        self.resample_pos = 0.0;
        self.out_pcm_bytes.clear();
        self.next_packet_pts_us = 0;
    }

    /// Feeds raw endpoint frames captured at `capture_pts_us`, or silence when `raw_bytes` is
    /// `None`.
    ///
    /// `num_frames` is the number of endpoint frames the caller obtained from WASAPI; at most
    /// that many frames are decoded from `raw_bytes` (a short slice yields fewer frames). `None`
    /// appends `num_frames` of digital silence, which is how WASAPI `SILENT` gaps are kept on
    /// the timeline. Non-finite float samples are replaced with `0.0`.
    ///
    /// Mono is duplicated to both channels; 5.1 and 7.1 keep front left/right, fold centre into
    /// both channels at `-3 dB` (`1/sqrt(2)`), fold rear left/right into the matching side at
    /// `-3 dB` and ignore LFE and any extra channels. The first push (or a jump of more than
    /// 50 ms past the scheduled packet PTS) re-anchors the next packet PTS to
    /// `max(current, capture_pts_us)`. Downmixed frames are resampled immediately, so any
    /// complete packet becomes available to `pop_packet_bytes`.
    pub fn push_endpoint_frames(
        &mut self,
        raw_bytes: Option<&[u8]>,
        num_frames: usize,
        capture_pts_us: u64,
    ) {
        if num_frames == 0 {
            return;
        }
        if self.out_pcm_bytes.is_empty() || capture_pts_us > self.next_packet_pts_us + 50_000 {
            self.next_packet_pts_us = self.next_packet_pts_us.max(capture_pts_us);
        }

        let ch = self.src_channels as usize;
        match raw_bytes {
            None => {
                self.in_stereo_staging
                    .extend(std::iter::repeat_n((0.0f32, 0.0f32), num_frames));
            }
            Some(bytes) => {
                let bytes_per_sample = match self.sample_format {
                    EndpointSampleFormat::Float32 | EndpointSampleFormat::Pcm32 => 4,
                    EndpointSampleFormat::Pcm24 => 3,
                    EndpointSampleFormat::Pcm16 => 2,
                };
                let frame_stride = ch * bytes_per_sample;
                let usable_frames = (bytes.len() / frame_stride.max(1)).min(num_frames);
                for f in 0..usable_frames {
                    let base = f * frame_stride;
                    let sample_at = |c: usize| -> f32 {
                        let off = base + c * bytes_per_sample;
                        match self.sample_format {
                            EndpointSampleFormat::Float32 => {
                                let v = f32::from_le_bytes([
                                    bytes[off],
                                    bytes[off + 1],
                                    bytes[off + 2],
                                    bytes[off + 3],
                                ]);
                                if v.is_finite() { v } else { 0.0 }
                            }
                            EndpointSampleFormat::Pcm16 => {
                                let v = i16::from_le_bytes([bytes[off], bytes[off + 1]]);
                                v as f32 / 32768.0
                            }
                            EndpointSampleFormat::Pcm24 => {
                                let raw_i32 = ((bytes[off + 2] as i8 as i32) << 16)
                                    | ((bytes[off + 1] as i32) << 8)
                                    | (bytes[off] as i32);
                                raw_i32 as f32 / 8_388_608.0
                            }
                            EndpointSampleFormat::Pcm32 => {
                                let v = i32::from_le_bytes([
                                    bytes[off],
                                    bytes[off + 1],
                                    bytes[off + 2],
                                    bytes[off + 3],
                                ]);
                                (v as f64 / 2_147_483_648.0) as f32
                            }
                        }
                    };

                    let (left, right) = if ch == 1 {
                        let m = sample_at(0);
                        (m, m)
                    } else if ch == 2 {
                        (sample_at(0), sample_at(1))
                    } else if ch >= 6 {
                        // Standard Windows 5.1 / 7.1 layout: [FL, FR, FC, LFE, BL, BR, ...]
                        let fl = sample_at(0);
                        let fr = sample_at(1);
                        let fc = sample_at(2) * std::f32::consts::FRAC_1_SQRT_2;
                        let bl = sample_at(4) * std::f32::consts::FRAC_1_SQRT_2;
                        let br = sample_at(5) * std::f32::consts::FRAC_1_SQRT_2;
                        (
                            (fl + fc + bl).clamp(-1.0, 1.0),
                            (fr + fc + br).clamp(-1.0, 1.0),
                        )
                    } else {
                        (sample_at(0), sample_at(1))
                    };
                    self.in_stereo_staging.push((left, right));
                }
            }
        }

        self.flush_resampled();
    }

    /// Feeds native-endian interleaved stereo `f32` samples directly.
    ///
    /// Convenience wrapper for tests: it reinterprets the sample bytes as endpoint frames, so the
    /// resampler must be configured for `Float32` stereo input and the host must be
    /// little-endian. An odd trailing sample is ignored.
    pub fn push_interleaved_stereo_f32(&mut self, stereo_samples: &[f32], capture_pts_us: u64) {
        // SAFETY: the slice is valid for the call, `u8` has alignment 1, and the byte range is
        // exactly `size_of_val(stereo_samples)`; the bytes are only read during the call below.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                stereo_samples.as_ptr() as *const u8,
                std::mem::size_of_val(stereo_samples),
            )
        };
        self.push_endpoint_frames(Some(bytes), stereo_samples.len() / 2, capture_pts_us);
    }

    /// Converts one stereo float frame to clamped `i16` and appends it to the output FIFO.
    fn push_stereo_i16(&mut self, left: f32, right: f32) {
        let l = (left.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let r = (right.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        self.out_pcm_bytes.extend(l.to_le_bytes());
        self.out_pcm_bytes.extend(r.to_le_bytes());
    }

    /// Converts staged frames into PCM bytes, resampling when the input rate differs from 48 kHz.
    ///
    /// Same-rate input bypasses the resampler. Otherwise a fractional cursor advances by
    /// `src_rate / dst_rate` input frames per output frame using linear interpolation; complete
    /// input frames behind the cursor are dropped while one lookahead frame stays for
    /// interpolation.
    fn flush_resampled(&mut self) {
        if self.src_rate_hz == self.dst_rate_hz {
            let drained: Vec<(f32, f32)> = self.in_stereo_staging.drain(..).collect();
            for (l, r) in drained {
                self.push_stereo_i16(l, r);
            }
            return;
        }

        // Input frames consumed per output frame, e.g. 44100 / 48000 for a 44.1 kHz source.
        let step = self.src_rate_hz as f64 / self.dst_rate_hz as f64;
        while (self.resample_pos + 1.0) < self.in_stereo_staging.len() as f64 {
            let idx = self.resample_pos as usize;
            let frac = (self.resample_pos - idx as f64) as f32;
            let (l0, r0) = self.in_stereo_staging[idx];
            let (l1, r1) = self.in_stereo_staging[idx + 1];
            let l = l0 + (l1 - l0) * frac;
            let r = r0 + (r1 - r0) * frac;
            self.push_stereo_i16(l, r);
            self.resample_pos += step;
        }

        // Drop frames fully behind the cursor, keeping one frame as interpolation lookahead.
        let consumed = (self.resample_pos.floor() as usize)
            .min(self.in_stereo_staging.len().saturating_sub(1));
        if consumed > 0 {
            self.in_stereo_staging.drain(..consumed);
            self.resample_pos -= consumed as f64;
        }
    }

    /// Pops one complete packet from the output FIFO.
    ///
    /// Returns `Some((payload, capture_pts_us))` once at least `packet_byte_len()` bytes are
    /// buffered, otherwise `None`. The first packet PTS is clamped to at least `1` so it is never
    /// zero, and each subsequent packet advances by `frame_duration_us`.
    pub fn pop_packet_bytes(&mut self) -> Option<(Vec<u8>, u64)> {
        let pkt_bytes = self.packet_byte_len();
        if self.out_pcm_bytes.len() < pkt_bytes {
            return None;
        }
        let mut payload = Vec::with_capacity(pkt_bytes);
        for _ in 0..pkt_bytes {
            if let Some(b) = self.out_pcm_bytes.pop_front() {
                payload.push(b);
            }
        }
        let pts = self.next_packet_pts_us.max(1);
        self.next_packet_pts_us = pts.saturating_add(self.frame_duration_us as u64);
        Some((payload, pts))
    }
}

/// Silent audio capturer that emits packets paced against `Instant`.
///
/// Used on non-Windows targets, when WASAPI initialization fails, and by tests. Every packet is
/// 48 kHz stereo `i16` silence of `config.pcm_i16_bytes_per_packet()` bytes, regardless of the
/// configured sample rate or channel count.
pub struct VirtualSilentAudioCapturer {
    /// Configuration copied into every emitted packet.
    config: AudioCaptureConfig,
    /// Sequence number, incremented per packet and wrapping on overflow.
    sequence: u32,
    /// Clock origin set by `set_pts_origin` or at construction.
    pts_origin: Instant,
    /// Earliest `Instant` at which the next packet may be emitted; `None` until the first poll.
    next_emit_at: Option<Instant>,
    /// PTS of the last emitted packet, used to keep PTS strictly increasing.
    last_pts_us: u64,
}

impl VirtualSilentAudioCapturer {
    /// Clears pacing state so re-enabling never emits catch-up packets from an older generation.
    fn reset_generation(&mut self) {
        self.next_emit_at = None;
    }

    /// Creates a silent capturer whose PTS origin is now.
    pub fn new(config: AudioCaptureConfig) -> Self {
        Self {
            config,
            sequence: 0,
            pts_origin: Instant::now(),
            next_emit_at: None,
            last_pts_us: 0,
        }
    }
}

impl AudioCaptureBackend for VirtualSilentAudioCapturer {
    fn reconfigure_scope(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError> {
        self.config.scope = scope;
        self.reset_generation();
        Ok(())
    }

    fn set_enabled(&mut self, _enabled: bool) -> Result<(), AudioError> {
        self.reset_generation();
        Ok(())
    }

    fn current_scope(&self) -> AudioCaptureScope {
        self.config.scope
    }

    fn set_pts_origin(&mut self, origin: Instant) {
        self.pts_origin = origin;
    }

    fn read_next_packet(&mut self) -> Result<Option<AudioPacket>, AudioError> {
        let now = Instant::now();
        let frame_dur = Duration::from_micros(self.config.frame_duration_us.max(1_000) as u64);

        match self.next_emit_at {
            None => {
                // Emit initial silent anchor packet immediately on first poll, then pace strictly
                // at 1.0x real time so 160Hz-360Hz polling never over-produces audio!
                self.next_emit_at = Some(now + frame_dur);
            }
            Some(due) => {
                if now < due {
                    return Ok(None);
                }
                let next_due = due + frame_dur;
                let max_catchup = frame_dur * 4;
                // After a long stall (sleep, debugger, busy disk) re-anchor to `now` instead of
                // bursting catch-up packets; up to 4 frames of backlog stay on the original clock.
                self.next_emit_at = if now.saturating_duration_since(next_due) > max_catchup {
                    Some(now + frame_dur)
                } else {
                    Some(next_due)
                };
            }
        }

        self.sequence = self.sequence.wrapping_add(1);
        let raw_pts = self.pts_origin.elapsed().as_micros().max(1) as u64;
        let pts = raw_pts.max(self.last_pts_us.saturating_add(1));
        self.last_pts_us = pts;

        let payload = vec![0u8; self.config.pcm_i16_bytes_per_packet()];
        Ok(Some(AudioPacket {
            sequence: self.sequence,
            codec: self.config.codec,
            scope: self.config.scope,
            sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
            channels: DEFAULT_AUDIO_CHANNELS,
            frame_duration_us: self.config.frame_duration_us,
            capture_pts_us: pts,
            payload,
            // The session transport stamps the capture epoch before sending.
            generation: 0,
        }))
    }
}

#[cfg(windows)]
pub mod windows_wasapi {

    //! Windows-only WASAPI backend: `SystemGlobal` loopback and process-isolated loopback.
    //!
    //! [`WasapiAudioCapturer`] initializes COM on the calling thread with
    //! `COINIT_MULTITHREADED`, opens either the default render endpoint in shared loopback mode
    //! or a process-loopback virtual stream, and keeps an internal
    //! [`VirtualSilentAudioCapturer`] for headless or failed initialization. All COM calls are
    //! synchronous and execute on the caller's thread during construction, `reconfigure_scope`
    //! and `read_next_packet`.
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use prismadesk_proto::{AudioCaptureScope, AudioPacket};
    use tracing::{info, warn};
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient,
        IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    };
    use windows::core::{GUID, HRESULT, Interface};

    use super::{
        AudioCaptureBackend, AudioCaptureConfig, AudioError, AudioResampler48kStereo,
        DEFAULT_AUDIO_CHANNELS, DEFAULT_AUDIO_SAMPLE_RATE_HZ, EndpointSampleFormat,
        VirtualSilentAudioCapturer, parse_waveformat_bytes,
    };

    /// WASAPI loopback capturer with resampling and silent fallback.
    ///
    /// [`Self::new`] tries `try_init_wasapi` for the configured scope and falls back to the
    /// internal silent capturer if no endpoint can be opened. `reconfigure_scope` re-runs that
    /// initialization; `read_next_packet` serves the silent fallback whenever no capture client
    /// is active.
    pub struct WasapiAudioCapturer {
        /// Current configuration; `scope` is updated by `reconfigure_scope`.
        config: AudioCaptureConfig,
        /// Active `IAudioClient`, kept alive alongside `capture_client`; `None` in fallback.
        audio_client: Option<IAudioClient>,
        /// Active capture client; `None` routes packets to the silent fallback.
        capture_client: Option<IAudioCaptureClient>,
        /// Mixer/resampler feeding the packet FIFO, configured for the active endpoint format.
        resampler: AudioResampler48kStereo,
        /// Silent capturer used when WASAPI is unavailable.
        fallback: VirtualSilentAudioCapturer,
        /// Sequence number of the last emitted packet; wraps on overflow.
        sequence: u32,
        /// Shared PTS clock origin, set by `set_pts_origin`.
        pts_origin: Instant,
        /// Last emitted PTS, used to enforce strict monotonicity.
        last_pts_us: u64,
        /// Bytes per endpoint frame (`nBlockAlign`), used to size `GetBuffer` slices.
        endpoint_bytes_per_frame: usize,
        /// True when the active stream was opened through process-loopback activation.
        process_isolated_active: bool,
        /// Whether capture is enabled; disabling drops clients and all buffered samples.
        enabled: bool,
    }

    // SAFETY: The WASAPI COM interfaces are created after `CoInitializeEx(COINIT_MULTITHREADED)`
    // and are only reachable through `&mut self`; the type is never shared between threads.
    // Releases happen when the last owning instance is dropped.
    unsafe impl Send for WasapiAudioCapturer {}

    impl WasapiAudioCapturer {
        /// Creates a capturer and attempts WASAPI initialization, falling back to silence.
        ///
        /// Any initialization error is logged and swallowed; the capturer still yields paced
        /// 48 kHz stereo packets from the silent fallback.
        pub fn new(config: AudioCaptureConfig) -> Self {
            let now = Instant::now();
            let mut fallback = VirtualSilentAudioCapturer::new(config);
            fallback.set_pts_origin(now);
            let mut instance = Self {
                config,
                audio_client: None,
                capture_client: None,
                resampler: AudioResampler48kStereo::new(
                    DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                    DEFAULT_AUDIO_CHANNELS as u16,
                    EndpointSampleFormat::Float32,
                    config.frame_duration_us,
                ),
                fallback,
                sequence: 0,
                pts_origin: now,
                last_pts_us: 0,
                endpoint_bytes_per_frame: 8,
                process_isolated_active: false,
                enabled: true,
            };
            if let Err(err) = instance.try_init_wasapi(config.scope) {
                warn!("WASAPI endpoint unavailable ({err}); using headless virtual audio fallback");
            }
            instance
        }

        /// Returns whether the active stream is a process-loopback (`ProcessIsolated`) stream.
        ///
        /// `false` after falling back to `SystemGlobal` or to the silent capturer.
        pub fn is_process_isolated_active(&self) -> bool {
            self.process_isolated_active
        }

        /// Returns the elapsed PTS in microseconds, forced strictly above `last_pts_us`.
        fn current_pts_us(&mut self) -> u64 {
            let raw = self.pts_origin.elapsed().as_micros().max(1) as u64;
            let monotonic = raw.max(self.last_pts_us.saturating_add(1));
            self.last_pts_us = monotonic;
            monotonic
        }

        /// Stops the active WASAPI stream and drops every endpoint, resampler and fallback buffer.
        fn stop_and_clear(&mut self) {
            if let Some(audio_client) = self.audio_client.take() {
                // SAFETY: this live client is owned by the capturer; stopping before release also
                // discards endpoint packets that belong to the previous capture generation.
                let _ = unsafe { audio_client.Stop() };
            }
            self.capture_client = None;
            self.process_isolated_active = false;
            self.resampler.reset();
            self.fallback.reset_generation();
        }

        /// Opens the WASAPI stream for `scope`, replacing any previous COM clients.
        ///
        /// Resets the resampler and clears the process-isolated flag first. For
        /// `ProcessIsolated`, a failed activation is logged and initialization continues with the
        /// default render endpoint (`SystemGlobal`). Returns an error only when the endpoint
        /// enumeration, activation, format query, `Initialize`, `GetService` or `Start` step of
        /// the `SystemGlobal` path fails.
        fn try_init_wasapi(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError> {
            self.stop_and_clear();

            // SAFETY: `CoInitializeEx(None, COINIT_MULTITHREADED)` has no pointer arguments. The
            // result is ignored because the calling thread may already use another apartment
            // model; the matching `CoUninitialize` is deliberately not called either.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }

            if let AudioCaptureScope::ProcessIsolated { root_pid } = scope
                && root_pid != 0
            {
                match process_loopback::try_activate_process_loopback(root_pid) {
                    Ok((audio_client, capture_client)) => {
                        self.resampler = AudioResampler48kStereo::new(
                            DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                            2,
                            EndpointSampleFormat::Float32,
                            self.config.frame_duration_us,
                        );
                        self.endpoint_bytes_per_frame = 8;
                        self.audio_client = Some(audio_client);
                        self.capture_client = Some(capture_client);
                        self.process_isolated_active = true;
                        info!(
                            root_pid,
                            "activated Windows 10/11 WASAPI ProcessIsolated loopback audio stream"
                        );
                        return Ok(());
                    }
                    Err(err) => {
                        warn!(
                            root_pid,
                            "WASAPI ProcessIsolated activation unavailable ({err}); falling back cleanly to SystemGlobal loopback"
                        );
                    }
                }
            }

            // SAFETY: `MMDeviceEnumerator` is a COM class with no activation parameters; the
            // returned interface is reference-counted.
            let enumerator: IMMDeviceEnumerator = unsafe {
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| AudioError::InitFailed(format!("MMDeviceEnumerator: {e}")))?
            };

            // SAFETY: The enumerator is live; the returned `IMMDevice` is reference-counted.
            let device = unsafe {
                enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| AudioError::InitFailed(format!("GetDefaultAudioEndpoint: {e}")))?
            };

            // SAFETY: `device` is a live endpoint and `Activate` returns a reference-counted
            // `IAudioClient`.
            let audio_client: IAudioClient = unsafe {
                device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| AudioError::InitFailed(format!("Activate IAudioClient: {e}")))?
            };

            // SAFETY: On success `GetMixFormat` returns a CoTaskMem-allocated buffer owned by the
            // caller; it is freed below on every path after parsing.
            let mix_format_ptr = unsafe {
                audio_client
                    .GetMixFormat()
                    .map_err(|e| AudioError::InitFailed(format!("GetMixFormat: {e}")))?
            };

            // SAFETY: `mix_format_ptr` is non-null for `18 + cbSize` bytes; the slice is only
            // read during `parse_waveformat_bytes`.
            let parsed_fmt = unsafe {
                let wf = &*mix_format_ptr;
                let total_len = 18usize + (wf.cbSize as usize);
                let raw_slice = std::slice::from_raw_parts(mix_format_ptr as *const u8, total_len);
                parse_waveformat_bytes(raw_slice)
            };

            let endpoint_fmt = parsed_fmt.ok_or_else(|| {
                // SAFETY: Frees the `GetMixFormat` buffer on the parse-failure path.
                unsafe { CoTaskMemFree(Some(mix_format_ptr as *const _)) };
                AudioError::InitFailed("unrecognized WAVEFORMATEX from GetMixFormat".into())
            })?;

            // 20 ms shared-mode ring buffer in 100 ns units (200_000); shared mode requires a
            // zero periodicity value.
            let buffer_duration_100ns: i64 = 200_000;
            // SAFETY: All descriptors are valid; `mix_format_ptr` points to the format queried
            // above and stays alive until `Initialize` returns.
            let init_res = unsafe {
                audio_client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    buffer_duration_100ns,
                    0,
                    mix_format_ptr,
                    None,
                )
            };
            // SAFETY: Releases the `GetMixFormat` buffer exactly once after `Initialize` returned.
            unsafe { CoTaskMemFree(Some(mix_format_ptr as *const _)) };
            init_res
                .map_err(|e| AudioError::InitFailed(format!("IAudioClient::Initialize: {e}")))?;

            // SAFETY: `audio_client` was initialized successfully; `GetService` returns a
            // reference-counted capture client.
            let capture_client: IAudioCaptureClient = unsafe {
                audio_client.GetService().map_err(|e| {
                    AudioError::InitFailed(format!("GetService IAudioCaptureClient: {e}"))
                })?
            };

            // SAFETY: The stream is initialized and owned by `audio_client`; `Start` only moves it
            // into the running state.
            unsafe {
                audio_client
                    .Start()
                    .map_err(|e| AudioError::InitFailed(format!("IAudioClient::Start: {e}")))?;
            }

            info!(
                endpoint_hz = endpoint_fmt.sample_rate_hz,
                endpoint_channels = endpoint_fmt.channels,
                endpoint_format = ?endpoint_fmt.sample_format,
                out_hz = DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                out_channels = DEFAULT_AUDIO_CHANNELS,
                frame_duration_us = self.config.frame_duration_us,
                "initialized WASAPI loopback -> 48kHz stereo PCM pipeline"
            );

            self.endpoint_bytes_per_frame = endpoint_fmt.block_align.max(2) as usize;
            self.resampler = AudioResampler48kStereo::new(
                endpoint_fmt.sample_rate_hz,
                endpoint_fmt.channels,
                endpoint_fmt.sample_format,
                self.config.frame_duration_us,
            );
            self.audio_client = Some(audio_client);
            self.capture_client = Some(capture_client);
            Ok(())
        }

        /// Moves queued WASAPI packets into the resampler FIFO.
        ///
        /// Loops at most 8 times, stopping early when no packet is queued or when the output FIFO
        /// already holds 8 packets so bursts cannot grow memory without bound. Silent buffers
        /// (`AUDCLNT_BUFFERFLAGS_SILENT` or a null data pointer) are pushed as zero frames to keep
        /// the timeline continuous. Every acquired buffer is released with its frame count.
        fn pump_wasapi_into_resampler(&mut self) -> Result<(), AudioError> {
            let Some(capture) = self.capture_client.clone() else {
                return Ok(());
            };

            // Drain up to 8 queued WASAPI endpoint buffers into the 48kHz resampler FIFO
            for _ in 0..8 {
                if self.resampler.out_pcm_bytes.len() >= self.resampler.packet_byte_len() * 8 {
                    break;
                }
                // SAFETY: `capture` is a live `IAudioCaptureClient`; the call takes no pointers.
                let packet_frames = unsafe {
                    capture
                        .GetNextPacketSize()
                        .map_err(|e| AudioError::CaptureFailed(format!("GetNextPacketSize: {e}")))?
                };
                if packet_frames == 0 {
                    break;
                }

                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                // SAFETY: The out-pointers are valid stack locals; the returned buffer stays owned
                // by WASAPI until `ReleaseBuffer` below.
                unsafe {
                    capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                        .map_err(|e| AudioError::CaptureFailed(format!("GetBuffer: {e}")))?;
                }

                let pts = self.current_pts_us();
                let is_silent = data_ptr.is_null() || (flags & 0x2) != 0; // AUDCLNT_BUFFERFLAGS_SILENT
                if is_silent {
                    self.resampler
                        .push_endpoint_frames(None, num_frames as usize, pts);
                } else {
                    let byte_len = (num_frames as usize) * self.endpoint_bytes_per_frame;
                    // SAFETY: The non-silent branch guarantees a non-null buffer of `num_frames`
                    // endpoint frames; the slice is only read before `ReleaseBuffer`.
                    let raw =
                        unsafe { std::slice::from_raw_parts(data_ptr as *const u8, byte_len) };
                    self.resampler
                        .push_endpoint_frames(Some(raw), num_frames as usize, pts);
                }

                // SAFETY: Returns the buffer acquired above; the data was already copied or mixed.
                let _ = unsafe { capture.ReleaseBuffer(num_frames) };
            }
            Ok(())
        }
    }

    impl AudioCaptureBackend for WasapiAudioCapturer {
        fn reconfigure_scope(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError> {
            self.config.scope = scope;
            self.fallback.reconfigure_scope(scope)?;
            if !self.enabled {
                self.stop_and_clear();
                return Ok(());
            }
            // Keep the requested scope even when activation fails; `read_next_packet` then serves
            // the silent fallback until a later reconfigure succeeds.
            if let Err(err) = self.try_init_wasapi(scope) {
                warn!("WASAPI scope switch fell back to headless silent audio: {err}");
            }
            Ok(())
        }

        fn set_enabled(&mut self, enabled: bool) -> Result<(), AudioError> {
            self.enabled = enabled;
            self.stop_and_clear();
            if enabled {
                // Reopening starts a new capture generation. Initialization failures retain the
                // existing silent-fallback behavior without reviving old buffered samples.
                if let Err(err) = self.try_init_wasapi(self.config.scope) {
                    warn!("WASAPI resume fell back to headless silent audio: {err}");
                }
            }
            Ok(())
        }

        fn current_scope(&self) -> AudioCaptureScope {
            self.config.scope
        }

        fn set_pts_origin(&mut self, origin: Instant) {
            self.pts_origin = origin;
            self.fallback.set_pts_origin(origin);
        }

        fn read_next_packet(&mut self) -> Result<Option<AudioPacket>, AudioError> {
            if !self.enabled {
                return Ok(None);
            }
            // No active capture client: serve the paced silent fallback.
            if self.capture_client.is_none() {
                return self.fallback.read_next_packet();
            }

            // Only pump the endpoint when the FIFO cannot already satisfy a packet.
            if self.resampler.out_pcm_bytes.len() < self.resampler.packet_byte_len() {
                self.pump_wasapi_into_resampler()?;
            }

            let Some((payload, pts)) = self.resampler.pop_packet_bytes() else {
                return Ok(None);
            };

            // Guards against endpoint timestamps that repeat or move backwards.
            let monotonic_pts = pts.max(self.last_pts_us.saturating_add(1));
            self.last_pts_us = monotonic_pts;
            self.sequence = self.sequence.wrapping_add(1);

            Ok(Some(AudioPacket {
                sequence: self.sequence,
                codec: self.config.codec,
                scope: self.config.scope,
                sample_rate_hz: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                channels: DEFAULT_AUDIO_CHANNELS,
                frame_duration_us: self.resampler.frame_duration_us(),
                capture_pts_us: monotonic_pts,
                payload,
                // The session transport stamps the capture epoch before sending.
                generation: 0,
            }))
        }
    }

    /// Process-isolated loopback activation through `mmdevapi.dll!ActivateAudioInterfaceAsync`.
    ///
    /// Declares the Windows 10 build 20348+ / Windows 11 process-loopback COM ABI locally so the
    /// crate can activate the `Process_Loopback` virtual audio device for a root process ID. The
    /// async completion callback runs on a COM thread and sends its result through a single-slot
    /// channel that [`try_activate_process_loopback`] waits on with a 750 ms timeout.
    mod process_loopback {
        use super::*;

        /// `AUDIOCLIENT_ACTIVATION_TYPE` value for process loopback.
        const AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK: u32 = 1;
        /// `PROCESS_LOOPBACK_MODE` value selecting the target process and its child processes.
        const PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE: u32 = 0;
        /// `VARENUM` tag for `VT_BLOB`, used to carry activation parameters in a `PROPVARIANT`.
        const VT_BLOB: u16 = 65;
        /// `WAVEFORMATEX.wFormatTag` value for IEEE float PCM.
        const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

        /// `IID_IUnknown`, accepted by the completion handler's `QueryInterface`.
        const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
        /// `IID_IAgileObject`, advertised by the completion handler so it can be called from any
        /// apartment.
        const IID_IAGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
        /// `IID_IActivateAudioInterfaceCompletionHandler`, the handler interface WASAPI requests.
        const IID_ACTIVATE_COMPLETION_HANDLER: GUID =
            GUID::from_u128(0x41d949ab_9862_444a_80f6_c261334da5eb);

        /// `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` activation payload.
        #[repr(C)]
        struct AudioClientProcessLoopbackParams {
            target_process_id: u32,
            process_loopback_mode: u32,
        }

        /// `AUDIOCLIENT_ACTIVATION_PARAMS`, passed as a `VT_BLOB` inside the `PROPVARIANT`.
        #[repr(C)]
        struct AudioClientActivationParams {
            activation_type: u32,
            process_loopback_params: AudioClientProcessLoopbackParams,
        }

        /// `BLOB` body of the `VT_BLOB` `PROPVARIANT`.
        #[repr(C)]
        struct RawBlob {
            cb_size: u32,
            p_blob_data: *mut u8,
        }

        /// Binary-compatible `PROPVARIANT` carrying the activation parameters as a blob.
        #[repr(C)]
        struct RawPropVariantBlob {
            vt: u16,
            w_reserved1: u16,
            w_reserved2: u16,
            w_reserved3: u16,
            blob: RawBlob,
            _pad: usize,
        }

        /// Vtable prefix of `IActivateAudioInterfaceAsyncOperation`: the three `IUnknown` slots
        /// followed by `GetActivateResult`.
        #[repr(C)]
        struct AsyncOperationVtbl {
            query_interface:
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
            add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            get_activate_result:
                unsafe extern "system" fn(*mut c_void, *mut HRESULT, *mut *mut c_void) -> HRESULT,
        }

        /// Raw COM pointer whose vtable starts with [`AsyncOperationVtbl`].
        #[repr(C)]
        struct RawAsyncOperation {
            vtbl: *const AsyncOperationVtbl,
        }

        /// Vtable of the completion handler: the three `IUnknown` slots plus `ActivateCompleted`.
        #[repr(C)]
        struct CompletionHandlerVtbl {
            query_interface: unsafe extern "system" fn(
                *mut AgileCompletionHandler,
                *const GUID,
                *mut *mut c_void,
            ) -> HRESULT,
            add_ref: unsafe extern "system" fn(*mut AgileCompletionHandler) -> u32,
            release: unsafe extern "system" fn(*mut AgileCompletionHandler) -> u32,
            activate_completed: unsafe extern "system" fn(
                *mut AgileCompletionHandler,
                *mut RawAsyncOperation,
            ) -> HRESULT,
        }

        /// Heap-allocated COM object implementing `IActivateAudioInterfaceCompletionHandler`.
        #[repr(C)]
        struct AgileCompletionHandler {
            /// Points at the static [`HANDLER_VTBL`].
            vtbl: *const CompletionHandlerVtbl,
            /// COM reference count; starts at 1 and frees the box when it reaches 0.
            ref_count: AtomicU32,
            /// Delivers the activated `IUnknown` pointer (or an error string) to the waiting
            /// thread.
            tx: mpsc::SyncSender<Result<usize, String>>,
        }

        /// Static vtable shared by every [`AgileCompletionHandler`] instance.
        static HANDLER_VTBL: CompletionHandlerVtbl = CompletionHandlerVtbl {
            query_interface: handler_qi,
            add_ref: handler_add_ref,
            release: handler_release,
            activate_completed: handler_activate_completed,
        };

        /// Implements `IUnknown::QueryInterface` for `IUnknown`, `IAgileObject` and the
        /// completion-handler IID.
        unsafe extern "system" fn handler_qi(
            this: *mut AgileCompletionHandler,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> HRESULT {
            if ppv.is_null() || riid.is_null() {
                return HRESULT(0x8000_4003u32 as i32); // E_POINTER
            }
            // SAFETY: `riid` was checked non-null above.
            let iid = unsafe { *riid };
            if iid == IID_IUNKNOWN
                || iid == IID_IAGILE_OBJECT
                || iid == IID_ACTIVATE_COMPLETION_HANDLER
            {
                // SAFETY: `ppv` is non-null and writable; `this` is a live handler.
                unsafe {
                    *ppv = this as *mut c_void;
                    let _ = handler_add_ref(this);
                }
                HRESULT(0)
            } else {
                // SAFETY: `ppv` is non-null and writable; unknown IIDs report `E_NOINTERFACE`.
                unsafe { *ppv = std::ptr::null_mut() };
                HRESULT(0x8000_4002u32 as i32) // E_NOINTERFACE
            }
        }

        /// Increments the handler reference count and returns the new count.
        unsafe extern "system" fn handler_add_ref(this: *mut AgileCompletionHandler) -> u32 {
            // SAFETY: `this` is a live COM object pointer with an initialized `AtomicU32`.
            unsafe { (*this).ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
        }

        /// Decrements the handler reference count, freeing the boxed handler at zero.
        unsafe extern "system" fn handler_release(this: *mut AgileCompletionHandler) -> u32 {
            // SAFETY: `this` is live; the count reaching zero happens for exactly one caller.
            let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::AcqRel) };
            if prev == 1 {
                // SAFETY: Last reference; `this` came from `Box::into_raw` in
                // `try_activate_process_loopback`.
                unsafe { drop(Box::from_raw(this)) };
                0
            } else {
                prev - 1
            }
        }

        /// Completion callback invoked by WASAPI; queries `GetActivateResult` and sends the
        /// outcome through the channel.
        unsafe extern "system" fn handler_activate_completed(
            this: *mut AgileCompletionHandler,
            op: *mut RawAsyncOperation,
        ) -> HRESULT {
            if op.is_null() {
                // SAFETY: `this` is live for the callback; `tx` is only shared immutably.
                let _ = unsafe { &(*this).tx }.send(Err("null async operation".into()));
                return HRESULT(0);
            }
            let mut activate_hr = HRESULT(0);
            let mut activated_unk: *mut c_void = std::ptr::null_mut();
            // SAFETY: `op` is non-null and its vtable starts with [`AsyncOperationVtbl`]; both
            // out-pointers are valid stack locals.
            let hr = unsafe {
                ((*(*op).vtbl).get_activate_result)(
                    op as *mut c_void,
                    &mut activate_hr,
                    &mut activated_unk,
                )
            };
            // Surface either the `GetActivateResult` failure or the activation HRESULT itself;
            // only a non-null interface with both HRESULTs successful is usable.
            let result = if hr.is_err() {
                Err(format!("GetActivateResult failed: 0x{:08X}", hr.0 as u32))
            } else if activate_hr.is_err() || activated_unk.is_null() {
                Err(format!(
                    "process audio activation HR=0x{:08X}",
                    activate_hr.0 as u32
                ))
            } else {
                Ok(activated_unk as usize)
            };
            // SAFETY: `this` is still live; the receiver may already have timed out, which is
            // fine for a single-slot channel.
            let _ = unsafe { &(*this).tx }.send(result);
            HRESULT(0)
        }

        /// Raw signature of `ActivateAudioInterfaceAsync` exported by `mmdevapi.dll`.
        type PfnActivateAudioInterfaceAsync = unsafe extern "system" fn(
            device_interface_path: *const u16,
            riid: *const GUID,
            activation_params: *const RawPropVariantBlob,
            completion_handler: *mut c_void,
            activation_operation: *mut *mut RawAsyncOperation,
        ) -> HRESULT;

        /// Activates a process-loopback `IAudioClient` for `root_pid` and its child processes.
        ///
        /// Loads `mmdevapi.dll` at call time, passes
        /// `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` in a `VT_BLOB` `PROPVARIANT`, and
        /// waits up to 750 ms for the completion callback. The client is then initialized with an
        /// explicit 48 kHz stereo float `WAVEFORMATEX` (`GetMixFormat` is not implemented for the
        /// virtual process-loopback device) and started.
        ///
        /// Returns `Err` naming the failing step and HRESULT. The `Library` handle is dropped on
        /// return; the resolved symbol is only called while it is loaded.
        pub fn try_activate_process_loopback(
            root_pid: u32,
        ) -> Result<(IAudioClient, IAudioCaptureClient), String> {
            let lib =
            // SAFETY: Loading a system DLL only runs its `DllMain`; the library stays loaded
            // while the symbol below is used.
                unsafe { libloading::Library::new("mmdevapi.dll") }.map_err(|e| e.to_string())?;
            // SAFETY: The byte string is NUL-terminated and the signature matches
            // `ActivateAudioInterfaceAsync` in `mmdeviceapi.h`.
            let activate_fn: libloading::Symbol<'_, PfnActivateAudioInterfaceAsync> = unsafe {
                lib.get(b"ActivateAudioInterfaceAsync\0")
                    .map_err(|e| e.to_string())?
            };

            let mut params = AudioClientActivationParams {
                activation_type: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                process_loopback_params: AudioClientProcessLoopbackParams {
                    target_process_id: root_pid,
                    process_loopback_mode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            };

            let prop = RawPropVariantBlob {
                vt: VT_BLOB,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                blob: RawBlob {
                    cb_size: std::mem::size_of::<AudioClientActivationParams>() as u32,
                    p_blob_data: &mut params as *mut AudioClientActivationParams as *mut u8,
                },
                _pad: 0,
            };

            // Single-slot channel: the callback fires once. The handler starts with ref count 1
            // for this stack's reference; WASAPI adds its own reference while the operation is
            // pending.
            let (tx, rx) = mpsc::sync_channel::<Result<usize, String>>(1);
            let handler_ptr = Box::into_raw(Box::new(AgileCompletionHandler {
                vtbl: &HANDLER_VTBL,
                ref_count: AtomicU32::new(1),
                tx,
            }));

            // Virtual audio device path that selects process loopback activation.
            let wide_path: Vec<u16> = "VAD\\Process_Loopback\0".encode_utf16().collect();
            let mut async_op: *mut RawAsyncOperation = std::ptr::null_mut();

            // SAFETY: All pointers are valid for the call: `wide_path` is NUL-terminated UTF-16,
            // `prop` and `params` are fully initialized on this stack frame, and `handler_ptr` is
            // a valid COM object.
            let hr = unsafe {
                activate_fn(
                    wide_path.as_ptr(),
                    &IAudioClient::IID,
                    &prop,
                    handler_ptr as *mut c_void,
                    &mut async_op,
                )
            };
            // SAFETY: Releases this function's initial reference; WASAPI keeps its own while
            // activation is pending.
            unsafe {
                let _ = handler_release(handler_ptr);
            }
            if hr.is_err() {
                return Err(format!(
                    "ActivateAudioInterfaceAsync HR=0x{:08X}",
                    hr.0 as u32
                ));
            }

            let res = rx
                .recv_timeout(Duration::from_millis(750))
                .map_err(|e| format!("process loopback activation timeout: {e}"))?;
            // Release the async operation once activation has completed; the activated interface
            // carries its own reference.
            if !async_op.is_null() {
                // SAFETY: `async_op` is non-null and was produced by `ActivateAudioInterfaceAsync`;
                // it is released exactly once here.
                unsafe {
                    ((*(*async_op).vtbl).release)(async_op as *mut c_void);
                }
            }
            let raw_ptr = res?;
            // SAFETY: `raw_ptr` is the non-null activated interface returned by the callback;
            // ownership moves into the `IUnknown` wrapper.
            let unk: windows::core::IUnknown =
                unsafe { windows::core::IUnknown::from_raw(raw_ptr as *mut c_void) };
            let audio_client: IAudioClient =
                unk.cast().map_err(|e| format!("cast IAudioClient: {e}"))?;

            // Note: GetMixFormat returns E_NOTIMPL on Process_Loopback virtual devices; Windows 10/11
            // requires the caller to pass an explicit 48kHz stereo Float32 WAVEFORMATEX.
            let wf = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: 2,
                nSamplesPerSec: DEFAULT_AUDIO_SAMPLE_RATE_HZ,
                nAvgBytesPerSec: DEFAULT_AUDIO_SAMPLE_RATE_HZ * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };

            // SAFETY: `wf` is fully initialized and lives for the call; the capture client keeps
            // the audio client alive.
            unsafe {
                audio_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        200_000, // 20ms in 100ns units
                        0,
                        &wf,
                        None,
                    )
                    .map_err(|e| format!("ProcessLoopback Initialize: {e}"))?;
                let capture_client: IAudioCaptureClient = audio_client
                    .GetService()
                    .map_err(|e| format!("ProcessLoopback GetService: {e}"))?;
                audio_client
                    .Start()
                    .map_err(|e| format!("ProcessLoopback Start: {e}"))?;
                Ok((audio_client, capture_client))
            }
        }
    }
}

/// Creates the best audio capture backend for the current platform.
///
/// Returns a `WasapiAudioCapturer` on Windows (which itself falls back to silence when no
/// endpoint is available) and a [`VirtualSilentAudioCapturer`] on other targets. The returned
/// trait object is owned by the session engine and reconfigured in place when seamless audio
/// isolation is requested.
pub fn create_best_audio_capturer(config: AudioCaptureConfig) -> Box<dyn AudioCaptureBackend> {
    #[cfg(windows)]
    {
        debug!(scope = ?config.scope, "creating WASAPI audio capture backend");
        Box::new(windows_wasapi::WasapiAudioCapturer::new(config))
    }
    #[cfg(not(windows))]
    {
        debug!(scope = ?config.scope, "creating virtual silent audio capture backend");
        Box::new(VirtualSilentAudioCapturer::new(config))
    }
}
