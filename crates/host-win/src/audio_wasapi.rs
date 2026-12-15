//! Low-latency 48kHz stereo WASAPI audio capture & resampling engine supporting:
//! - `AudioCaptureScope::SystemGlobal` (default render endpoint loopback, resampled from any native
//!   endpoint rate/channel count e.g. 44.1kHz/96kHz/192kHz mono/stereo/5.1/7.1 to 48kHz stereo `i16`)
//! - `AudioCaptureScope::ProcessIsolated { root_pid }` (Windows 10 Build 20348+ / Windows 11
//!   `ActivateAudioInterfaceAsync` with `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` for per-process audio!)
//! - Real-time `Instant`-paced `VirtualSilentAudioCapturer` headless fallback
//! - Monotonic shared `capture_pts_us` locked to the session's video presentation clock.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use prismadesk_proto::{AudioCaptureScope, AudioCodec, AudioPacket};
use thiserror::Error;
use tracing::debug;

pub const DEFAULT_AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const DEFAULT_AUDIO_CHANNELS: u8 = 2;
/// 5ms low-latency audio frames (240 stereo frames = 960 bytes PCM, fitting cleanly inside 1360B UDP MTU!).
pub const DEFAULT_AUDIO_FRAME_DURATION_US: u32 = 5_000;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("WASAPI initialization failed: {0}")]
    InitFailed(String),
    #[error("WASAPI stream read failed: {0}")]
    CaptureFailed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioCaptureConfig {
    pub sample_rate_hz: u32,
    pub channels: u8,
    pub frame_duration_us: u32,
    pub codec: AudioCodec,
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
    /// Number of interleaved i16 stereo samples per packet (240 frames * 2 channels = 480 samples = 960 bytes for 5ms @ 48kHz).
    pub fn samples_per_packet(&self) -> usize {
        let frames =
            ((self.sample_rate_hz as u64 * self.frame_duration_us as u64) / 1_000_000).max(1);
        (frames as usize) * (self.channels.max(1) as usize)
    }

    pub fn pcm_i16_bytes_per_packet(&self) -> usize {
        self.samples_per_packet() * 2
    }
}

pub trait AudioCaptureBackend: Send {
    fn reconfigure_scope(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError>;
    fn current_scope(&self) -> AudioCaptureScope;
    fn read_next_packet(&mut self) -> Result<Option<AudioPacket>, AudioError>;

    /// Synchronizes the audio capturer's monotonic PTS clock origin with the video capture clock.
    fn set_pts_origin(&mut self, _origin: Instant) {}

    /// Drains up to 16 queued audio packets without blocking so bursty WASAPI buffers never fall behind.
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

/// Decoded WASAPI `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` sample encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointSampleFormat {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointWaveFormat {
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub block_align: u16,
    pub sample_format: EndpointSampleFormat,
}

/// Parses a raw Win32 `WAVEFORMATEX` or `WAVEFORMATEXTENSIBLE` byte slice (`>= 18` bytes).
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

/// Converts IEEE float32 stereo PCM frames into tightly packed little-endian `i16` PCM bytes.
pub fn float32_to_pcm_i16_le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

/// Stateful multi-channel -> stereo mixer & fractional linear resampler converting arbitrary
/// WASAPI endpoint rates (`44.1kHz`, `48kHz`, `88.2kHz`, `96kHz`, `192kHz`) and channel layouts
/// (`1` mono, `2` stereo, `6` 5.1, `8` 7.1) into MTU-friendly `48,000 Hz` stereo `i16` packets.
pub struct AudioResampler48kStereo {
    src_rate_hz: u32,
    dst_rate_hz: u32,
    src_channels: u16,
    sample_format: EndpointSampleFormat,
    frame_duration_us: u32,
    frames_per_packet: usize,
    in_stereo_staging: Vec<(f32, f32)>,
    resample_pos: f64,
    out_pcm_bytes: VecDeque<u8>,
    next_packet_pts_us: u64,
}

impl AudioResampler48kStereo {
    pub fn new(
        src_rate_hz: u32,
        src_channels: u16,
        sample_format: EndpointSampleFormat,
        frame_duration_us: u32,
    ) -> Self {
        let dst_rate_hz = DEFAULT_AUDIO_SAMPLE_RATE_HZ;
        let clamped_dur = frame_duration_us.clamp(2_500, 10_000);
        let frames_per_packet = ((dst_rate_hz as u64 * clamped_dur as u64) / 1_000_000).max(1) as usize;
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

    pub fn frame_duration_us(&self) -> u32 {
        self.frame_duration_us
    }

    pub fn packet_byte_len(&self) -> usize {
        self.frames_per_packet * 4 // stereo (2 ch) * sizeof(i16) (2 B)
    }

    pub fn reset(&mut self) {
        self.in_stereo_staging.clear();
        self.resample_pos = 0.0;
        self.out_pcm_bytes.clear();
        self.next_packet_pts_us = 0;
    }

    /// Feeds `num_frames` raw WASAPI endpoint frames (or silence when `raw_bytes` is `None`)
    /// captured at `capture_pts_us`.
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
                        ((fl + fc + bl).clamp(-1.0, 1.0), (fr + fc + br).clamp(-1.0, 1.0))
                    } else {
                        (sample_at(0), sample_at(1))
                    };
                    self.in_stereo_staging.push((left, right));
                }
            }
        }

        self.flush_resampled();
    }

    /// Feeds interleaved stereo `f32` samples directly (convenience helper for tests).
    pub fn push_interleaved_stereo_f32(&mut self, stereo_samples: &[f32], capture_pts_us: u64) {
        let bytes = unsafe {
            std::slice::from_raw_parts(
                stereo_samples.as_ptr() as *const u8,
                std::mem::size_of_val(stereo_samples),
            )
        };
        self.push_endpoint_frames(Some(bytes), stereo_samples.len() / 2, capture_pts_us);
    }

    fn push_stereo_i16(&mut self, left: f32, right: f32) {
        let l = (left.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let r = (right.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        self.out_pcm_bytes.extend(l.to_le_bytes());
        self.out_pcm_bytes.extend(r.to_le_bytes());
    }

    fn flush_resampled(&mut self) {
        if self.src_rate_hz == self.dst_rate_hz {
            let drained: Vec<(f32, f32)> = self.in_stereo_staging.drain(..).collect();
            for (l, r) in drained {
                self.push_stereo_i16(l, r);
            }
            return;
        }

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

        let consumed = (self.resample_pos.floor() as usize)
            .min(self.in_stereo_staging.len().saturating_sub(1));
        if consumed > 0 {
            self.in_stereo_staging.drain(..consumed);
            self.resample_pos -= consumed as f64;
        }
    }

    /// Pops one complete MTU-friendly 48kHz stereo `i16` packet `(payload, capture_pts_us)` if ready.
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

/// Cross-platform & headless virtual audio capturer emitting properly paced 48kHz stereo packets
/// (guaranteed zero-crash fallback when the Windows Host runs headless without HDMI/speakers plugged in).
pub struct VirtualSilentAudioCapturer {
    config: AudioCaptureConfig,
    sequence: u32,
    pts_origin: Instant,
    next_emit_at: Option<Instant>,
    last_pts_us: u64,
}

impl VirtualSilentAudioCapturer {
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
        }))
    }
}

#[cfg(windows)]
pub mod windows_wasapi {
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

    /// Windows WASAPI loopback audio capturer with automatic 48kHz stereo resampling,
    /// Windows 10/11 per-process loopback (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`),
    /// multi-packet drain, and headless silent fallback.
    pub struct WasapiAudioCapturer {
        config: AudioCaptureConfig,
        audio_client: Option<IAudioClient>,
        capture_client: Option<IAudioCaptureClient>,
        resampler: AudioResampler48kStereo,
        fallback: VirtualSilentAudioCapturer,
        sequence: u32,
        pts_origin: Instant,
        last_pts_us: u64,
        endpoint_bytes_per_frame: usize,
        process_isolated_active: bool,
    }

    // SAFETY: WASAPI COM pointers are initialized with COINIT_MULTITHREADED and accessed exclusively via `&mut self`.
    unsafe impl Send for WasapiAudioCapturer {}

    impl WasapiAudioCapturer {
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
            };
            if let Err(err) = instance.try_init_wasapi(config.scope) {
                warn!("WASAPI endpoint unavailable ({err}); using headless virtual audio fallback");
            }
            instance
        }

        pub fn is_process_isolated_active(&self) -> bool {
            self.process_isolated_active
        }

        fn current_pts_us(&mut self) -> u64 {
            let raw = self.pts_origin.elapsed().as_micros().max(1) as u64;
            let monotonic = raw.max(self.last_pts_us.saturating_add(1));
            self.last_pts_us = monotonic;
            monotonic
        }

        fn try_init_wasapi(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError> {
            self.audio_client = None;
            self.capture_client = None;
            self.process_isolated_active = false;
            self.resampler.reset();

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

            let enumerator: IMMDeviceEnumerator = unsafe {
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| AudioError::InitFailed(format!("MMDeviceEnumerator: {e}")))?
            };

            let device = unsafe {
                enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .map_err(|e| AudioError::InitFailed(format!("GetDefaultAudioEndpoint: {e}")))?
            };

            let audio_client: IAudioClient = unsafe {
                device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| AudioError::InitFailed(format!("Activate IAudioClient: {e}")))?
            };

            let mix_format_ptr = unsafe {
                audio_client
                    .GetMixFormat()
                    .map_err(|e| AudioError::InitFailed(format!("GetMixFormat: {e}")))?
            };

            let parsed_fmt = unsafe {
                let wf = &*mix_format_ptr;
                let total_len = 18usize + (wf.cbSize as usize);
                let raw_slice =
                    std::slice::from_raw_parts(mix_format_ptr as *const u8, total_len);
                parse_waveformat_bytes(raw_slice)
            };

            let endpoint_fmt = parsed_fmt.ok_or_else(|| {
                unsafe { CoTaskMemFree(Some(mix_format_ptr as *const _)) };
                AudioError::InitFailed("unrecognized WAVEFORMATEX from GetMixFormat".into())
            })?;

            // 20ms ring buffer in 100ns units (200_000) for ultra-low-latency loopback capture
            let buffer_duration_100ns: i64 = 200_000;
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
            unsafe { CoTaskMemFree(Some(mix_format_ptr as *const _)) };
            init_res.map_err(|e| AudioError::InitFailed(format!("IAudioClient::Initialize: {e}")))?;

            let capture_client: IAudioCaptureClient = unsafe {
                audio_client
                    .GetService()
                    .map_err(|e| AudioError::InitFailed(format!("GetService IAudioCaptureClient: {e}")))?
            };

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

        fn pump_wasapi_into_resampler(&mut self) -> Result<(), AudioError> {
            let Some(capture) = self.capture_client.clone() else {
                return Ok(());
            };

            // Drain up to 8 queued WASAPI endpoint buffers into the 48kHz resampler FIFO
            for _ in 0..8 {
                if self.resampler.out_pcm_bytes.len() >= self.resampler.packet_byte_len() * 8 {
                    break;
                }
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
                    let raw =
                        unsafe { std::slice::from_raw_parts(data_ptr as *const u8, byte_len) };
                    self.resampler
                        .push_endpoint_frames(Some(raw), num_frames as usize, pts);
                }

                let _ = unsafe { capture.ReleaseBuffer(num_frames) };
            }
            Ok(())
        }
    }

    impl AudioCaptureBackend for WasapiAudioCapturer {
        fn reconfigure_scope(&mut self, scope: AudioCaptureScope) -> Result<(), AudioError> {
            self.config.scope = scope;
            self.fallback.reconfigure_scope(scope)?;
            if let Err(err) = self.try_init_wasapi(scope) {
                warn!("WASAPI scope switch fell back to headless silent audio: {err}");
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
            if self.capture_client.is_none() {
                return self.fallback.read_next_packet();
            }

            if self.resampler.out_pcm_bytes.len() < self.resampler.packet_byte_len() {
                self.pump_wasapi_into_resampler()?;
            }

            let Some((payload, pts)) = self.resampler.pop_packet_bytes() else {
                return Ok(None);
            };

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
            }))
        }
    }

    /// Windows 10 Build 20348+ / Windows 11 Process Loopback (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`)
    /// COM activation via `mmdevapi.dll!ActivateAudioInterfaceAsync`.
    mod process_loopback {
        use super::*;

        const AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK: u32 = 1;
        const PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE: u32 = 0;
        const VT_BLOB: u16 = 65;
        const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

        const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
        const IID_IAGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
        const IID_ACTIVATE_COMPLETION_HANDLER: GUID =
            GUID::from_u128(0x41d949ab_9862_444a_80f6_c261334da5eb);

        #[repr(C)]
        struct AudioClientProcessLoopbackParams {
            target_process_id: u32,
            process_loopback_mode: u32,
        }

        #[repr(C)]
        struct AudioClientActivationParams {
            activation_type: u32,
            process_loopback_params: AudioClientProcessLoopbackParams,
        }

        #[repr(C)]
        struct RawBlob {
            cb_size: u32,
            p_blob_data: *mut u8,
        }

        #[repr(C)]
        struct RawPropVariantBlob {
            vt: u16,
            w_reserved1: u16,
            w_reserved2: u16,
            w_reserved3: u16,
            blob: RawBlob,
            _pad: usize,
        }

        #[repr(C)]
        struct AsyncOperationVtbl {
            query_interface:
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
            add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
            get_activate_result:
                unsafe extern "system" fn(*mut c_void, *mut HRESULT, *mut *mut c_void) -> HRESULT,
        }

        #[repr(C)]
        struct RawAsyncOperation {
            vtbl: *const AsyncOperationVtbl,
        }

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

        #[repr(C)]
        struct AgileCompletionHandler {
            vtbl: *const CompletionHandlerVtbl,
            ref_count: AtomicU32,
            tx: mpsc::SyncSender<Result<usize, String>>,
        }

        static HANDLER_VTBL: CompletionHandlerVtbl = CompletionHandlerVtbl {
            query_interface: handler_qi,
            add_ref: handler_add_ref,
            release: handler_release,
            activate_completed: handler_activate_completed,
        };

        unsafe extern "system" fn handler_qi(
            this: *mut AgileCompletionHandler,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> HRESULT {
            if ppv.is_null() || riid.is_null() {
                return HRESULT(0x8000_4003u32 as i32); // E_POINTER
            }
            let iid = unsafe { *riid };
            if iid == IID_IUNKNOWN
                || iid == IID_IAGILE_OBJECT
                || iid == IID_ACTIVATE_COMPLETION_HANDLER
            {
                unsafe {
                    *ppv = this as *mut c_void;
                    let _ = handler_add_ref(this);
                }
                HRESULT(0)
            } else {
                unsafe { *ppv = std::ptr::null_mut() };
                HRESULT(0x8000_4002u32 as i32) // E_NOINTERFACE
            }
        }

        unsafe extern "system" fn handler_add_ref(this: *mut AgileCompletionHandler) -> u32 {
            unsafe { (*this).ref_count.fetch_add(1, Ordering::Relaxed) + 1 }
        }

        unsafe extern "system" fn handler_release(this: *mut AgileCompletionHandler) -> u32 {
            let prev = unsafe { (*this).ref_count.fetch_sub(1, Ordering::AcqRel) };
            if prev == 1 {
                unsafe { drop(Box::from_raw(this)) };
                0
            } else {
                prev - 1
            }
        }

        unsafe extern "system" fn handler_activate_completed(
            this: *mut AgileCompletionHandler,
            op: *mut RawAsyncOperation,
        ) -> HRESULT {
            if op.is_null() {
                let _ = unsafe { &(*this).tx }.send(Err("null async operation".into()));
                return HRESULT(0);
            }
            let mut activate_hr = HRESULT(0);
            let mut activated_unk: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                ((*(*op).vtbl).get_activate_result)(
                    op as *mut c_void,
                    &mut activate_hr,
                    &mut activated_unk,
                )
            };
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
            let _ = unsafe { &(*this).tx }.send(result);
            HRESULT(0)
        }

        type PfnActivateAudioInterfaceAsync = unsafe extern "system" fn(
            device_interface_path: *const u16,
            riid: *const GUID,
            activation_params: *const RawPropVariantBlob,
            completion_handler: *mut c_void,
            activation_operation: *mut *mut RawAsyncOperation,
        ) -> HRESULT;

        pub fn try_activate_process_loopback(
            root_pid: u32,
        ) -> Result<(IAudioClient, IAudioCaptureClient), String> {
            let lib =
                unsafe { libloading::Library::new("mmdevapi.dll") }.map_err(|e| e.to_string())?;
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

            let (tx, rx) = mpsc::sync_channel::<Result<usize, String>>(1);
            let handler_ptr = Box::into_raw(Box::new(AgileCompletionHandler {
                vtbl: &HANDLER_VTBL,
                ref_count: AtomicU32::new(1),
                tx,
            }));

            let wide_path: Vec<u16> = "VAD\\Process_Loopback\0".encode_utf16().collect();
            let mut async_op: *mut RawAsyncOperation = std::ptr::null_mut();

            let hr = unsafe {
                activate_fn(
                    wide_path.as_ptr(),
                    &IAudioClient::IID,
                    &prop,
                    handler_ptr as *mut c_void,
                    &mut async_op,
                )
            };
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
            if !async_op.is_null() {
                unsafe {
                    ((*(*async_op).vtbl).release)(async_op as *mut c_void);
                }
            }
            let raw_ptr = res?;
            let unk: windows::core::IUnknown =
                unsafe { windows::core::IUnknown::from_raw(raw_ptr as *mut c_void) };
            let audio_client: IAudioClient = unk
                .cast()
                .map_err(|e| format!("cast IAudioClient: {e}"))?;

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

/// Instantiates the best available audio capture backend (WASAPI on Windows, virtual silent fallback elsewhere).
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
