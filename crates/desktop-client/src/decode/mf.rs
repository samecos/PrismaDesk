//! Media Foundation + D3D11 Compute Shader hardware decoder for Windows: Annex-B / AV1 OBU access
//! units in (`ChromaFormat::Yuv420` and `ChromaFormat::Yuv444DualNv12`), GPU-converted `RGBA8`
//! (`Vec<egui::Color32>`) frames out.
//!
//! - Uses the GPU driver's hardware MFT first (NVIDIA NVDEC, AMD AMF, Intel QSV), or Microsoft's
//!   D3D11VA-accelerated decoder attached to a shared D3D11 device.
//! - For `ChromaFormat::Yuv444DualNv12`, drives two parallel hardware MFT instances (`primary` +
//!   `aux`) sharing one `ID3D11Device` and reconstructs 1:1 subpixel YUV 4:4:4 -> `R8G8B8A8_UNORM`
//!   on the GPU via `D3d11ColorConverter::convert_dual_nv12_color32` (`CS_DualNv12To444Rgba`).
//! - Reads the already-converted `R8G8B8A8_UNORM` staging surface directly into `Vec<egui::Color32>`
//!   (`FrameSlot::publish_color32_with_meta`), eliminating the old 33.18 MB double CPU allocation
//!   and scalar `BGRA -> RGBA` swizzle.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use prismadesk_proto::{ChromaFormat, VideoCodec};
use tracing::{info, warn};
use windows::Win32::Graphics::Direct3D11::{ID3D11Multithread, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CLSID_MSH265DecoderMFT, IMF2DBuffer, IMFAttributes, IMFDXGIBuffer,
    IMFMediaBuffer, IMFSample, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_Wide, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_H265, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE,
    MF_SA_D3D11_AWARE, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_HARDWARE_URL_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{GUID, IUnknown, Interface};

use super::d3d11_csc::D3d11ColorConverter;
use super::{FrameSlot, KeyframeCallback, RECV_POLL};
use crate::av1;
use crate::mf::{self, ComGuard, DeviceManager};
use crate::pixel::{
    ColorMatrix, ColorRange, dual_nv12_to_color32_bt709_full, nv12_to_color32,
};
use crate::viewer::EncodedChunk;

/// Test hook: the decoder fails once it has published this many pictures.
#[cfg(test)]
pub(crate) static INJECT_FAILURE_AFTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(250);

fn fail(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |err| format!("{what}：{err}")
}

/// Returns `true` when this Windows machine supports Media Foundation hardware video decoding +
/// D3D11 `cs_5_0` GPU Dual-NV12 4:4:4 reconstruction (`CS_DualNv12To444Rgba`).
pub fn supports_d3d11_dual_nv12() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let Ok(_com) = mf::start() else {
            return false;
        };
        let Ok(manager) = mf::device_manager() else {
            return false;
        };
        if D3d11ColorConverter::new(manager.device()).is_err() {
            return false;
        }
        let has_hw_hevc = unsafe {
            mf::hardware_transform(
                MFT_CATEGORY_VIDEO_DECODER,
                Some(MFVideoFormat_HEVC),
                None,
                false,
            )
            .is_some()
        };
        if has_hw_hevc {
            return true;
        }
        let has_ms_d3d11va = unsafe {
            CoCreateInstance::<_, IMFTransform>(
                &CLSID_MSH265DecoderMFT,
                None::<&IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
            .is_ok()
                || CoCreateInstance::<_, IMFTransform>(
                    &CLSID_MSH264DecoderMFT,
                    None::<&IUnknown>,
                    CLSCTX_INPROC_SERVER,
                )
                .is_ok()
        };
        has_ms_d3d11va
    })
}

/// What the Media Foundation decoder hands back when it cannot continue.
pub struct Handback {
    /// The channel, still open, for the next decoder.
    pub rx: Receiver<EncodedChunk>,
    /// The newest keyframe of the stream that was being decoded, so the next decoder can start
    /// at once instead of waiting for the host's next keyframe.
    pub primed: Option<EncodedChunk>,
    pub reason: String,
}

/// Decodes with Media Foundation until the channel closes, stop is set, or the stream is one
/// Media Foundation cannot take.
#[allow(dead_code)]
pub fn run(
    rx: Receiver<EncodedChunk>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
) -> Result<(), Handback> {
    run_with_recovery(rx, slot, stop, None)
}

/// Like [`run`], with optional keyframe recovery callback when non-keyframe packets arrive before
/// a decoder session has been primed.
pub fn run_with_recovery(
    rx: Receiver<EncodedChunk>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
    on_need_keyframe: Option<KeyframeCallback>,
) -> Result<(), Handback> {
    let mut session: Option<Session> = None;
    let mut primed: Option<EncodedChunk> = None;
    let mut last_kf_req: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let chunk = match rx.recv_timeout(RECV_POLL) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        if chunk.is_keyframe {
            primed = Some(chunk.clone());
        }
        if session.is_none() && !chunk.is_keyframe && !chunk.is_intra_refresh {
            if let Some(cb) = &on_need_keyframe
                && last_kf_req
                    .is_none_or(|t| t.elapsed() >= KEYFRAME_REQUEST_COOLDOWN)
            {
                last_kf_req = Some(Instant::now());
                cb(chunk.track_id, chunk.frame_id);
            }
        }
        if let Err(reason) = feed(&mut session, &chunk, &slot) {
            return Err(Handback {
                rx,
                primed,
                reason,
            });
        }
    }
}

/// Feeds one encoded frame. An error means Media Foundation cannot take this stream at all.
fn feed(
    session: &mut Option<Session>,
    chunk: &EncodedChunk,
    slot: &Arc<FrameSlot>,
) -> Result<(), String> {
    if let Some(reason) = unsupported(chunk) {
        return Err(reason);
    }
    let current = session.as_ref().is_some_and(|s| s.matches(chunk));
    if !current {
        // A decoder can only start on a keyframe (or intra-refresh / AV1 sequence header) carrying parameter sets.
        if !chunk.is_keyframe && !chunk.is_intra_refresh {
            return Ok(());
        }
        // Release the old decoder before creating the new one: the GPU session must be free.
        *session = None;
        let started = Session::new(chunk, slot)?;
        info!(
            codec = ?chunk.codec,
            chroma = ?chunk.chroma,
            width = chunk.width,
            height = chunk.height,
            decoder = %started.decoder.name(),
            d3d11_csc = started.decoder.has_gpu_csc(),
            d3d11_aware = started.decoder.is_d3d11_aware(),
            hardware_url = %started.decoder.hardware_url(),
            "Media Foundation + D3D11 decoder started"
        );
        *session = Some(started);
    }
    session
        .as_mut()
        .expect("decoder session")
        .decode(chunk, slot)
}

/// Why Media Foundation cannot take this stream, if it cannot.
///
/// Media Foundation + `D3d11ColorConverter` natively supports both `ChromaFormat::Yuv420` and
/// `ChromaFormat::Yuv444DualNv12` on the GPU; single-stream `Yuv444Native` / `LosslessDirtyTile`
/// streams are handed off cleanly to `ffmpeg`.
fn unsupported(chunk: &EncodedChunk) -> Option<String> {
    match chunk.chroma {
        ChromaFormat::Yuv420 | ChromaFormat::Yuv444DualNv12 => None,
        other => Some(format!(
            "{:?} {:?} 流需要 ffmpeg（Media Foundation 硬件管线支持 Yuv420 与 Yuv444DualNv12）",
            chunk.codec, other
        )),
    }
}

/// One decoder session for one `(codec, chroma, width, height)` stream configuration.
struct Session {
    decoder: MfDecoder,
    codec: VideoCodec,
    chroma: ChromaFormat,
    width: u32,
    height: u32,
}

impl Session {
    fn new(chunk: &EncodedChunk, slot: &Arc<FrameSlot>) -> Result<Self, String> {
        let decoder = MfDecoder::new_for_chroma(chunk.codec, chunk.chroma, chunk.width, chunk.height)?;
        let pix_desc = match chunk.chroma {
            ChromaFormat::Yuv444DualNv12 => "Dual-NV12 4:4:4 -> D3D11 CS RGBA8",
            _ => "NV12 -> D3D11 CS RGBA8",
        };
        slot.set_decoder_info(
            format!("MF + D3D11 ({}, {:?})", decoder.name(), chunk.codec),
            decoder.has_gpu_csc(),
            pix_desc,
        );
        Ok(Self {
            decoder,
            codec: chunk.codec,
            chroma: chunk.chroma,
            width: chunk.width,
            height: chunk.height,
        })
    }

    fn matches(&self, chunk: &EncodedChunk) -> bool {
        self.codec == chunk.codec
            && self.chroma == chunk.chroma
            && self.width == chunk.width
            && self.height == chunk.height
    }

    fn decode(&mut self, chunk: &EncodedChunk, slot: &Arc<FrameSlot>) -> Result<(), String> {
        self.decoder.decode_chunk(chunk, slot)
    }
}

/// One decoded NV12 picture from a single MFT pipe.
///
/// For GPU surfaces, `_sample` and `_buffer` MUST stay alive until `D3d11ColorConverter` finishes
/// reading or copying the subresource slice, preventing the MFT from recycling that array slice.
#[allow(dead_code)]
enum DecodedNv12 {
    Gpu {
        _sample: IMFSample,
        _buffer: IMFMediaBuffer,
        texture: ID3D11Texture2D,
        subresource: u32,
        width: u32,
        height: u32,
        matrix: ColorMatrix,
        range: ColorRange,
    },
    Cpu {
        width: u32,
        height: u32,
        stride: usize,
        nv12: Vec<u8>,
        matrix: ColorMatrix,
        range: ColorRange,
    },
}

/// One Media Foundation MFT transform instance (either primary substream 0 or auxiliary substream 1).
struct MfPipe {
    name: String,
    transform: IMFTransform,
    output_sample: Option<IMFSample>,
    provides_samples: bool,
    codec: VideoCodec,
    width: u32,
    height: u32,
    matrix: ColorMatrix,
    range: ColorRange,
    next_pts: i64,
    d3d11_aware: bool,
    hardware_url: String,
    av1_scratch: Vec<u8>,
}

impl MfPipe {
    fn new(
        codec: VideoCodec,
        width: u32,
        height: u32,
        shared_manager: &DeviceManager,
    ) -> Result<Self, String> {
        let (subtypes, software): (Vec<GUID>, Option<GUID>) = match codec {
            VideoCodec::H264 => (vec![MFVideoFormat_H264], Some(CLSID_MSH264DecoderMFT)),
            VideoCodec::Hevc => (
                vec![MFVideoFormat_HEVC, MFVideoFormat_H265],
                Some(CLSID_MSH265DecoderMFT),
            ),
            VideoCodec::Av1 => (vec![MFVideoFormat_AV1], None),
        };

        // Enumerate GPU hardware MFTs with `use_d3d = false` so we attach `shared_manager`
        // ourselves — guaranteeing primary, aux, and `D3d11ColorConverter` all share ONE `ID3D11Device`!
        let mut chosen = None;
        for subtype in &subtypes {
            if let Some((transform, _, name)) = unsafe {
                mf::hardware_transform(MFT_CATEGORY_VIDEO_DECODER, Some(*subtype), None, false)
            } && mf::attach(&transform, shared_manager).is_ok()
            {
                chosen = Some((transform, name, *subtype));
                break;
            }
        }

        let (transform, name, subtype) = match chosen {
            Some(found) => found,
            None => {
                let Some(clsid) = software else {
                    return Err(format!("{codec:?} 没有可用的 Media Foundation 解码器"));
                };
                let transform: IMFTransform = unsafe {
                    CoCreateInstance(&clsid, None::<&IUnknown>, CLSCTX_INPROC_SERVER)
                }
                .map_err(fail("无法创建 Media Foundation 解码器"))?;
                mf::attach(&transform, shared_manager)
                    .map_err(|e| format!("无法给 Media Foundation 解码器提供共享 D3D11 设备：{e}"))?;
                (
                    transform,
                    "Microsoft D3D11VA decoder".to_string(),
                    subtypes[0],
                )
            }
        };

        let (d3d11_aware, hw_url) = match unsafe { transform.GetAttributes() } {
            Ok(attributes) => unsafe {
                let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
                (
                    attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0,
                    hardware_url(&attributes),
                )
            },
            Err(_) => (false, String::new()),
        };

        unsafe {
            set_input_type(&transform, subtype, width, height)?;
            set_output_type(&transform, width, height)?;
        }

        let info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(fail("查询解码输出流"))?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_sample = if provides_samples {
            None
        } else {
            Some(output_sample(width, height, info.cbSize)?)
        };
        let (matrix, range) = unsafe { colour_of(&transform) };
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .and_then(|()| transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))
                .map_err(fail("启动解码器"))?;
        }

        Ok(Self {
            name,
            transform,
            output_sample,
            provides_samples,
            codec,
            width,
            height,
            matrix,
            range,
            next_pts: 0,
            d3d11_aware,
            hardware_url: hw_url,
            av1_scratch: Vec::new(),
        })
    }

    fn decode_surfaces(&mut self, raw_bitstream: &[u8]) -> Result<Vec<DecodedNv12>, String> {
        let bitstream: &[u8] = if self.codec == VideoCodec::Av1 {
            if av1::sanitize_stream_for_ffmpeg(raw_bitstream, &mut self.av1_scratch) {
                &self.av1_scratch
            } else {
                raw_bitstream
            }
        } else {
            raw_bitstream
        };

        let len = bitstream.len();
        if len == 0 {
            return Ok(Vec::new());
        }
        if len > u32::MAX as usize {
            return Err(format!("码流单元太大：{len} 字节"));
        }

        let mut produced = Vec::new();
        let duration = 10_000_000i64 / 60;
        unsafe {
            let sample = MFCreateSample().map_err(fail("创建解码输入样本"))?;
            let buffer = MFCreateMemoryBuffer(len as u32).map_err(fail("创建解码输入缓冲"))?;
            let mut data = ptr::null_mut();
            buffer
                .Lock(&mut data, None, None)
                .map_err(fail("锁定解码输入缓冲"))?;
            ptr::copy_nonoverlapping(bitstream.as_ptr(), data, len);
            buffer.Unlock().map_err(fail("解锁解码输入缓冲"))?;
            buffer
                .SetCurrentLength(len as u32)
                .map_err(fail("设置解码输入长度"))?;
            sample.AddBuffer(&buffer).map_err(fail("绑定解码输入缓冲"))?;
            sample
                .SetSampleTime(self.next_pts * duration)
                .and_then(|()| sample.SetSampleDuration(duration))
                .map_err(fail("设置解码输入时间戳"))?;
            self.next_pts += 1;

            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    self.drain_into(&mut produced)?;
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(fail("解码器 ProcessInput"))?;
                }
                Err(err) => return Err(format!("解码器 ProcessInput 失败：{err}")),
            }
        }
        self.drain_into(&mut produced)?;
        Ok(produced)
    }

    fn drain_into(&mut self, out: &mut Vec<DecodedNv12>) -> Result<(), String> {
        loop {
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(match (&self.output_sample, self.provides_samples) {
                    (Some(sample), false) => Some(sample.clone()),
                    _ => None,
                }),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let outcome = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            match outcome {
                Ok(()) => {
                    let Some(sample) = sample else {
                        break;
                    };
                    let surf = self.extract_surface(sample)?;
                    out.push(surf);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.renegotiate()?,
                Err(err) => return Err(format!("解码器 ProcessOutput 失败：{err}")),
            }
        }
        Ok(())
    }

    fn renegotiate(&mut self) -> Result<(), String> {
        let mut index = 0;
        while index < 64 {
            let Ok(available) = (unsafe { self.transform.GetOutputAvailableType(0, index) }) else {
                break;
            };
            if unsafe { available.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
                let size = unsafe { available.GetUINT64(&MF_MT_FRAME_SIZE) }.ok();
                unsafe { self.transform.SetOutputType(0, &available, 0) }
                    .map_err(fail("更换解码输出类型"))?;
                if let Some(size) = size {
                    self.width = (size >> 32) as u32;
                    self.height = (size & 0xFFFF_FFFF) as u32;
                }
                (self.matrix, self.range) = unsafe { colour_of(&self.transform) };
                if !self.provides_samples {
                    self.output_sample = Some(output_sample(self.width, self.height, 0)?);
                }
                return Ok(());
            }
            index += 1;
        }
        Err("解码器在流变更后没有 NV12 输出类型".into())
    }

    fn extract_surface(&self, sample: IMFSample) -> Result<DecodedNv12, String> {
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(fail("读取解码输出缓冲"))?;
        if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
            let mut raw: *mut c_void = ptr::null_mut();
            unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
                .map_err(fail("取得解码输出纹理"))?;
            if raw.is_null() {
                return Err("解码输出没有纹理".into());
            }
            let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
            let subresource = unsafe { dxgi.GetSubresourceIndex() }.unwrap_or(0);
            return Ok(DecodedNv12::Gpu {
                _sample: sample,
                _buffer: buffer,
                texture,
                subresource,
                width: self.width,
                height: self.height,
                matrix: self.matrix,
                range: self.range,
            });
        }

        let (stride, nv12) = unsafe { self.copy_system_nv12(&buffer)? };
        Ok(DecodedNv12::Cpu {
            width: self.width,
            height: self.height,
            stride,
            nv12,
            matrix: self.matrix,
            range: self.range,
        })
    }

    unsafe fn copy_system_nv12(&self, buffer: &IMFMediaBuffer) -> Result<(usize, Vec<u8>), String> {
        let (width, height) = (self.width as usize, self.height as usize);
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!("解码输出尺寸无效：{width}x{height}"));
        }
        if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
            let mut scan0 = ptr::null_mut();
            let mut pitch = 0i32;
            if two_d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                let stride = pitch.unsigned_abs() as usize;
                if !scan0.is_null() && stride >= width {
                    let byte_len = stride * height * 3 / 2;
                    let bytes = std::slice::from_raw_parts(scan0, byte_len).to_vec();
                    let _ = two_d.Unlock2D();
                    return Ok((stride, bytes));
                }
                let _ = two_d.Unlock2D();
            }
        }
        let mut data = ptr::null_mut();
        let mut len = 0u32;
        buffer
            .Lock(&mut data, None, Some(&mut len))
            .map_err(fail("锁定解码输出缓冲"))?;
        let stride = len as usize / (height * 3 / 2);
        let ok = !data.is_null() && stride >= width;
        let copied = if ok {
            let byte_len = stride * height * 3 / 2;
            Some((stride, std::slice::from_raw_parts(data, byte_len).to_vec()))
        } else {
            None
        };
        let _ = buffer.Unlock();
        copied.ok_or_else(|| format!("解码输出缓冲太小：{len} 字节"))
    }
}

impl Drop for MfPipe {
    fn drop(&mut self) {
        let _ = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
        };
        let _ = unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0)
        };
    }
}

/// Media Foundation hardware video decoder supporting both single-stream `Yuv420` and paired
/// Dual-NV12 4:4:4 (`Yuv444DualNv12`) reconstructed on the GPU with `D3d11ColorConverter`.
pub struct MfDecoder {
    primary: MfPipe,
    aux: Option<MfPipe>,
    prim_queue: VecDeque<DecodedNv12>,
    aux_queue: VecDeque<DecodedNv12>,
    csc: Option<D3d11ColorConverter>,
    device_manager: Arc<DeviceManager>,
    _com: ComGuard,
    codec: VideoCodec,
    clean_width: u32,
    clean_height: u32,
    #[cfg(test)]
    published: u64,
    #[cfg(test)]
    fail_after: u64,
}

impl MfDecoder {
    /// Creates a single-stream (`Yuv420`) Media Foundation + D3D11 hardware decoder.
    #[allow(dead_code)]
    pub fn new(codec: VideoCodec, width: u32, height: u32) -> Result<Self, String> {
        Self::new_for_chroma(codec, ChromaFormat::Yuv420, width, height)
    }

    /// Creates a Media Foundation + D3D11 hardware decoder for either `ChromaFormat::Yuv420` or
    /// `ChromaFormat::Yuv444DualNv12` (two parallel MFT decoders sharing one `ID3D11Device`).
    pub fn new_for_chroma(
        codec: VideoCodec,
        chroma: ChromaFormat,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let com = mf::start()?;
        let manager = Arc::new(mf::device_manager()?);
        if let Ok(mt) = manager.device().cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let primary = MfPipe::new(codec, width, height, &manager)?;
        let aux = if chroma == ChromaFormat::Yuv444DualNv12 {
            Some(MfPipe::new(codec, width, height, &manager)?)
        } else {
            None
        };
        let csc = match D3d11ColorConverter::new(manager.device()) {
            Ok(conv) => Some(conv),
            Err(err) => {
                if chroma == ChromaFormat::Yuv444DualNv12 {
                    return Err(format!("无法初始化 D3D11 Dual-NV12 着色器：{err}"));
                }
                warn!(%err, "D3D11 compute CSC unavailable; falling back to CPU fixed-point CSC");
                None
            }
        };

        Ok(Self {
            primary,
            aux,
            prim_queue: VecDeque::with_capacity(4),
            aux_queue: VecDeque::with_capacity(4),
            csc,
            device_manager: manager,
            _com: com,
            codec,
            clean_width: width,
            clean_height: height,
            #[cfg(test)]
            published: 0,
            #[cfg(test)]
            fail_after: INJECT_FAILURE_AFTER.load(Ordering::Relaxed),
        })
    }

    pub fn name(&self) -> &str {
        &self.primary.name
    }

    pub fn has_gpu_csc(&self) -> bool {
        self.csc.is_some()
    }

    pub fn is_d3d11_aware(&self) -> bool {
        self.primary.d3d11_aware
    }

    pub fn hardware_url(&self) -> &str {
        &self.primary.hardware_url
    }

    /// Feeds one single-stream 4:2:0 access unit and publishes every decoded picture.
    #[allow(dead_code)]
    pub fn decode(&mut self, bitstream: &[u8], slot: &Arc<FrameSlot>) -> Result<(), String> {
        self.decode_single_with_meta(0, 0, 0, bitstream, slot)
    }

    /// Feeds paired Dual-NV12 (`substream 0` + `substream 1`) access units, hardware-decodes both
    /// on the shared D3D11 device, and reconstructs 4:4:4 `RGBA8` via `CS_DualNv12To444Rgba`.
    #[allow(dead_code)]
    pub fn decode_dual_nv12(
        &mut self,
        primary_bitstream: &[u8],
        aux_bitstream: &[u8],
        slot: &Arc<FrameSlot>,
    ) -> Result<(), String> {
        self.decode_dual_with_meta(0, 0, 0, primary_bitstream, aux_bitstream, slot)
    }

    /// Decodes an [`EncodedChunk`] (handling both `Yuv420` and `Yuv444DualNv12`).
    pub fn decode_chunk(
        &mut self,
        chunk: &EncodedChunk,
        slot: &Arc<FrameSlot>,
    ) -> Result<(), String> {
        self.clean_width = chunk.width;
        self.clean_height = chunk.height;
        let pts_us = slot.lookup_pts_hint(chunk.track_id, chunk.frame_id);

        if chunk.chroma == ChromaFormat::Yuv444DualNv12
            && let Some(aux_bytes) = chunk.aux_chroma_bitstream.as_deref().filter(|b| !b.is_empty())
        {
            return self.decode_dual_with_meta(
                chunk.track_id,
                chunk.frame_id,
                pts_us,
                &chunk.bitstream,
                aux_bytes,
                slot,
            );
        }

        self.decode_single_with_meta(
            chunk.track_id,
            chunk.frame_id,
            pts_us,
            &chunk.bitstream,
            slot,
        )
    }

    fn decode_single_with_meta(
        &mut self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        bitstream: &[u8],
        slot: &Arc<FrameSlot>,
    ) -> Result<(), String> {
        let t0 = Instant::now();
        let surfaces = self.primary.decode_surfaces(bitstream)?;
        for surf in surfaces {
            let (out_w, out_h, pixels) = match (&mut self.csc, &surf) {
                (
                    Some(csc),
                    DecodedNv12::Gpu {
                        texture,
                        subresource,
                        matrix,
                        range,
                        ..
                    },
                ) => csc.convert_single_nv12_color32(
                    texture,
                    *subresource,
                    self.clean_width,
                    self.clean_height,
                    *matrix,
                    *range,
                )?,
                (
                    Some(csc),
                    DecodedNv12::Cpu {
                        width,
                        height,
                        stride,
                        nv12,
                        matrix,
                        range,
                    },
                ) => {
                    let luma_bytes = *stride * (*height as usize);
                    let (luma, chroma) = nv12.split_at(luma_bytes);
                    let tex = csc.upload_cpu_nv12_to_gpu(
                        0,
                        *width,
                        *height,
                        luma,
                        *stride,
                        chroma,
                        *stride,
                    )?;
                    csc.convert_single_nv12_color32(
                        &tex,
                        0,
                        self.clean_width,
                        self.clean_height,
                        *matrix,
                        *range,
                    )?
                }
                (
                    None,
                    DecodedNv12::Cpu {
                        width,
                        height,
                        stride,
                        nv12,
                        matrix,
                        range,
                    },
                ) => {
                    let out_w = if self.clean_width > 0 {
                        self.clean_width.min(*width)
                    } else {
                        *width
                    };
                    let out_h = if self.clean_height > 0 {
                        self.clean_height.min(*height)
                    } else {
                        *height
                    };
                    let luma_bytes = *stride * (*height as usize);
                    let (luma, chroma) = nv12.split_at(luma_bytes);
                    let c32 = nv12_to_color32(
                        luma,
                        *stride,
                        chroma,
                        *stride,
                        out_w as usize,
                        out_h as usize,
                        *matrix,
                        *range,
                    );
                    (out_w, out_h, c32)
                }
                (None, DecodedNv12::Gpu { .. }) => {
                    return Err("GPU NV12 解码输出需要 D3d11ColorConverter".into());
                }
            };

            drop(surf);
            slot.record_decode_us(t0.elapsed().as_micros() as u32);
            slot.publish_color32_with_meta(
                track_id,
                frame_id,
                capture_pts_us,
                out_w,
                out_h,
                pixels,
            );
            #[cfg(test)]
            {
                self.published += 1;
                if self.published >= self.fail_after {
                    return Err("injected decoder failure".into());
                }
            }
        }
        Ok(())
    }

    fn decode_dual_with_meta(
        &mut self,
        track_id: u16,
        frame_id: u32,
        capture_pts_us: u64,
        primary_bitstream: &[u8],
        aux_bitstream: &[u8],
        slot: &Arc<FrameSlot>,
    ) -> Result<(), String> {
        if self.aux.is_none() {
            self.aux = Some(MfPipe::new(
                self.codec,
                self.clean_width,
                self.clean_height,
                &self.device_manager,
            )?);
        }
        let t0 = Instant::now();
        let prim_out = self.primary.decode_surfaces(primary_bitstream)?;
        let aux_out = self
            .aux
            .as_mut()
            .expect("aux MfPipe")
            .decode_surfaces(aux_bitstream)?;

        for s in prim_out {
            if self.prim_queue.len() >= 8 {
                self.prim_queue.pop_front();
            }
            self.prim_queue.push_back(s);
        }
        for s in aux_out {
            if self.aux_queue.len() >= 8 {
                self.aux_queue.pop_front();
            }
            self.aux_queue.push_back(s);
        }

        while !self.prim_queue.is_empty() && !self.aux_queue.is_empty() {
            let p_surf = self.prim_queue.pop_front().unwrap();
            let a_surf = self.aux_queue.pop_front().unwrap();

            let (out_w, out_h, pixels) = if let Some(csc) = &mut self.csc {
                let (p_tex, p_sub) = match &p_surf {
                    DecodedNv12::Gpu {
                        texture,
                        subresource,
                        ..
                    } => (texture.clone(), *subresource),
                    DecodedNv12::Cpu {
                        width,
                        height,
                        stride,
                        nv12,
                        ..
                    } => {
                        let (luma, chroma) = nv12.split_at(*stride * (*height as usize));
                        let t = csc.upload_cpu_nv12_to_gpu(
                            0,
                            *width,
                            *height,
                            luma,
                            *stride,
                            chroma,
                            *stride,
                        )?;
                        (t, 0)
                    }
                };
                let (a_tex, a_sub) = match &a_surf {
                    DecodedNv12::Gpu {
                        texture,
                        subresource,
                        ..
                    } => (texture.clone(), *subresource),
                    DecodedNv12::Cpu {
                        width,
                        height,
                        stride,
                        nv12,
                        ..
                    } => {
                        let (luma, chroma) = nv12.split_at(*stride * (*height as usize));
                        let t = csc.upload_cpu_nv12_to_gpu(
                            1,
                            *width,
                            *height,
                            luma,
                            *stride,
                            chroma,
                            *stride,
                        )?;
                        (t, 0)
                    }
                };
                csc.convert_dual_nv12_color32(
                    &p_tex,
                    p_sub,
                    &a_tex,
                    a_sub,
                    self.clean_width,
                    self.clean_height,
                )?
            } else {
                match (&p_surf, &a_surf) {
                    (
                        DecodedNv12::Cpu {
                            width: pw,
                            height: ph,
                            stride: ps,
                            nv12: p_nv12,
                            ..
                        },
                        DecodedNv12::Cpu {
                            width: aw,
                            height: ah,
                            stride: as_,
                            nv12: a_nv12,
                            ..
                        },
                    ) => {
                        let out_w = self.clean_width.min((*pw).min(*aw));
                        let out_h = self.clean_height.min((*ph).min(*ah));
                        let (py, puv) = p_nv12.split_at(*ps * (*ph as usize));
                        let (ay, auv) = a_nv12.split_at(*as_ * (*ah as usize));
                        let c32 = dual_nv12_to_color32_bt709_full(
                            py,
                            *ps,
                            puv,
                            *ps,
                            ay,
                            *as_,
                            auv,
                            *as_,
                            out_w as usize,
                            out_h as usize,
                        );
                        (out_w, out_h, c32)
                    }
                    _ => return Err("Dual-NV12 GPU 解码需要 D3d11ColorConverter".into()),
                }
            };

            drop(p_surf);
            drop(a_surf);
            slot.record_decode_us(t0.elapsed().as_micros() as u32);
            slot.publish_color32_with_meta(
                track_id,
                frame_id,
                capture_pts_us,
                out_w,
                out_h,
                pixels,
            );
            #[cfg(test)]
            {
                self.published += 1;
                if self.published >= self.fail_after {
                    return Err("injected decoder failure".into());
                }
            }
        }
        Ok(())
    }
}

/// The driver URL a transform was registered with, when it is a hardware transform.
unsafe fn hardware_url(attributes: &IMFAttributes) -> String {
    let mut buffer = [0u16; 260];
    if attributes
        .GetString(&MFT_ENUM_HARDWARE_URL_Attribute, &mut buffer, None)
        .is_err()
    {
        return String::new();
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// A pre-allocated output sample for transforms that do not provide their own.
fn output_sample(width: u32, height: u32, hint: u32) -> Result<IMFSample, String> {
    let padded = |value: u32| u64::from((value + 15) & !15);
    let size = (padded(width) * padded(height) * 3 / 2)
        .max(u64::from(hint))
        .min(u64::from(u32::MAX)) as u32;
    unsafe {
        let buffer = MFCreateMemoryBuffer(size).map_err(fail("创建解码输出缓冲"))?;
        let sample = MFCreateSample().map_err(fail("创建解码输出样本"))?;
        sample.AddBuffer(&buffer).map_err(fail("绑定解码输出缓冲"))?;
        Ok(sample)
    }
}

unsafe fn set_input_type(
    transform: &IMFTransform,
    subtype: GUID,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let input = MFCreateMediaType().map_err(fail("创建解码输入媒体类型"))?;
    input
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .and_then(|()| input.SetGUID(&MF_MT_SUBTYPE, &subtype))
        .and_then(|()| input.SetUINT64(&MF_MT_FRAME_SIZE, mf::packed(width, height)))
        .and_then(|()| input.SetUINT64(&MF_MT_FRAME_RATE, mf::packed(60, 1)))
        .and_then(|()| {
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        })
        .map_err(fail("设置解码输入类型"))?;
    transform
        .SetInputType(0, &input, 0)
        .map_err(fail("解码器不接受输入类型"))
}

/// Asks for NV12 at the given size; when the decoder refuses, takes its own NV12 type instead.
unsafe fn set_output_type(transform: &IMFTransform, width: u32, height: u32) -> Result<(), String> {
    let output = MFCreateMediaType().map_err(fail("创建解码输出媒体类型"))?;
    output
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .and_then(|()| output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
        .and_then(|()| output.SetUINT64(&MF_MT_FRAME_SIZE, mf::packed(width, height)))
        .and_then(|()| {
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        })
        .and_then(|()| output.SetUINT32(&MF_MT_DEFAULT_STRIDE, width))
        .map_err(fail("设置解码输出类型"))?;
    if transform.SetOutputType(0, &output, 0).is_ok() {
        return Ok(());
    }
    let mut index = 0;
    while index < 64 {
        let Ok(available) = transform.GetOutputAvailableType(0, index) else {
            break;
        };
        if available.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
            return transform
                .SetOutputType(0, &available, 0)
                .map_err(fail("解码器不接受 NV12 输出类型"));
        }
        index += 1;
    }
    Err("解码器不接受 NV12 输出类型".into())
}

/// PrismaDesk hosts (NVENC / AMF / QSV / VideoToolbox / MfEncoder) always encode in ITU-R BT.709;
/// Microsoft's H.264 MFT synthesizes a spurious `BT.601` tag on `< 720p` streams (e.g. small
/// Seamless RemoteApp windows) when SPS omits VUI, so we lock the matrix to `Bt709` and read the
/// stream's signaled nominal range (`Wide` = Full, otherwise Limited).
unsafe fn colour_of(transform: &IMFTransform) -> (ColorMatrix, ColorRange) {
    let Ok(media_type) = transform.GetOutputCurrentType(0) else {
        return (ColorMatrix::Bt709, ColorRange::Limited);
    };
    let range = match media_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) {
        Ok(value) if value == MFNominalRange_Wide.0 as u32 => ColorRange::Full,
        _ => ColorRange::Limited,
    };
    (ColorMatrix::Bt709, range)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use windows::Win32::Media::MediaFoundation::{
        CLSID_MSH264EncoderMFT, MF_MT_AVG_BITRATE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
        MF_MT_PIXEL_ASPECT_RATIO, eAVEncH264VProfile_High,
    };

    use crate::annexb::{AccessUnitSplitter, avcc_parameter_sets_to_annex_b, avcc_to_annex_b};
    use crate::host::win_mf::MfEncoder;
    use crate::pixel::rgba_to_dual_nv12_bt709_full;

    /// Encodes raw NV12 frames directly into Annex-B H.264 access units using Microsoft's
    /// system H.264 MFT encoder so we can encode arbitrary Dual-NV12 (`substream 0` + `substream 1`)
    /// bitstreams in unit tests without modifying `host/*`.
    fn encode_raw_nv12_h264(width: u32, height: u32, nv12_frame: &[u8], repeat: usize) -> Vec<Bytes> {
        let _com = mf::start().expect("MF start");
        let encoder: IMFTransform = unsafe {
            CoCreateInstance(
                &CLSID_MSH264EncoderMFT,
                None::<&IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .expect("create H.264 encoder MFT");

        unsafe {
            // Set H.264 output type first (as MFT encoders require)
            let out_mt = MFCreateMediaType().unwrap();
            out_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            out_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).unwrap();
            out_mt.SetUINT32(&MF_MT_AVG_BITRATE, 25_000_000).unwrap();
            out_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, mf::packed(width, height))
                .unwrap();
            out_mt
                .SetUINT64(&MF_MT_FRAME_RATE, mf::packed(60, 1))
                .unwrap();
            out_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, mf::packed(1, 1))
                .unwrap();
            out_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .unwrap();
            out_mt
                .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)
                .unwrap();
            // Request full-range nominal range on the bitstream VUI so H.264 preserves 0..255 Dual-NV12 bytes!
            let _ = out_mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_Wide.0 as u32);
            encoder.SetOutputType(0, &out_mt, 0).expect("SetOutputType H264");

            // Set NV12 input type
            let in_mt = MFCreateMediaType().unwrap();
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).unwrap();
            in_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).unwrap();
            in_mt
                .SetUINT64(&MF_MT_FRAME_SIZE, mf::packed(width, height))
                .unwrap();
            in_mt
                .SetUINT64(&MF_MT_FRAME_RATE, mf::packed(60, 1))
                .unwrap();
            in_mt
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, mf::packed(1, 1))
                .unwrap();
            in_mt
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .unwrap();
            in_mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, width).unwrap();
            let _ = in_mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_Wide.0 as u32);
            encoder.SetInputType(0, &in_mt, 0).expect("SetInputType NV12");

            encoder
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .unwrap();
            encoder
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .unwrap();
        }

        let seq_hdr: Vec<u8> = unsafe {
            encoder
                .GetOutputCurrentType(0)
                .ok()
                .and_then(|mt| {
                    let len = mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
                    let mut raw = vec![0u8; len as usize];
                    mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut raw, None).ok()?;
                    if raw.starts_with(&[0, 0, 0, 1]) || raw.starts_with(&[0, 0, 1]) {
                        Some(raw)
                    } else {
                        let converted = avcc_parameter_sets_to_annex_b(&raw);
                        (!converted.is_empty()).then_some(converted)
                    }
                })
                .unwrap_or_default()
        };

        let info = unsafe { encoder.GetOutputStreamInfo(0) }.unwrap();
        let provides = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let pre_sample = if provides {
            None
        } else {
            unsafe {
                let buf = MFCreateMemoryBuffer(info.cbSize.max(1 << 20)).unwrap();
                let s = MFCreateSample().unwrap();
                s.AddBuffer(&buf).unwrap();
                Some(s)
            }
        };

        let mut units = Vec::new();
        let mut splitter = AccessUnitSplitter::default();
        let dur = 10_000_000i64 / 60;

        let mut drain_enc = |units: &mut Vec<Bytes>| unsafe {
            loop {
                let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(pre_sample.clone()),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = encoder.ProcessOutput(0, &mut out_bufs, &mut status);
                let sample = ManuallyDrop::take(&mut out_bufs[0].pSample);
                match res {
                    Ok(()) => {
                        let Some(sample) = sample else { break };
                        let buf = sample.ConvertToContiguousBuffer().unwrap();
                        let mut ptr = ptr::null_mut();
                        let mut len = 0u32;
                        buf.Lock(&mut ptr, None, Some(&mut len)).unwrap();
                        let raw = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                        buf.Unlock().unwrap();
                        let annexb: Vec<u8> =
                            if raw.starts_with(&[0, 0, 0, 1]) || raw.starts_with(&[0, 0, 1]) {
                                raw
                            } else {
                                let mut out_bm = bytes::BytesMut::new();
                                if avcc_to_annex_b(&raw, &mut out_bm) {
                                    out_bm.to_vec()
                                } else {
                                    raw
                                }
                            };
                        let mut aus = Vec::new();
                        splitter.push(&annexb, &mut aus);
                        for (au_bytes, _is_kf) in aus {
                            if units.is_empty() && !seq_hdr.is_empty() {
                                let mut with_hdr = seq_hdr.clone();
                                with_hdr.extend_from_slice(&au_bytes);
                                units.push(Bytes::from(with_hdr));
                            } else {
                                units.push(au_bytes);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => panic!("test H264 encoder ProcessOutput failed: {e}"),
                }
            }
        };

        for pts in 0..repeat {
            unsafe {
                let sample = MFCreateSample().unwrap();
                let buf = MFCreateMemoryBuffer(nv12_frame.len() as u32).unwrap();
                let mut dst = ptr::null_mut();
                buf.Lock(&mut dst, None, None).unwrap();
                ptr::copy_nonoverlapping(nv12_frame.as_ptr(), dst, nv12_frame.len());
                buf.Unlock().unwrap();
                buf.SetCurrentLength(nv12_frame.len() as u32).unwrap();
                sample.AddBuffer(&buf).unwrap();
                sample.SetSampleTime(pts as i64 * dur).unwrap();
                sample.SetSampleDuration(dur).unwrap();
                if let Err(e) = encoder.ProcessInput(0, &sample, 0) {
                    if e.code() == MF_E_NOTACCEPTING {
                        drain_enc(&mut units);
                        encoder.ProcessInput(0, &sample, 0).unwrap();
                    } else {
                        panic!("test H264 ProcessInput failed: {e}");
                    }
                }
                drain_enc(&mut units);
            }
        }
        let mut tail_aus = Vec::new();
        splitter.finish(&mut tail_aus);
        for (tail_bytes, _is_kf) in tail_aus {
            if units.is_empty() && !seq_hdr.is_empty() {
                let mut with_hdr = seq_hdr.clone();
                with_hdr.extend_from_slice(&tail_bytes);
                units.push(Bytes::from(with_hdr));
            } else {
                units.push(tail_bytes);
            }
        }
        let _ = unsafe { encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
        let _ = unsafe { encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
        units
    }

    #[test]
    fn mf_decoder_hardware_decodes_dual_nv12_on_live_gpu_into_ready_frame() {
        let _guard = FAILURE_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            supports_d3d11_dual_nv12(),
            "RTX 5070 Ti Windows 11 machine must support D3D11 Dual-NV12 hardware decode"
        );

        let (width, height) = (320u32, 192u32);
        let (w, h) = (width as usize, height as usize);
        // 4 distinct saturated 4:4:4 quadrants (Red, Green, Blue, White) to verify end-to-end
        // hardware Dual-NV12 decode (`primary` MFT + `aux` MFT -> `CS_DualNv12To444Rgba` -> `ReadyFrame`).
        let mut src_rgba = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let px: [u8; 4] = match (x >= w / 2, y >= h / 2) {
                    (false, false) => [240, 20, 20, 255],   // Top-left: Red
                    (true, false) => [20, 230, 30, 255],    // Top-right: Green
                    (false, true) => [25, 40, 245, 255],    // Bottom-left: Blue
                    (true, true) => [245, 245, 245, 255],   // Bottom-right: White
                };
                src_rgba.extend_from_slice(&px);
            }
        }

        let mut prim_nv12 = Vec::new();
        let mut aux_nv12 = Vec::new();
        rgba_to_dual_nv12_bt709_full(&src_rgba, w, h, &mut prim_nv12, &mut aux_nv12);

        let prim_units = encode_raw_nv12_h264(width, height, &prim_nv12, 35);
        let aux_units = encode_raw_nv12_h264(width, height, &aux_nv12, 35);
        let count = prim_units.len().min(aux_units.len());
        assert!(count > 0, "encoded Dual-NV12 access units");

        let (tx, rx) = std::sync::mpsc::channel();
        let slot = FrameSlot::new(None);
        for i in 0..count {
            slot.record_pts_hint(1, (i + 1) as u32, (i as u64 + 1) * 16_666);
            tx.send(EncodedChunk {
                track_id: 1,
                frame_id: (i + 1) as u32,
                bitstream: prim_units[i].clone(),
                aux_chroma_bitstream: Some(aux_units[i].clone()),
                width,
                height,
                is_keyframe: i == 0,
                is_intra_refresh: false,
                codec: VideoCodec::H264,
                chroma: ChromaFormat::Yuv444DualNv12,
            })
            .unwrap();
        }
        drop(tx);

        run(rx, Arc::clone(&slot), Arc::new(AtomicBool::new(false)))
            .map_err(|h| h.reason)
            .expect("mf::run hardware Dual-NV12 decode");

        assert!(slot.decoded() > 0, "MfDecoder must publish ReadyFrames");
        let info = slot.decoder_info();
        assert!(info.hardware, "Dual-NV12 decode must use GPU D3D11 CSC: {info:?}");
        assert!(
            info.pixel_format.contains("Dual-NV12"),
            "unexpected pixel_format: {}",
            info.pixel_format
        );

        let ready = slot.take().expect("ReadyFrame available");
        assert_eq!((ready.width, ready.height), (width, height));
        let raw = ready.image.as_raw();
        let sample_px = |x: usize, y: usize| -> [u8; 4] {
            let off = (y * w + x) * 4;
            [raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]
        };

        let tl = sample_px(w / 4, h / 4);
        let tr = sample_px(w * 3 / 4, h / 4);
        let bl = sample_px(w / 4, h * 3 / 4);
        let br = sample_px(w * 3 / 4, h * 3 / 4);
        println!(
            "Dual-NV12 GPU decoded ReadyFrame samples: TL(Red)={tl:?} TR(Green)={tr:?} BL(Blue)={bl:?} BR(White)={br:?} backend={}",
            info.backend
        );
        assert!(tl[0] > 200 && tl[1] < 60 && tl[2] < 60, "TL expected Red, got {tl:?}");
        assert!(tr[1] > 190 && tr[0] < 60 && tr[2] < 70, "TR expected Green, got {tr:?}");
        assert!(bl[2] > 200 && bl[0] < 65 && bl[1] < 80, "BL expected Blue, got {bl:?}");
        assert!(br[0] > 215 && br[1] > 215 && br[2] > 215, "BR expected White, got {br:?}");
    }

    fn pattern(width: usize, height: usize) -> Vec<u8> {
        let mut frame = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                frame.extend_from_slice(&[
                    128,
                    (y * 255 / (height - 1)) as u8,
                    (x * 255 / (width - 1)) as u8,
                    255,
                ]);
            }
        }
        frame
    }

    fn roundtrip(label: &str, width: u32, height: u32) {
        let source = pattern(width as usize, height as usize);
        let mut encoder = match MfEncoder::new(width, height, 30, 6_000, 1) {
            Ok(encoder) => encoder,
            Err(err) => {
                println!("{label}: encoder: {err}");
                return;
            }
        };
        let mut units = Vec::new();
        for _ in 0..40 {
            match encoder.encode(&source) {
                Ok(frames) => units.extend(frames.into_iter().map(|frame| frame.bitstream)),
                Err(err) => {
                    println!("{label}: encode failed: {err}");
                    return;
                }
            }
        }
        let mut decoder = match MfDecoder::new(VideoCodec::H264, width, height) {
            Ok(decoder) => decoder,
            Err(err) => {
                println!("{label}: decoder: {err}");
                return;
            }
        };
        let slot = FrameSlot::new(None);
        let started = Instant::now();
        let mut fed = 0usize;
        for unit in &units {
            if let Err(err) = decoder.decode(unit, &slot) {
                println!("{label}: decode failed: {err}");
                return;
            }
            fed += 1;
        }
        let elapsed = started.elapsed();
        let Some(frame) = slot.take() else {
            println!("{label}: no decoded picture");
            return;
        };
        let rows = height as usize;
        let row_bytes = width as usize * 4;
        let stride = frame.width as usize * 4;
        let frame_pixels: Vec<u8> = frame
            .image
            .as_raw()
            .chunks_exact(4)
            .flat_map(|px| [px[2], px[1], px[0], px[3]])
            .collect();
        assert_eq!(frame.width, width);
        assert!(frame.height as usize >= rows);
        let mut sum = [0u64; 3];
        for row in 0..rows {
            let decoded = &frame_pixels[row * stride..row * stride + row_bytes];
            let expected = &source[row * row_bytes..(row + 1) * row_bytes];
            for (decoded, expected) in decoded.chunks_exact(4).zip(expected.chunks_exact(4)) {
                for channel in 0..3 {
                    sum[channel] +=
                        (i32::from(decoded[channel]) - i32::from(expected[channel])).unsigned_abs()
                            as u64;
                }
            }
        }
        let count = f64::from(width * height);
        println!(
            "{label}: decoder={} gpu_csc={} units={} fed={fed} decoded={} decode_ms_per_unit={:.2} size={}x{} mean_abs_error B={:.2} G={:.2} R={:.2}",
            decoder.name(),
            decoder.has_gpu_csc(),
            units.len(),
            slot.decoded(),
            elapsed.as_secs_f64() * 1000.0 / fed as f64,
            frame.width,
            frame.height,
            sum[0] as f64 / count,
            sum[1] as f64 / count,
            sum[2] as f64 / count,
        );
    assert!((sum[0] as f64 / count) < 12.0);
        assert!((sum[1] as f64 / count) < 12.0);
        assert!((sum[2] as f64 / count) < 12.0);
    }

    static FAILURE_HOOK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_roundtrip_decoder() {
        let _guard = FAILURE_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        roundtrip("decoder", 640, 360);
    }

    fn chunk(bitstream: &[u8], is_keyframe: bool, chroma: ChromaFormat) -> EncodedChunk {
        EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: Bytes::copy_from_slice(bitstream),
            aux_chroma_bitstream: None,
            width: 640,
            height: 360,
            is_keyframe,
            is_intra_refresh: false,
            codec: VideoCodec::H264,
            chroma,
        }
    }

    #[test]
    fn handback_of_an_unsupported_stream_keeps_its_keyframe_and_the_channel() {
        let (tx, rx) = std::sync::mpsc::channel();
        let keyframe = chunk(&[0, 0, 0, 1, 0x65], true, ChromaFormat::Yuv444Native);
        let following = chunk(&[0, 0, 0, 1, 0x41], false, ChromaFormat::Yuv444Native);
        tx.send(keyframe.clone()).expect("send");
        tx.send(following.clone()).expect("send");
        drop(tx);

        let handback = match run(rx, FrameSlot::new(None), Arc::new(AtomicBool::new(false))) {
            Err(handback) => handback,
            Ok(()) => panic!("a single-stream Yuv444Native stream must be handed back"),
        };
        assert!(
            handback.reason.contains("Yuv444Native"),
            "{}",
            handback.reason
        );
        let primed = handback.primed.expect("primed keyframe");
        assert_eq!(primed.bitstream, keyframe.bitstream);
        assert!(primed.is_keyframe);
        assert_eq!(primed.chroma, ChromaFormat::Yuv444Native);
        let next = handback.rx.try_recv().expect("the channel is still open");
        assert_eq!(next.bitstream, following.bitstream);
        assert!(handback.rx.try_recv().is_err(), "only what was sent remains");
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_midstream_failure_handback() {
        let _guard = FAILURE_HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (width, height) = (640u32, 360u32);
        let source = pattern(width as usize, height as usize);
        let mut encoder = MfEncoder::new(width, height, 30, 6_000, 1).expect("encoder");
        let mut chunks = Vec::new();
        for _ in 0..40 {
            for frame in encoder.encode(&source).expect("encode") {
                chunks.push(EncodedChunk {
                    track_id: 1,
                    frame_id: chunks.len() as u32 + 1,
                    bitstream: frame.bitstream,
                    aux_chroma_bitstream: None,
                    width,
                    height,
                    is_keyframe: frame.is_keyframe,
                    is_intra_refresh: false,
                    codec: VideoCodec::H264,
                    chroma: ChromaFormat::Yuv420,
                });
            }
        }
        let newest_keyframe = chunks
            .iter()
            .rev()
            .find(|chunk| chunk.is_keyframe)
            .cloned()
            .expect("a keyframe");
        let (tx, rx) = std::sync::mpsc::channel();
        for chunk in &chunks {
            tx.send(chunk.clone()).expect("send");
        }
        drop(tx);
        INJECT_FAILURE_AFTER.store(3, Ordering::SeqCst);
        let slot = FrameSlot::new(None);
        let handback = match run(rx, Arc::clone(&slot), Arc::new(AtomicBool::new(false))) {
            Err(handback) => handback,
            Ok(()) => panic!("the injected failure must end the session"),
        };
        INJECT_FAILURE_AFTER.store(u64::MAX, Ordering::SeqCst);
        let primed = handback.primed.expect("primed keyframe");
        let queued = handback.rx.try_iter().count();
        println!(
            "sent {} chunks, published {} frames before the failure, {} chunks still queued; reason={}",
            chunks.len(),
            slot.decoded(),
            queued,
            handback.reason
        );
        assert_eq!(primed.bitstream, newest_keyframe.bitstream);
        assert!(queued > 0, "the rest of the stream is still in the channel");
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_hardware_decoders() {
        let _com = mf::start().expect("Media Foundation start");
        for (label, subtype) in [
            ("H.264", MFVideoFormat_H264),
            ("HEVC", MFVideoFormat_HEVC),
            ("AV1", MFVideoFormat_AV1),
        ] {
            let found = unsafe {
                mf::hardware_transform(MFT_CATEGORY_VIDEO_DECODER, Some(subtype), None, false)
            };
            println!("{label}: {:?}", found.map(|(_, _, name)| name));
        }
    }
}
