//! Media Foundation decoder for the connecting side (Windows): Annex-B access units in, BGRA
//! frames out.
//!
//! The GPU's own decoder is used when its driver registers one with Media Foundation (Intel, AMD
//! and NVIDIA do), otherwise Microsoft's decoder, which itself runs on the GPU through D3D11VA
//! once it is given a D3D11 device. FFmpeg is only needed for what Media Foundation cannot take:
//! 4:4:4 streams, a codec without a decoder transform, or a decoder that fails on this machine.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};

use prismadesk_proto::{ChromaFormat, VideoCodec};
use tracing::info;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CLSID_MSH265DecoderMFT, IMF2DBuffer, IMFDXGIBuffer, IMFAttributes,
    IMFMediaBuffer, IMFSample, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample,
    MFMediaType_Video, MFNominalRange_Wide, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_H265, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFVideoTransferMatrix_BT601, MFVideoTransferMatrix_BT709, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_SA_D3D11_AWARE, MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_HARDWARE_URL_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{GUID, IUnknown, Interface};

use super::{DecodedFrame, FrameSlot, RECV_POLL};
use crate::mf::{self, ComGuard, DeviceManager};
use crate::pixel::{ColorMatrix, ColorRange, nv12_to_bgra};
use crate::viewer::EncodedChunk;

/// Test hook: the decoder fails once it has published this many pictures.
#[cfg(test)]
pub(crate) static INJECT_FAILURE_AFTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);

fn fail(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |err| format!("{what}：{err}")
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
pub fn run(
    rx: Receiver<EncodedChunk>,
    slot: Arc<FrameSlot>,
    stop: Arc<AtomicBool>,
) -> Result<(), Handback> {
    let mut session: Option<Session> = None;
    let mut primed: Option<EncodedChunk> = None;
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
        // A decoder can only start on a keyframe, which carries the parameter sets.
        if !chunk.is_keyframe {
            return Ok(());
        }
        // Release the old decoder before creating the new one: the GPU session must be free.
        *session = None;
        let started = Session::new(chunk)?;
        info!(
            codec = ?chunk.codec,
            width = chunk.width,
            height = chunk.height,
            decoder = %started.decoder.name,
            gpu = started.decoder.gpu.is_some(),
            d3d11_aware = started.decoder.d3d11_aware,
            hardware_url = %started.decoder.hardware_url,
            "Media Foundation decoder started on keyframe"
        );
        *session = Some(started);
    }
    session
        .as_mut()
        .expect("decoder session")
        .decode(chunk, slot)
}

/// Why Media Foundation cannot take this stream, if it cannot.
fn unsupported(chunk: &EncodedChunk) -> Option<String> {
    if chunk.chroma != ChromaFormat::Yuv420 {
        return Some(format!(
            "{:?} {:?} 流需要 ffmpeg（Media Foundation 只解 4:2:0）",
            chunk.codec, chunk.chroma
        ));
    }
    None
}

/// One decoder for one stream: the transform plus what it was started for.
struct Session {
    decoder: MfDecoder,
    codec: VideoCodec,
    width: u32,
    height: u32,
}

impl Session {
    fn new(chunk: &EncodedChunk) -> Result<Self, String> {
        Ok(Self {
            decoder: MfDecoder::new(chunk.codec, chunk.width, chunk.height)?,
            codec: chunk.codec,
            width: chunk.width,
            height: chunk.height,
        })
    }

    fn matches(&self, chunk: &EncodedChunk) -> bool {
        self.codec == chunk.codec && self.width == chunk.width && self.height == chunk.height
    }

    fn decode(&mut self, chunk: &EncodedChunk, slot: &Arc<FrameSlot>) -> Result<(), String> {
        self.decoder.decode(&chunk.bitstream, slot)
    }
}

/// A Media Foundation video decoder that outputs NV12, converted to BGRA on the CPU.
struct MfDecoder {
    name: String,
    transform: IMFTransform,
    /// Present when the decoder was given a D3D11 device, so its output is GPU textures.
    gpu: Option<GpuReadback>,
    /// Kept alive: the transform holds only a borrowed reference to the device manager.
    _device_manager: Option<DeviceManager>,
    _com: ComGuard,
    /// Pre-allocated output sample, for transforms that do not allocate their own.
    output_sample: Option<IMFSample>,
    provides_samples: bool,
    width: u32,
    height: u32,
    matrix: ColorMatrix,
    range: ColorRange,
    next_pts: i64,
    /// Whether the transform says it works with D3D11 surfaces.
    d3d11_aware: bool,
    /// The driver URL the transform was registered with; empty for a software transform.
    hardware_url: String,
    #[cfg(test)]
    published: u64,
    #[cfg(test)]
    fail_after: u64,
}

impl MfDecoder {
    fn new(codec: VideoCodec, width: u32, height: u32) -> Result<Self, String> {
        let com = mf::start()?;
        let (subtypes, software): (Vec<GUID>, Option<GUID>) = match codec {
            VideoCodec::H264 => (vec![MFVideoFormat_H264], Some(CLSID_MSH264DecoderMFT)),
            VideoCodec::Hevc => (
                vec![MFVideoFormat_HEVC, MFVideoFormat_H265],
                Some(CLSID_MSH265DecoderMFT),
            ),
            // Windows has no built-in software AV1 decoder; only a driver can provide one.
            VideoCodec::Av1 => (vec![MFVideoFormat_AV1], None),
        };

        // The GPU's own decoder first.
        let mut chosen = None;
        for subtype in &subtypes {
            if let Some((transform, manager, name)) = unsafe {
                mf::hardware_transform(MFT_CATEGORY_VIDEO_DECODER, Some(*subtype), None, true)
            } {
                chosen = Some((transform, manager, name, *subtype));
                break;
            }
        }
        let (transform, device_manager, name, subtype) = match chosen {
            Some(found) => found,
            None => {
                let Some(clsid) = software else {
                    return Err(format!("{codec:?} 没有可用的 Media Foundation 解码器"));
                };
                let transform: IMFTransform = unsafe {
                    CoCreateInstance(&clsid, None::<&IUnknown>, CLSCTX_INPROC_SERVER)
                }
                .map_err(fail("无法创建 Media Foundation 解码器"))?;
                // Microsoft's decoder runs on the GPU through D3D11VA as soon as it is given a
                // D3D11 device; without one it decodes on the CPU.
                // Without a D3D11 device Microsoft's decoder cannot hand its pictures to this
                // client at all, so that case is an error rather than a slower path.
                let manager = mf::device_manager()
                    .ok()
                    .filter(|manager| mf::attach(&transform, manager).is_ok())
                    .ok_or_else(|| "无法给 Media Foundation 解码器提供 D3D11 设备".to_string())?;
                (
                    transform,
                    Some(manager),
                    "Microsoft software decoder".to_string(),
                    subtypes[0],
                )
            }
        };

        let (d3d11_aware, hardware_url) = match unsafe { transform.GetAttributes() } {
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
        let gpu = match &device_manager {
            Some(manager) => Some(GpuReadback::new(manager)?),
            None => None,
        };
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
            gpu,
            _device_manager: device_manager,
            _com: com,
            output_sample,
            provides_samples,
            width,
            height,
            matrix,
            range,
            next_pts: 0,
            d3d11_aware,
            hardware_url,
            #[cfg(test)]
            published: 0,
            #[cfg(test)]
            fail_after: INJECT_FAILURE_AFTER.load(Ordering::Relaxed),
        })
    }

    /// Feeds one access unit and publishes every picture that became available.
    fn decode(&mut self, bitstream: &[u8], slot: &Arc<FrameSlot>) -> Result<(), String> {
        let len = bitstream.len();
        if len == 0 {
            return Ok(());
        }
        if len > u32::MAX as usize {
            return Err(format!("码流单元太大：{len} 字节"));
        }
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
                    // The input queue is full: free it by draining, then retry this frame.
                    self.drain(slot)?;
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(fail("解码器 ProcessInput"))?;
                }
                Err(err) => return Err(format!("解码器 ProcessInput 失败：{err}")),
            }
        }
        self.drain(slot)
    }

    fn drain(&mut self, slot: &Arc<FrameSlot>) -> Result<(), String> {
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
            // The array owns whatever sample it holds unless it is taken here; taking it on
            // every path keeps a failed call from leaking the pre-allocated sample.
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            match outcome {
                Ok(()) => {
                    let Some(sample) = sample else {
                        break;
                    };
                    self.publish(&sample, slot)?;
                    #[cfg(test)]
                    if self.published >= self.fail_after {
                        return Err("injected decoder failure".into());
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.renegotiate()?,
                Err(err) => return Err(format!("解码器 ProcessOutput 失败：{err}")),
            }
        }
        Ok(())
    }

    /// The decoder announces a new output format once it has parsed the first keyframe (only
    /// then does it know the real picture size): adopt its own NV12 type and size.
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

    /// Converts one decoded picture into BGRA and publishes it.
    fn publish(&mut self, sample: &IMFSample, slot: &Arc<FrameSlot>) -> Result<(), String> {
        let buffer =
            unsafe { sample.ConvertToContiguousBuffer() }.map_err(fail("读取解码输出缓冲"))?;
        let mut pixels = Vec::new();
        let (width, height) = match (&mut self.gpu, buffer.cast::<IMFDXGIBuffer>()) {
            (Some(gpu), Ok(dxgi)) => {
                let mut raw: *mut c_void = ptr::null_mut();
                unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
                    .map_err(fail("取得解码输出纹理"))?;
                if raw.is_null() {
                    return Err("解码输出没有纹理".into());
                }
                // The texture reference returned above is owned by this call.
                let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
                let subresource = unsafe { dxgi.GetSubresourceIndex() }.unwrap_or(0);
                gpu.read(
                    &texture,
                    subresource,
                    self.matrix,
                    self.range,
                    &mut pixels,
                )?
            }
            _ => unsafe { self.read_system_memory(&buffer, &mut pixels) }?,
        };
        slot.publish(DecodedFrame::bgra(width, height, pixels));
        #[cfg(test)]
        {
            self.published += 1;
        }
        Ok(())
    }

    /// Expands a system-memory NV12 picture, whose rows may be padded.
    unsafe fn read_system_memory(
        &self,
        buffer: &IMFMediaBuffer,
        out: &mut Vec<u8>,
    ) -> Result<(u32, u32), String> {
        let (width, height) = (self.width as usize, self.height as usize);
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!("解码输出尺寸无效：{width}x{height}"));
        }
        // A two-dimensional buffer states its row pitch itself.
        if let Ok(two_d) = buffer.cast::<IMF2DBuffer>() {
            let mut scan0 = ptr::null_mut();
            let mut pitch = 0i32;
            if two_d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                let stride = pitch.unsigned_abs() as usize;
                if !scan0.is_null() && stride >= width {
                    // NV12: luma rows first, then the interleaved chroma plane.
                    let luma = std::slice::from_raw_parts(scan0, stride * height);
                    let chroma =
                        std::slice::from_raw_parts(scan0.add(stride * height), stride * (height / 2));
                    nv12_to_bgra(
                        luma,
                        stride,
                        chroma,
                        stride,
                        width,
                        height,
                        self.matrix,
                        self.range,
                        out,
                    );
                    let _ = two_d.Unlock2D();
                    return Ok((self.width, self.height));
                }
                let _ = two_d.Unlock2D();
            }
        }
        // A plain memory buffer holds both planes back to back; its length gives the stride.
        let mut data = ptr::null_mut();
        let mut len = 0u32;
        buffer
            .Lock(&mut data, None, Some(&mut len))
            .map_err(fail("锁定解码输出缓冲"))?;
        let stride = len as usize / (height * 3 / 2);
        let ok = !data.is_null() && stride >= width;
        if ok {
            let luma = std::slice::from_raw_parts(data, stride * height);
            let chroma =
                std::slice::from_raw_parts(data.add(stride * height), stride * (height / 2));
            nv12_to_bgra(
                luma,
                stride,
                chroma,
                stride,
                width,
                height,
                self.matrix,
                self.range,
                out,
            );
        }
        let _ = buffer.Unlock();
        if ok {
            Ok((self.width, self.height))
        } else {
            Err(format!("解码输出缓冲太小：{len} 字节"))
        }
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        // Let the transform release its GPU session now instead of whenever its worker thread
        // notices; a driver allows only a few decoder sessions per process.
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    }
}

/// Reads decoded NV12 textures back from the GPU through a staging texture.
struct GpuReadback {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Staging texture and the size it was created for.
    staging: Option<(usize, usize, ID3D11Texture2D)>,
    /// What the last read saw: source texture size, array size, mip levels and mapped pitch.
    last: Option<(u32, u32, u32, u32, usize)>,
}

impl GpuReadback {
    fn new(manager: &DeviceManager) -> Result<Self, String> {
        let device = manager.device().clone();
        let context =
            unsafe { device.GetImmediateContext() }.map_err(fail("获取 D3D11 上下文"))?;
        Ok(Self {
            device,
            context,
            staging: None,
            last: None,
        })
    }

    /// Copies one decoded texture into out as BGRA and returns its size.
    fn read(
        &mut self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        matrix: ColorMatrix,
        range: ColorRange,
        out: &mut Vec<u8>,
    ) -> Result<(u32, u32), String> {
        let mut desc: D3D11_TEXTURE2D_DESC = unsafe { std::mem::zeroed() };
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(format!("解码输出纹理不是 NV12：{:?}", desc.Format));
        }
        let (width, height) = (desc.Width as usize, desc.Height as usize);
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!("解码输出纹理尺寸无效：{width}x{height}"));
        }
        if self.staging.as_ref().map(|(w, h, _)| (*w, *h)) != Some((width, height)) {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe { self.device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
                .map_err(fail("创建回读暂存纹理"))?;
            let staging = staging.ok_or_else(|| "创建回读暂存纹理失败".to_string())?;
            self.staging = Some((width, height, staging));
        }
        let Some((_, _, staging)) = self.staging.as_ref() else {
            return Err("没有回读暂存纹理".into());
        };
        unsafe {
            // CopySubresourceRegion (not CopyResource) also handles a texture array and a
            // non-zero subresource index, which is what a decoder hands out.
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, texture, subresource, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(fail("映射回读纹理"))?;
            let pitch = mapped.RowPitch as usize;
            let data = mapped.pData.cast::<u8>();
            self.last = Some((desc.Width, desc.Height, desc.ArraySize, desc.MipLevels, pitch));
            let result = if data.is_null() || pitch < width {
                Err("回读纹理没有可用的数据".to_string())
            } else {
                // NV12: luma rows first, then the interleaved chroma plane of half the height.
                let luma = std::slice::from_raw_parts(data, pitch * height);
                let chroma =
                    std::slice::from_raw_parts(data.add(pitch * height), pitch * (height / 2));
                nv12_to_bgra(
                    luma, pitch, chroma, pitch, width, height, matrix, range, out,
                );
                Ok((width as u32, height as u32))
            };
            self.context.Unmap(staging, 0);
            result
        }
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
    // A decoder pads the picture up to whole macroblocks, so the buffer must be large enough
    // for the padded size even though the media type names the unpadded one.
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
        // The output buffer is a plain memory buffer whose rows the decoder must stride over.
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

/// The colour matrix and range the decoder reports for its output; BT.709 limited when it says
/// nothing, which is what the host's own encoders produce.
unsafe fn colour_of(transform: &IMFTransform) -> (ColorMatrix, ColorRange) {
    let Ok(media_type) = transform.GetOutputCurrentType(0) else {
        return (ColorMatrix::Bt709, ColorRange::Limited);
    };
    let matrix = match media_type.GetUINT32(&MF_MT_YUV_MATRIX) {
        Ok(value) if value == MFVideoTransferMatrix_BT601.0 as u32 => ColorMatrix::Bt601,
        Ok(value) if value == MFVideoTransferMatrix_BT709.0 as u32 => ColorMatrix::Bt709,
        _ => ColorMatrix::Bt709,
    };
    let range = match media_type.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE) {
        Ok(value) if value == MFNominalRange_Wide.0 as u32 => ColorRange::Full,
        _ => ColorRange::Limited,
    };
    (matrix, range)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::host::win_mf::MfEncoder;
    use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_VIDEO_ENCODER, D3D11_USAGE_DEFAULT};

    /// A smooth gradient: 4:2:0 chroma subsampling does not blur it, so a faithful round trip
    /// only shows the rounding and coding error.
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

    /// Encodes the gradient with the Media Foundation encoder, decodes it again and reports how
    /// far the last decoded picture is from the source.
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
        // A decoder may pad the height up to a whole number of macroblocks, so only the
        // source-sized part of the picture is compared, row by row at the decoded row stride.
        let rows = height as usize;
        let row_bytes = width as usize * 4;
        let stride = frame.width as usize * 4;
        let frame_pixels: Vec<u8> = frame
            .image
            .as_raw()
            .chunks_exact(4)
            .flat_map(|px| [px[2], px[1], px[0], px[3]])
            .collect();
        if frame.width != width || (frame.height as usize) < rows || frame_pixels.len() < rows * stride
        {
            println!(
                "{label}: decoded {}x{} with {} bytes, expected at least {width}x{height}",
                frame.width,
                frame.height,
                frame_pixels.len()
            );
            return;
        }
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
        // A few known pixels show whether the picture is shifted, flipped or has its
        // channels swapped rather than merely slightly off.
        for (x, y) in [
            (0usize, 0usize),
            (width as usize - 1, 0),
            (0, height as usize - 1),
            (width as usize - 1, height as usize - 1),
            (width as usize / 2, height as usize / 2),
        ] {
            let at = y * stride + x * 4;
            println!(
                "  ({x},{y}) decoded {:?} expected {:?}",
                &frame_pixels[at..at + 4],
                &source[y * row_bytes + x * 4..y * row_bytes + x * 4 + 4]
            );
        }
        if let Some((tw, th, array, mips, pitch)) = decoder.gpu.as_ref().and_then(|g| g.last) {
            println!("  texture {tw}x{th} array={array} mips={mips} mapped_pitch={pitch}");
        }
        // Row and column profiles through the middle of the picture.
        let pixel = |x: usize, y: usize| frame_pixels[y * stride + x * 4..y * stride + x * 4 + 4].to_vec();
        let row_profile: Vec<String> = (0..8)
            .map(|i| {
                let x = (width as usize - 1) * i / 7;
                format!("x={x}:{:?}", pixel(x, 0))
            })
            .collect();
        let column_profile: Vec<String> = (0..8)
            .map(|i| {
                let y = (height as usize - 1) * i / 7;
                format!("y={y}:{:?}", pixel(width as usize / 2, y))
            })
            .collect();
        println!("  row y=0: {}", row_profile.join(" "));
        println!("  column x={}: {}", width / 2, column_profile.join(" "));
        let count = f64::from(width * height);
        println!(
            "{label}: decoder={} gpu_readback={} units={} fed={fed} decoded={} decode_ms_per_unit={:.2} size={}x{} mean_abs_error B={:.2} G={:.2} R={:.2}",
            decoder.name,
            decoder.gpu.is_some(),
            units.len(),
            slot.decoded(),
            elapsed.as_secs_f64() * 1000.0 / fed as f64,
            frame.width,
            frame.height,
            sum[0] as f64 / count,
            sum[1] as f64 / count,
            sum[2] as f64 / count,
        );
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_roundtrip_decoder() {
        roundtrip("decoder", 640, 360);
    }

    /// Reads back a texture this test filled itself, which tells whether the GPU readback path
    /// (staging copy, pitch, chroma plane offset) reproduces a known picture.
    fn chunk(bitstream: &[u8], is_keyframe: bool, chroma: ChromaFormat) -> EncodedChunk {
        EncodedChunk {
            track_id: 1,
            frame_id: 1,
            bitstream: bytes::Bytes::copy_from_slice(bitstream),
            aux_chroma_bitstream: None,
            width: 640,
            height: 360,
            is_keyframe,
            is_intra_refresh: false,
            codec: VideoCodec::H264,
            chroma,
        }
    }

    /// A stream Media Foundation cannot take is handed back at its first frame, with the
    /// keyframe it needs and with nothing lost from the channel.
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
            Ok(()) => panic!("a 4:4:4 stream must be handed back"),
        };
        assert!(handback.reason.contains("Yuv444Native"), "{}", handback.reason);
        let primed = handback.primed.expect("primed keyframe");
        assert_eq!(primed.bitstream, keyframe.bitstream);
        assert!(primed.is_keyframe);
        assert_eq!(primed.chroma, ChromaFormat::Yuv444Native);
        // What followed the keyframe was not consumed by the failed decoder.
        let next = handback.rx.try_recv().expect("the channel is still open");
        assert_eq!(next.bitstream, following.bitstream);
        assert!(handback.rx.try_recv().is_err(), "only what was sent remains");
    }

    /// Fails the decoder in the middle of a real stream and checks what the next decoder gets.
    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_midstream_failure_handback() {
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
    fn probe_readback_of_known_texture() {
        let _com = mf::start().expect("Media Foundation start");
        let manager = mf::device_manager().expect("device manager");
        let mut readback = GpuReadback::new(&manager).expect("readback");
        let (width, height) = (640u32, 368u32);
        // A grey ramp that keeps changing down the picture, with neutral chroma.
        let mut nv12 = vec![0u8; (width * height * 3 / 2) as usize];
        for row in 0..height as usize {
            for col in 0..width as usize {
                nv12[row * width as usize + col] =
                    (16 + col * 200 / (width as usize - 1) + row * 16 / height as usize) as u8;
            }
        }
        nv12[(width * height) as usize..].fill(128);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_VIDEO_ENCODER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe { manager.device().CreateTexture2D(&desc, None, Some(&mut texture)) }.expect("texture");
        let texture = texture.expect("texture");
        let context = unsafe { manager.device().GetImmediateContext() }.expect("context");
        unsafe {
            context.UpdateSubresource(
                &texture,
                0,
                None,
                nv12.as_ptr().cast(),
                width,
                nv12.len() as u32,
            );
        }
        let mut decoded = Vec::new();
        let size = readback
            .read(&texture, 0, ColorMatrix::Bt709, ColorRange::Limited, &mut decoded)
            .expect("read");
        let mut expected = Vec::new();
        let (luma, chroma) = nv12.split_at((width * height) as usize);
        nv12_to_bgra(
            luma,
            width as usize,
            chroma,
            width as usize,
            width as usize,
            height as usize,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut expected,
        );
        let mut worst = 0i32;
        let mut differing = 0usize;
        for (a, b) in decoded.chunks_exact(4).zip(expected.chunks_exact(4)) {
            for channel in 0..3 {
                let diff = (i32::from(a[channel]) - i32::from(b[channel])).abs();
                worst = worst.max(diff);
                differing += usize::from(diff != 0);
            }
        }
        println!(
            "readback: size={size:?} expected={width}x{height} bytes={} worst_channel_diff={worst} differing_samples={differing} last={:?}",
            decoded.len(),
            readback.last
        );
    }

    /// Hands the Media Foundation encoder's own bitstream to ffmpeg, an independent decoder, to
    /// see whether the encoder produced the whole picture.
    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_encoder_stream_in_ffmpeg() {
        let Some(ffmpeg) = crate::decode::find_ffmpeg("") else {
            println!("ffmpeg not found");
            return;
        };
        let (width, height) = (640u32, 360u32);
        let source = pattern(width as usize, height as usize);
        let flag = |name: &str| std::env::var(name).is_ok_and(|value| value != "0");
        let (low_latency, default_stride, realtime) = (
            flag("PRISMADESK_MF_LOW_LATENCY"),
            flag("PRISMADESK_MF_DEFAULT_STRIDE"),
            flag("PRISMADESK_MF_REALTIME"),
        );
        println!("low_latency={low_latency} default_stride={default_stride} realtime={realtime}");
        let mut encoder = MfEncoder::software_with(
            width,
            height,
            30,
            6_000,
            1,
            low_latency,
            default_stride,
            realtime,
        )
        .expect("encoder");
        let mut stream = Vec::new();
        let mut units = 0usize;
        let mut first_output = None;
        for index in 0..40 {
            match encoder.encode(&source) {
                Ok(frames) => {
                    if first_output.is_none() && !frames.is_empty() {
                        first_output = Some(index);
                    }
                    units += frames.len();
                    for frame in frames {
                        stream.extend_from_slice(&frame.bitstream);
                    }
                }
                Err(err) => {
                    println!("encode failed: {err}");
                    return;
                }
            }
        }
        println!(
            "encoded {units} access units, {} bytes, first output at input frame {first_output:?}",
            stream.len()
        );
        let mut child = std::process::Command::new(&ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "h264",
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
                "-vf",
                &format!("scale={width}:{height},format=bgra"),
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn ffmpeg");
        {
            use std::io::Write;
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(&stream)
                .expect("write");
        }
        let output = child.wait_with_output().expect("ffmpeg output");
        let decoded = output.stdout;
        if decoded.len() != source.len() {
            println!(
                "ffmpeg decoded {} bytes, expected {}",
                decoded.len(),
                source.len()
            );
            return;
        }
        let mut sum = [0u64; 3];
        for (a, b) in decoded.chunks_exact(4).zip(source.chunks_exact(4)) {
            for channel in 0..3 {
                sum[channel] +=
                    (i32::from(a[channel]) - i32::from(b[channel])).unsigned_abs() as u64;
            }
        }
        // The same gradient through the CPU colour conversion, to rule it out.
        let mut nv12 = Vec::new();
        crate::pixel::bgra_to_nv12(
            &source,
            width as usize,
            height as usize,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut nv12,
        );
        let luma_at = |x: usize, y: usize| nv12[y * width as usize + x];
        println!(
            "nv12 luma at x=320: y=0:{} y=90:{} y=180:{} y=270:{} y=359:{} (len {})",
            luma_at(320, 0),
            luma_at(320, 90),
            luma_at(320, 180),
            luma_at(320, 270),
            luma_at(320, 359),
            nv12.len()
        );
        let count = f64::from(width * height);
        let at = |x: usize, y: usize| decoded[y * width as usize * 4 + x * 4..][..4].to_vec();
        println!(
            "ffmpeg on the MF encoder stream: mean_abs_error B={:.2} G={:.2} R={:.2}",
            sum[0] as f64 / count,
            sum[1] as f64 / count,
            sum[2] as f64 / count
        );
        for (x, y) in [(0usize, 0usize), (320, 0), (320, 180), (320, 359)] {
            println!("  ({x},{y}) decoded {:?} expected {:?}", at(x, y), &source[y * width as usize * 4 + x * 4..][..4]);
        }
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
