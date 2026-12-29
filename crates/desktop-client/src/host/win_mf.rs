//! Media Foundation H.264 encoder for the Windows host: CPU BGRA frames in, Annex-B access
//! units out.
//!
//! The system H.264 encoder runs on the GPU when it is given a D3D11 device manager (Intel, AMD
//! and NVIDIA all ship one) and falls back to Microsoft's software encoder otherwise, so no
//! machine needs an external `ffmpeg` to be controlled.
//!
//! Entry point is `MfEncoder`: `new` prefers a GPU transform registered with Media Foundation
//! (with a D3D11 device manager attached) and otherwise creates `CLSID_MSH264EncoderMFT`;
//! `probe` verifies at startup that a keyframe can actually be produced. Each encoder keeps
//! its thread's COM / Media Foundation guard alive, converts BGRA to NV12 (BT.709, limited
//! range), submits either system-memory samples or fresh D3D11 NV12 textures, and drains
//! output samples as Annex-B access units with SPS/PPS placed in front of keyframes that
//! lack them. If a GPU transform refuses its first frame, `encode` swaps in the software
//! encoder and retries.

use std::mem::ManuallyDrop;
use std::ptr;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use prismadesk_proto::{ChromaFormat, VideoCodec};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncVideoForceKeyFrame,
    ICodecAPI, IMFSample, IMFTransform,
    MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_NV12,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_LEVEL,
    MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MFT_CATEGORY_VIDEO_ENCODER, MF_LOW_LATENCY, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFVideoInterlace_Progressive, eAVEncH264VProfile_High,
};
use tracing::{info, warn};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_VIDEO_ENCODER, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::MFCreateDXGISurfaceBuffer;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{IUnknown, Interface};

use super::backend::{EncodedFrame, format_tag};
use crate::annexb::{
    AccessUnitSplitter, avcc_parameter_sets_to_annex_b, avcc_to_annex_b, nal_type, nal_units,
};
use crate::mf::{self, ComGuard, DeviceManager};
use crate::pixel::{ColorMatrix, ColorRange, bgra_to_nv12};

/// Builds an error-mapping closure that labels a Media Foundation error with `what`.
fn fail(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |err| format!("{what}：{err}")
}

/// Returns `true` when `bytes` begins with a 4-byte or 3-byte Annex-B start code.
fn starts_with_start_code(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0, 0, 0, 1]) || bytes.starts_with(&[0, 0, 1])
}

/// How frames reach the transform: GPU encoders take D3D11 textures, software ones system memory.
enum Input {
    /// Input is copied into a Media Foundation memory buffer.
    Cpu,
    /// Input is uploaded into a small ring of reusable D3D11 NV12 textures created on `device`
    /// with `context`, avoiding per-frame `CreateTexture2D` allocation while keeping recent
    /// in-flight surfaces untouched.
    Gpu {
        /// D3D11 device that creates the NV12 input textures.
        device: ID3D11Device,
        /// Immediate context used to upload each frame.
        context: ID3D11DeviceContext,
        /// Ring buffer of reusable NV12 textures sized to `(width, height)`.
        textures: Vec<ID3D11Texture2D>,
        /// Next ring slot to populate.
        next_slot: usize,
    },
}

/// Media Foundation H.264 encoder wrapping one `IMFTransform`.
///
/// Owns the COM / Media Foundation guard for the thread that created it (the session media
/// thread) and must stay on that thread. Produces single-substream H.264 4:2:0 Annex-B access
/// units with monotonically increasing frame ids starting at `first_frame_id`.
pub struct MfEncoder {
    /// Encoder MFT driven through `ProcessInput` / `ProcessOutput`.
    transform: IMFTransform,
    /// Input path (system memory or D3D11 texture), fixed at construction.
    input: Input,
    /// Bind flags of the NV12 textures handed to a GPU encoder.
    bind_flags: u32,
    /// Kept alive: the transform holds only a borrowed reference to the device manager.
    _device_manager: Option<DeviceManager>,
    /// Keeps COM initialised on this thread and Media Foundation started while the encoder lives.
    _com: ComGuard,
    /// Pre-allocated output sample, for transforms that do not allocate their own.
    output_sample: Option<IMFSample>,
    /// Whether the transform allocates its own output samples
    /// (`MFT_OUTPUT_STREAM_PROVIDES_SAMPLES`).
    provides_samples: bool,
    /// SPS / PPS in Annex-B form when the transform delivers them outside the samples.
    sequence_header: Vec<u8>,
    /// Splits output bytestreams into complete Annex-B access units.
    splitter: AccessUnitSplitter,
    /// Reused NV12 conversion buffer for the current frame.
    nv12: Vec<u8>,
    /// Even frame width in pixels, at least 16.
    width: u32,
    /// Even frame height in pixels, at least 16.
    height: u32,
    /// Frame rate in frames per second, clamped to `15..=360`; sets the sample duration.
    fps: u16,
    /// Target average bitrate in kbit/s, clamped to `500..=500_000`.
    kbps: u32,
    /// Input sample counter; the timestamp in 100 ns units is `next_pts * duration`.
    next_pts: i64,
    /// Frame id assigned to the next access unit returned by `drain`.
    next_frame_id: u32,
    /// True when created from a GPU transform with a D3D11 device manager attached; only such
    /// encoders attempt the first-frame software fallback in `encode`.
    hardware: bool,
    /// True once at least one access unit has come out of the transform.
    produced: bool,
}

impl MfEncoder {
    /// True when this machine can really encode with Media Foundation. Creating the transform
    /// is not proof, so a few frames are encoded and at least one keyframe has to come out.
    /// Returns `true` when this machine can really encode with Media Foundation.
    ///
    /// Creating the transform is not proof, so grey 320x180 frames are encoded at 30 fps and
    /// 1_000 kbit/s for up to two seconds and the probe succeeds only once a keyframe comes
    /// out. A construction or encode error logs a warning and returns `false`.
    pub fn probe() -> bool {
        let (width, height) = (320u32, 180u32);
        let Ok(mut encoder) = Self::new(width, height, 30, 1_000, 1) else {
            return false;
        };
        let frame = vec![128u8; (width * height * 4) as usize];
        let deadline = Instant::now() + Duration::from_millis(2_000);
        while Instant::now() < deadline {
            match encoder.encode(&frame) {
                Ok(frames) if frames.iter().any(|frame| frame.is_keyframe) => return true,
                Ok(_) => {}
                Err(err) => {
                    warn!(%err, "Media Foundation encoder probe failed");
                    return false;
                }
            }
        }
        false
    }

    /// Creates a Media Foundation H.264 encoder for `width` x `height` at `fps` and `kbps`.
    ///
    /// `first_frame_id` is the id given to the first output access unit. A GPU transform
    /// registered with Media Foundation is preferred (with a D3D11 device manager attached);
    /// when none is found the Microsoft software encoder is created. Dimensions are rounded
    /// down to even and must be at least 16x16; `fps` is clamped to `15..=360` and `kbps` to
    /// `500..=500_000`.
    ///
    /// # Errors
    ///
    /// Returns an error when COM / Media Foundation cannot be initialised, the transform
    /// cannot be created, or the encoder rejects the requested stream parameters.
    pub fn new(
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        first_frame_id: u32,
    ) -> Result<Self, String> {
        // Media Foundation and COM must be up before anything is enumerated or created.
        let com = mf::start()?;
        // A synchronous GPU encoder registered with Media Foundation first (Intel, AMD and NVIDIA
        // all register one). Asynchronous MFTs are skipped (`allow_async = false`): `MfEncoder`
        // has no `IMFMediaEventGenerator` pump, and releasing an unlocked async MFT (such as
        // `nvEncMFTH264x`) races its internal `RTWorkQ` callbacks and can crash the process.
        // Whether the transform really encodes is only known at the first frame, where
        // encode() switches to the software encoder if it does not.
        // SAFETY: Media Foundation was started just above on this thread, which is what
        // `hardware_transform` requires for enumerating and activating transforms.
        if let Some((transform, manager, name)) = unsafe {
            mf::hardware_transform(
                MFT_CATEGORY_VIDEO_ENCODER,
                None,
                Some(MFVideoFormat_H264),
                true,
                false,
            )
        } {
            let encoder =
                Self::with_transform(transform, manager, com, width, height, fps, kbps, first_frame_id)?;
            info!(encoder = %name, "Media Foundation H.264 encoder selected (GPU)");
            return Ok(encoder);
        }
        Self::software(width, height, fps, kbps, first_frame_id)
    }

    /// Microsoft's own H.264 encoder, which every Windows machine has.
    ///
    /// Instantiated in-process from `CLSID_MSH264EncoderMFT` without a D3D11 device manager, so
    /// it consumes system-memory frames.
    ///
    /// # Errors
    ///
    /// Returns an error when COM / Media Foundation cannot be started or the encoder class
    /// cannot be created.
    fn software(
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        first_frame_id: u32,
    ) -> Result<Self, String> {
        let com = mf::start()?;
        // SAFETY: COM was initialised on this thread just above; the class is an in-process
        // COM class and the returned interface is reference counted by `windows-rs`.
        let transform: IMFTransform = unsafe {
            CoCreateInstance(
                &CLSID_MSH264EncoderMFT,
                None::<&IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .map_err(fail("无法创建 Media Foundation H.264 编码器"))?;
        let encoder =
            Self::with_transform(transform, None, com, width, height, fps, kbps, first_frame_id)?;
        info!("Media Foundation H.264 encoder selected (Microsoft software encoder)");
        Ok(encoder)
    }

    /// Test hook: builds the software encoder with explicit `low_latency`, `default_stride` and
    /// `realtime` options instead of the production defaults.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn software_with(
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        first_frame_id: u32,
        low_latency: bool,
        default_stride: bool,
        realtime: bool,
    ) -> Result<Self, String> {
        let com = mf::start()?;
        // SAFETY: COM was initialised on this thread just above; the class is an in-process
        // COM class and the returned interface is reference counted by `windows-rs`.
        let transform: IMFTransform = unsafe {
            CoCreateInstance(
                &CLSID_MSH264EncoderMFT,
                None::<&IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .map_err(fail("无法创建 Media Foundation H.264 编码器"))?;
        Self::with_options(
            transform,
            None,
            com,
            width,
            height,
            fps,
            kbps,
            first_frame_id,
            low_latency,
            default_stride,
            realtime,
        )
    }

    /// Test hook: the GPU transform without a D3D11 device manager, which makes it read its
    /// input from system memory.
    ///
    /// `hardware_transform` returns no manager when D3D is not requested, so the resulting
    /// encoder uses the CPU input path and reports itself as non-hardware.
    ///
    /// # Errors
    ///
    /// Returns an error when no hardware H.264 encoder is registered or configuration fails.
    #[cfg(test)]
    fn hardware_without_d3d(
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        first_frame_id: u32,
    ) -> Result<Self, String> {
        let com = mf::start()?;
        // SAFETY: Media Foundation was started just above on this thread, which is what
        // `hardware_transform` requires for enumerating and activating transforms.
        let Some((transform, manager, _)) = (unsafe {
            mf::hardware_transform(
                MFT_CATEGORY_VIDEO_ENCODER,
                None,
                Some(MFVideoFormat_H264),
                false,
                false,
            )
        }) else {
            return Err("没有硬件 H.264 编码器".into());
        };
        Self::with_transform(transform, manager, com, width, height, fps, kbps, first_frame_id)
    }

    /// Configures an already created transform (the constructor above picks one; the tests also
    /// build the software transform directly).
    ///
    /// Uses the production defaults: low latency is not requested (see the note below),
    /// `MF_MT_DEFAULT_STRIDE` is set for one-dimensional CPU buffers, and real-time mode is
    /// left off.
    ///
    /// # Errors
    ///
    /// Returns the error from `with_options` when the stream parameters are invalid or the
    /// transform rejects them.
    fn with_transform(
        transform: IMFTransform,
        device_manager: Option<DeviceManager>,
        com: ComGuard,
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        first_frame_id: u32,
    ) -> Result<Self, String> {
        // Low latency is deliberately not requested: Microsoft's software encoder then reads
        // only the top of a one-dimensional input buffer and repeats one row below it.
        Self::with_options(
            transform,
            device_manager,
            com,
            width,
            height,
            fps,
            kbps,
            first_frame_id,
            false,
            true,
            false,
        )
    }

    /// Common constructor behind `with_transform` and the test hooks.
    ///
    /// Rounds `width` and `height` down to even values, clamps `fps` to `15..=360` and `kbps`
    /// to `500..=500_000`, and rejects frames smaller than 16x16. A `Some` device manager
    /// selects the GPU input path (`Input::Gpu`) and marks the encoder as hardware. The
    /// transform's output-stream information decides whether an output sample must be
    /// pre-allocated (with a buffer of at least `max(info.cbSize, 4 MiB)`), and the initial
    /// SPS/PPS are read from its output type. `low_latency`, `default_stride` and `realtime`
    /// toggle the corresponding optional encoder settings.
    ///
    /// # Errors
    ///
    /// Returns an error when the frame is smaller than 16x16, the D3D11 immediate context
    /// cannot be obtained, the transform rejects the negotiated media types, or output
    /// buffer / sample allocation fails.
    #[allow(clippy::too_many_arguments)]
    fn with_options(
        transform: IMFTransform,
        device_manager: Option<DeviceManager>,
        com: ComGuard,
        width: u32,
        height: u32,
        fps: u16,
        kbps: u32,
        first_frame_id: u32,
        low_latency: bool,
        default_stride: bool,
        realtime: bool,
    ) -> Result<Self, String> {
        // NV12 needs even dimensions.
        let (width, height) = (width & !1, height & !1);
        let fps = fps.clamp(15, 360);
        let kbps = kbps.clamp(500, 500_000);
        if width < 16 || height < 16 {
            return Err(format!("画面太小：{width}x{height}"));
        }
        let hardware = device_manager.is_some();
        // Ask for the shortest pipeline the transform can give; one that does not know the
        // attribute simply ignores it.
        if low_latency
            // SAFETY: the transform is a live Media Foundation interface created after
            // `mf::start`; failure to expose attributes is simply ignored.
            && let Ok(attributes) = unsafe { transform.GetAttributes() }
        {
            // SAFETY: `attributes` is a live `IMFAttributes` interface obtained from the
            // transform; setting `MF_LOW_LATENCY` is a typed attribute write.
            let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let input = match &device_manager {
            Some(manager) => {
                let device = manager.device().clone();
                // SAFETY: the device is a live D3D11 device owned by `manager`;
                // `GetImmediateContext` returns a valid context or an error.
                let context = unsafe { device.GetImmediateContext() }.map_err(fail("获取 D3D11 上下文"))?;
                Input::Gpu {
                    device,
                    context,
                    textures: Vec::with_capacity(4),
                    next_slot: 0,
                }
            }
            None => Input::Cpu,
        };

        // Real-time mode shortens the encoder's look-ahead without the low-latency path.
        if realtime
            && let Ok(api) = transform.cast::<ICodecAPI>()
        {
            let value = VARIANT::from(true);
            // SAFETY: `api` is a live `ICodecAPI` interface queried from the transform and the
            // value matches the attribute type; a rejected write is ignored.
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonRealTime, &value) };
        }
        // SAFETY: Media Foundation is initialised for the lifetime of `com` and the transform is
        // a live encoder interface.
        unsafe { negotiate(&transform, width, height, fps, kbps, default_stride)?; }

        // SAFETY: `transform` is a live encoder interface whose output stream 0 exists.
        let info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(fail("查询输出流"))?;
        let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_sample = if provides_samples {
            None
        } else {
            // SAFETY: all created buffers and samples are null-checked through `?`; the
            // sample keeps the buffer alive through COM reference counting after `AddBuffer`.
            unsafe {
                let buffer = MFCreateMemoryBuffer(info.cbSize.max(4 << 20))
                    .map_err(fail("创建输出缓冲"))?;
                let sample = MFCreateSample().map_err(fail("创建输出样本"))?;
                sample.AddBuffer(&buffer).map_err(fail("绑定输出缓冲"))?;
                Some(sample)
            }
        };

        // SAFETY: `transform` is a live transform and `com` keeps Media Foundation started.
        let sequence_header = unsafe { sequence_header(&transform) };
        info!(
            width,
            height,
            fps,
            kbps,
            hardware,
            sequence_header_bytes = sequence_header.len(),
            provides_samples,
            "Media Foundation H.264 encoder ready"
        );

        Ok(Self {
            transform,
            input,
            // D3D11_BIND_VIDEO_ENCODER is what marks the texture as an encoder input; a GPU
            // transform rejects a surface without it as an unsupported D3D type.
            bind_flags: D3D11_BIND_VIDEO_ENCODER.0 as u32,
            _device_manager: device_manager,
            _com: com,
            output_sample,
            provides_samples,
            sequence_header,
            splitter: AccessUnitSplitter::default(),
            nv12: Vec::new(),
            width,
            height,
            fps,
            kbps,
            next_pts: 0,
            next_frame_id: first_frame_id,
            hardware,
            produced: false,
        })
    }

    /// True when the encoder runs on the GPU rather than Microsoft's software encoder.
    #[cfg(test)]
    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    /// Encodes one BGRA frame and returns every access unit that became complete.
    ///
    /// If a GPU transform fails before producing any output, the encoder is replaced by
    /// Microsoft's software encoder (keeping the frame id counter) and the frame is retried
    /// once, so a driver refusing its first frame does not take the session down. A hardware
    /// encoder that has already produced output is never swapped.
    ///
    /// # Errors
    ///
    /// Returns an error when conversion, sample submission or output draining fails and the
    /// first-frame software fallback does not apply or also fails.
    pub fn encode(&mut self, bgra: &[u8]) -> Result<Vec<EncodedFrame>, String> {
        match self.encode_once(bgra) {
            Err(err) if self.hardware && !self.produced => {
                // A GPU transform can be created and still refuse its first frame (a driver may
                // not accept this kind of surface). The software encoder always works, so the
                // session continues with it instead of going dark.
                warn!(%err, "GPU encoder did not accept its first frame; switching to the software encoder");
                *self = Self::software(
                    self.width,
                    self.height,
                    self.fps,
                    self.kbps,
                    self.next_frame_id,
                )?;
                self.encode_once(bgra)
            }
            other => other,
        }
    }

    /// Converts one BGRA frame to NV12 and submits it to the transform.
    ///
    /// Conversion uses the BT.709 colour matrix with limited range. The input sample carries a
    /// timestamp of `next_pts * (10_000_000 / fps)` in 100 ns units and the same duration;
    /// `next_pts` advances for every submitted frame. A GPU input uploads the NV12 data into a
    /// fresh D3D11 texture per frame because the encoder may still be reading an earlier one;
    /// a CPU input copies it into a Media Foundation memory buffer. On `MF_E_NOTACCEPTING` the
    /// output is drained once and the same sample is submitted again. After submission all
    /// available output is drained and `produced` records whether anything came out.
    ///
    /// # Errors
    ///
    /// Returns an error when buffer, texture or sample creation fails, when `ProcessInput`
    /// fails, or when draining the output fails.
    fn encode_once(&mut self, bgra: &[u8]) -> Result<Vec<EncodedFrame>, String> {
        bgra_to_nv12(
            bgra,
            self.width as usize,
            self.height as usize,
            ColorMatrix::Bt709,
            ColorRange::Limited,
            &mut self.nv12,
        );
        let len = self.nv12.len();
        let duration = 10_000_000i64 / i64::from(self.fps);
        // SAFETY: Media Foundation is initialised for the encoder's lifetime; every COM object
        // is created and null-checked through `?`, buffers are locked only for the duration of
        // the copy, and the input sample keeps its buffer alive while submitted.
        unsafe {
            let sample = MFCreateSample().map_err(fail("创建输入样本"))?;
            match &mut self.input {
                Input::Cpu => {
                    let buffer = MFCreateMemoryBuffer(len as u32).map_err(fail("创建输入缓冲"))?;
                    let mut data = ptr::null_mut();
                    buffer
                        .Lock(&mut data, None, None)
                        .map_err(fail("锁定输入缓冲"))?;
                    ptr::copy_nonoverlapping(self.nv12.as_ptr(), data, len);
                    buffer.Unlock().map_err(fail("解锁输入缓冲"))?;
                    buffer
                        .SetCurrentLength(len as u32)
                        .map_err(fail("设置输入长度"))?;
                    sample.AddBuffer(&buffer).map_err(fail("绑定输入缓冲"))?;
                }
                Input::Gpu {
                    device,
                    context,
                    textures,
                    next_slot,
                } => {
                    const NV12_TEXTURE_RING: usize = 4;
                    let texture = if textures.len() < NV12_TEXTURE_RING {
                        let desc = D3D11_TEXTURE2D_DESC {
                            Width: self.width,
                            Height: self.height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_NV12,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: self.bind_flags,
                            CPUAccessFlags: 0,
                            MiscFlags: 0,
                        };
                        let mut texture: Option<ID3D11Texture2D> = None;
                        device
                            .CreateTexture2D(&desc, None, Some(&mut texture))
                            .map_err(fail("创建 NV12 纹理"))?;
                        let texture = texture.ok_or_else(|| "创建 NV12 纹理失败".to_string())?;
                        textures.push(texture.clone());
                        *next_slot = (*next_slot + 1) % NV12_TEXTURE_RING;
                        texture
                    } else {
                        let slot = *next_slot % textures.len();
                        *next_slot = (*next_slot + 1) % textures.len();
                        textures[slot].clone()
                    };
                    // NV12 is two planes back to back: width bytes per luma row, then the
                    // interleaved chroma plane.
                    context.UpdateSubresource(
                        &texture,
                        0,
                        None,
                        self.nv12.as_ptr().cast(),
                        self.width,
                        len as u32,
                    );
                    let buffer =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &texture, 0, false)
                            .map_err(fail("包装 D3D11 纹理"))?;
                    // A surface buffer reports no length until it is told how much of the surface
                    // it stands for; a transform that is handed an empty buffer rejects it.
                    buffer
                        .GetMaxLength()
                        .and_then(|capacity| buffer.SetCurrentLength(capacity))
                        .map_err(fail("设置纹理缓冲长度"))?;
                    sample.AddBuffer(&buffer).map_err(fail("绑定 D3D11 纹理"))?;
                }
            }
            sample
                .SetSampleTime(self.next_pts * duration)
                .and_then(|()| sample.SetSampleDuration(duration))
                .map_err(fail("设置输入时间戳"))?;
            self.next_pts += 1;

            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    // The input queue is full: free it by draining, then retry this frame.
                    self.drain()?;
                    self.transform
                        .ProcessInput(0, &sample, 0)
                        .map_err(fail("编码器 ProcessInput"))?;
                }
                Err(err) => return Err(format!("编码器 ProcessInput 失败：{err}")),
            }
        }
        let frames = self.drain()?;
        self.produced |= !frames.is_empty();
        Ok(frames)
    }

    /// Asks for the next encoded picture to be an IDR without rebuilding the encoder. A
    /// rebuilt software encoder needs its whole look-ahead again before it emits anything, so
    /// a lost packet must not cost that.
    ///
    /// # Errors
    ///
    /// Returns an error when the transform does not implement `ICodecAPI` or rejects the
    /// `CODECAPI_AVEncVideoForceKeyFrame` request.
    pub fn force_keyframe(&mut self) -> Result<(), String> {
        let api = self
            .transform
            .cast::<ICodecAPI>()
            .map_err(fail("编码器不支持编码器设置接口"))?;
        let value = VARIANT::from(1u32);
        // SAFETY: `api` is a live `ICodecAPI` interface queried from the transform and the
        // value is a `VT_UI4` boolean; the call returns an error code if unsupported.
        unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &value) }.map_err(fail("请求关键帧失败"))
    }

    /// Starts a fresh encoder so the next frame is an IDR; the fallback for transforms that
    /// cannot force a keyframe.
    ///
    /// Keeps `next_frame_id` so ids stay monotonic across the restart, and re-runs encoder
    /// selection (GPU preferred, software fallback).
    ///
    /// # Errors
    ///
    /// Returns the error from `new` when the replacement encoder cannot be created.
    pub fn restart(&mut self) -> Result<(), String> {
        let next_frame_id = self.next_frame_id;
        *self = Self::new(self.width, self.height, self.fps, self.kbps, next_frame_id)?;
        Ok(())
    }

    /// Drains every available output sample from the transform into encoded frames.
    ///
    /// Calls `ProcessOutput` until it reports `MF_E_TRANSFORM_NEED_MORE_INPUT`. On
    /// `MF_E_TRANSFORM_STREAM_CHANGE` the SPS/PPS are re-read from the new output type, because
    /// a GPU encoder publishes them only after encoding its first picture. Complete access
    /// units receive sequential wrapping frame ids; `host_encode_us` is reported as 1 because
    /// this encoder does not measure its own latency. The output buffer receives a pre-allocated
    /// sample only when the transform does not provide its own.
    ///
    /// # Errors
    ///
    /// Returns an error when `ProcessOutput` fails for a reason other than needing input or a
    /// stream change, or when reading an output sample fails.
    fn drain(&mut self) -> Result<Vec<EncodedFrame>, String> {
        let mut units: Vec<(Bytes, bool)> = Vec::new();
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
            // SAFETY: `self.transform` and the single output buffer are valid for the call;
            // `pSample` holds either the transform's own sample or a cloned pre-allocated one,
            // and is wrapped in `ManuallyDrop` so ownership can be taken out below.
            let outcome = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            // The array owns whatever sample it holds unless it is taken here; taking it on
            // every path keeps a failed call from leaking the pre-allocated sample.
            // SAFETY: `buffers[0].pSample` is a live `ManuallyDrop<Option<IMFSample>>` that is
            // taken exactly once and never dropped by the array afterwards.
            let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
            match outcome {
                Ok(()) => {
                    let Some(sample) = sample else {
                        break;
                    };
                    self.push_sample(&sample, &mut units)?;
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // A GPU encoder hands out its SPS / PPS only once it has encoded something
                    // and announces that with a new output type.
                    // SAFETY: `self.transform` is a live encoder interface.
                    let header = unsafe { sequence_header(&self.transform) };
                    if !header.is_empty() {
                        self.sequence_header = header;
                    }
                }
                Err(err) => return Err(format!("编码器 ProcessOutput 失败：{err}")),
            }
        }

        let mut frames = Vec::with_capacity(units.len());
        for (bitstream, is_keyframe) in units {
            let frame_id = self.next_frame_id;
            self.next_frame_id = self.next_frame_id.wrapping_add(1);
            frames.push(EncodedFrame {
                substream_id: 0,
                frame_id,
                is_keyframe,
                is_intra_refresh: false,
                host_encode_us: 1,
                format_tag: format_tag(VideoCodec::H264, ChromaFormat::Yuv420),
                bitstream,
            });
        }
        Ok(frames)
    }

    /// Feeds one compressed sample to the access-unit splitter. The transform may emit either
    /// Annex-B or length-prefixed (AVCC) samples, so the format is detected per sample.
    /// Feeds one compressed sample to the access-unit splitter. The transform may emit either
    /// Annex-B or length-prefixed (AVCC) samples, so the format is detected per sample.
    ///
    /// The sample's buffer is locked only while its bytes are copied into the splitter and is
    /// always unlocked before returning, including on push errors. Completed access units are
    /// appended to `units` with their keyframe flag after parameter sets are attached.
    ///
    /// # Errors
    ///
    /// Returns an error when the sample cannot be converted to a contiguous buffer or its
    /// buffer cannot be locked or unlocked.
    fn push_sample(&mut self, sample: &IMFSample, units: &mut Vec<(Bytes, bool)>) -> Result<(), String> {
        // SAFETY: `sample` is a live Media Foundation sample interface that owns at least one
        // buffer; conversion returns a live contiguous buffer or an error.
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(fail("读取输出缓冲"))?;
        let mut data = ptr::null_mut();
        let mut len = 0u32;
        // SAFETY: `buffer` is locked with the raw pointer and length out-params; the returned
        // pointer/length are only read while the buffer stays locked, and `Unlock` runs below.
        unsafe {
            buffer
                .Lock(&mut data, None, Some(&mut len))
                .map_err(fail("锁定输出缓冲"))?;
        }
        let mut pending = Vec::new();
        if !data.is_null() && len > 0 {
            // SAFETY: the buffer is locked, so `data` points to `len` readable bytes that stay
            // valid until the `Unlock` call below; the slice does not outlive this block.
            let bytes = unsafe { std::slice::from_raw_parts(data, len as usize) };
            if starts_with_start_code(bytes) {
                self.splitter.push(bytes, &mut pending);
            } else {
                let mut annex_b = BytesMut::with_capacity(bytes.len());
                if avcc_to_annex_b(bytes, &mut annex_b) {
                    self.splitter.push(&annex_b, &mut pending);
                }
            }
        }
        // SAFETY: matches the successful `Lock` above, so the buffer is currently locked.
        unsafe {
            buffer.Unlock().map_err(fail("解锁输出缓冲"))?;
        }
        for (unit, is_keyframe) in pending {
            units.push((self.with_parameter_sets(unit, is_keyframe), is_keyframe));
        }
        Ok(())
    }

    /// A decoder can only start on a keyframe that carries the parameter sets, so they are put in
    /// front of every keyframe that lacks them.
    fn with_parameter_sets(&self, unit: Bytes, is_keyframe: bool) -> Bytes {
        if !is_keyframe || self.sequence_header.is_empty() {
            return unit;
        }
        let has_sps = nal_units(&unit).any(|nal| nal_type(nal, VideoCodec::H264) == 7);
        if has_sps {
            return unit;
        }
        let mut out = BytesMut::with_capacity(self.sequence_header.len() + unit.len());
        out.put_slice(&self.sequence_header);
        out.put_slice(&unit);
        out.freeze()
    }
}

/// Sets the H.264 output type and the NV12 input type. The profile / level the encoder accepts
/// depends on the frame size and rate (4K at 60 fps needs level 5.2, for example), so the
/// strictest combination is tried first and the constraints are relaxed step by step.
///
/// The output type is tried as High@5.2, then High with the encoder's own level, then with no
/// forced profile or level; it carries the bitrate (`kbps * 1000`), progressive interlace,
/// frame size, frame rate and square pixel aspect. The input type is progressive NV12 with
/// independent samples, and `MF_MT_DEFAULT_STRIDE = width` when `default_stride` is set for
/// one-dimensional CPU buffers. Both begin-streaming messages are sent last.
///
/// # Safety
///
/// Media Foundation must already be initialised on the calling thread (see `mf::start`), and
/// `transform` must be a live encoder transform interface.
///
/// # Errors
///
/// Returns an error when no candidate output type is accepted, when the NV12 input type is
/// rejected, or when the streaming start messages fail.
unsafe fn negotiate(
    transform: &IMFTransform,
    width: u32,
    height: u32,
    fps: u16,
    kbps: u32,
    default_stride: bool,
) -> Result<(), String> {
    let mut last_error = None;
    let mut accepted = false;
    // (profile, level): High@5.2, High with the encoder's own level, then nothing forced.
    for (profile, level) in [
        (Some(eAVEncH264VProfile_High.0 as u32), Some(52u32)),
        (Some(eAVEncH264VProfile_High.0 as u32), None),
        (None, None),
    ] {
        let output = MFCreateMediaType().map_err(fail("创建输出媒体类型"))?;
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|()| output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
            .and_then(|()| output.SetUINT32(&MF_MT_AVG_BITRATE, kbps.saturating_mul(1000)))
            .and_then(|()| {
                output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            })
            .and_then(|()| output.SetUINT64(&MF_MT_FRAME_SIZE, mf::packed(width, height)))
            .and_then(|()| output.SetUINT64(&MF_MT_FRAME_RATE, mf::packed(u32::from(fps), 1)))
            .and_then(|()| output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, mf::packed(1, 1)))
            .map_err(fail("设置 H.264 输出类型"))?;
        if let Some(profile) = profile {
            let _ = output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
        }
        if let Some(level) = level {
            let _ = output.SetUINT32(&MF_MT_MPEG2_LEVEL, level);
        }
        match transform.SetOutputType(0, &output, 0) {
            Ok(()) => {
                accepted = true;
                break;
            }
            Err(err) => last_error = Some(err),
        }
    }
    if !accepted {
        let err = last_error.expect("at least one attempt");
        return Err(format!(
            "编码器不接受 {width}x{height}@{fps} 的 H.264 输出类型：{err}"
        ));
    }

    let input = MFCreateMediaType().map_err(fail("创建输入媒体类型"))?;
    input
        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
        .and_then(|()| input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
        .and_then(|()| input.SetUINT64(&MF_MT_FRAME_SIZE, mf::packed(width, height)))
        .and_then(|()| input.SetUINT64(&MF_MT_FRAME_RATE, mf::packed(u32::from(fps), 1)))
        .and_then(|()| {
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
        })
        .and_then(|()| input.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1))
        .map_err(fail("设置 NV12 输入类型"))?;
    // A one-dimensional buffer has no row pitch of its own; the type states it for the encoder.
    if default_stride {
        input
            .SetUINT32(&MF_MT_DEFAULT_STRIDE, width)
            .map_err(fail("设置 NV12 输入行距"))?;
    }
    transform
        .SetInputType(0, &input, 0)
        .map_err(fail("编码器不接受 NV12 输入类型"))?;
    transform
        .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
        .and_then(|()| transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))
        .map_err(fail("启动编码器"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE;
    use windows::core::GUID;

    /// Encodes flat-grey frames through the real encoder and reports what came back. Every
    /// variant is its own test so that it runs in a fresh process: a GPU encoder that still
    /// holds a session would otherwise disturb the variant that follows.
    fn probe(label: &str, force_cpu: bool, bind_flags: u32, frame_count: usize) {
        let (width, height) = (640usize, 360usize);
        let bgra = vec![128u8; width * height * 4];
        let created = if force_cpu {
            // The system encoder that takes system memory.
            let com = mf::start().expect("Media Foundation start");
            // SAFETY: `mf::start` succeeded on this thread just above and the class is an
            // in-process COM server.
            let transform: IMFTransform = unsafe {
                CoCreateInstance(
                    &CLSID_MSH264EncoderMFT,
                    None::<&IUnknown>,
                    CLSCTX_INPROC_SERVER,
                )
            }
            .expect("software encoder");
            MfEncoder::with_transform(
                transform,
                None,
                com,
                width as u32,
                height as u32,
                30,
                2_000,
                1,
            )
        } else {
            MfEncoder::new(width as u32, height as u32, 30, 2_000, 1)
        };
        let mut encoder = match created {
            Ok(encoder) => encoder,
            Err(err) => {
                println!("{label}: {err}");
                return;
            }
        };
        if force_cpu {
            encoder.input = Input::Cpu;
        } else {
            encoder.bind_flags = bind_flags;
        }
        let (mut frames, mut bytes, mut keyframes, mut with_sps) = (0, 0, 0, 0);
        let started = Instant::now();
        for index in 0..frame_count {
            match encoder.encode(&bgra) {
                Ok(out) => {
                    frames += out.len();
                    bytes += out.iter().map(|frame| frame.bitstream.len()).sum::<usize>();
                    keyframes += out.iter().filter(|frame| frame.is_keyframe).count();
                    with_sps += out
                        .iter()
                        .filter(|frame| {
                            nal_units(&frame.bitstream)
                                .any(|nal| nal_type(nal, VideoCodec::H264) == 7)
                        })
                        .count();
                }
                Err(err) => {
                    println!("{label}: encode failed at input frame {index}: {err}");
                    break;
                }
            }
        }
        println!(
            "{label}: hardware={} frames={frames} keyframes={keyframes} with_sps={with_sps} bytes={bytes} elapsed_ms={}",
            encoder.is_hardware(),
            started.elapsed().as_millis()
        );
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_gpu_video_encoder_bind() {
        probe("gpu: video-encoder", false, D3D11_BIND_VIDEO_ENCODER.0 as u32, 30);
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_gpu_video_encoder_and_shader_resource_bind() {
        probe(
            "gpu: video-encoder + shader-resource",
            false,
            (D3D11_BIND_VIDEO_ENCODER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            30,
        );
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_gpu_shader_resource_bind() {
        probe(
            "gpu: shader-resource",
            false,
            D3D11_BIND_SHADER_RESOURCE.0 as u32,
            30,
        );
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_software_encoder() {
        probe("software", true, 0, 30);
    }

    /// Lists the NAL units of every access unit the software encoder produces, to see how one
    /// input frame maps onto output units.
    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_software_encoder_units() {
        let (width, height) = (640usize, 360usize);
        let bgra = vec![128u8; width * height * 4];
        let mut encoder =
            MfEncoder::software(width as u32, height as u32, 30, 2_000, 1).expect("encoder");
        for index in 0..30 {
            match encoder.encode(&bgra) {
                Ok(out) => {
                    for frame in out {
                        let types: Vec<u8> = nal_units(&frame.bitstream)
                            .map(|nal| nal_type(nal, VideoCodec::H264))
                            .collect();
                        println!(
                            "input {index}: frame_id={} key={} bytes={} nals={types:?}",
                            frame.frame_id,
                            frame.is_keyframe,
                            frame.bitstream.len()
                        );
                    }
                }
                Err(err) => {
                    println!("encode failed at input frame {index}: {err}");
                    break;
                }
            }
        }
    }

    /// Reports which inputs produced a keyframe when a keyframe is forced at one of them.
    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_force_keyframe() {
        let (width, height) = (640usize, 360usize);
        let bgra = vec![128u8; width * height * 4];
        let mut encoder =
            MfEncoder::software(width as u32, height as u32, 30, 2_000, 1).expect("encoder");
        let mut forced = None;
        let mut keys = Vec::new();
        for index in 0..60 {
            if index == 30 {
                match encoder.force_keyframe() {
                    Ok(()) => forced = Some(index),
                    Err(err) => println!("force_keyframe failed: {err}"),
                }
            }
            for frame in encoder.encode(&bgra).expect("encode") {
                if frame.is_keyframe {
                    keys.push(index);
                }
            }
        }
        println!("forced at input {forced:?}; inputs whose output was a keyframe: {keys:?}");
    }

    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_encoder_and_device_manager() {
        let _com = mf::start().expect("Media Foundation start");
        match MfEncoder::new(640, 360, 30, 2_000, 1) {
            Ok(encoder) => println!("encoder: ok, hardware={}", encoder.is_hardware()),
            Err(err) => println!("encoder: {err}"),
        }
        // SAFETY: `_com` keeps Media Foundation started on this thread for this scope.
        let found = unsafe {
            mf::hardware_transform(
                MFT_CATEGORY_VIDEO_ENCODER,
                None,
                Some(MFVideoFormat_H264),
                true,
                false,
            )
        };
        println!(
            "hardware H.264 encoders: {:?}",
            found.map(|(_, _, name)| name)
        );
    }

    /// Feeds the GPU encoder system memory (no D3D11 device manager attached).
    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_gpu_cpu_input() {
        let (width, height) = (640usize, 360usize);
        let bgra = vec![128u8; width * height * 4];
        let mut encoder =
            match MfEncoder::hardware_without_d3d(width as u32, height as u32, 30, 2_000, 1) {
                Ok(encoder) => encoder,
                Err(err) => {
                    println!("gpu cpu input: {err}");
                    return;
                }
            };
        let started = Instant::now();
        let (mut frames, mut keyframes) = (0, 0);
        for index in 0..30 {
            match encoder.encode(&bgra) {
                Ok(out) => {
                    frames += out.len();
                    keyframes += out.iter().filter(|frame| frame.is_keyframe).count();
                }
                Err(err) => {
                    println!("gpu cpu input: encode failed at input frame {index}: {err}");
                    break;
                }
            }
        }
        println!(
            "gpu cpu input: frames={frames} keyframes={keyframes} elapsed_ms={}",
            started.elapsed().as_millis()
        );
    }

    /// Prints what the GPU encoder says about itself: which D3D versions it knows and which
    /// input and output types it offers.
    #[test]
    #[ignore = "needs a desktop session"]
    fn probe_gpu_encoder_capabilities() {
        use windows::Win32::Media::MediaFoundation::{
            MF_SA_D3D11_AWARE, MF_SA_D3D_AWARE, MF_TRANSFORM_ASYNC,
        };
        let _com = mf::start().expect("Media Foundation start");
        // SAFETY: `_com` keeps Media Foundation started on this thread for this scope.
        let Some((transform, _manager, name)) = (unsafe {
            mf::hardware_transform(
                MFT_CATEGORY_VIDEO_ENCODER,
                None,
                Some(MFVideoFormat_H264),
                false,
                false,
            )
        }) else {
            println!("no hardware H.264 encoder");
            return;
        };
        println!("encoder: {name}");
        // SAFETY: `transform` is a live Media Foundation interface on a started thread.
        if let Ok(attributes) = unsafe { transform.GetAttributes() } {
            for (label, key) in [
                ("MF_SA_D3D11_AWARE", &MF_SA_D3D11_AWARE),
                ("MF_SA_D3D_AWARE", &MF_SA_D3D_AWARE),
                ("MF_TRANSFORM_ASYNC", &MF_TRANSFORM_ASYNC),
            ] {
                // SAFETY: `attributes` is a live attributes interface and `key` is one of the
                // valid attribute GUIDs listed above.
                println!("  {label} = {:?}", unsafe { attributes.GetUINT32(key) });
            }
        }
        for (label, input) in [("input", true), ("output", false)] {
            let mut index = 0;
            while index < 24 {
                // SAFETY: `transform` is a live interface, stream 0 exists, and an
                // out-of-range index simply returns an error that ends the loop.
                let available = unsafe {
                    if input {
                        transform.GetInputAvailableType(0, index)
                    } else {
                        transform.GetOutputAvailableType(0, index)
                    }
                };
                let Ok(media_type) = available else {
                    break;
                };
                // SAFETY: `media_type` is a live media type interface; a missing attribute
                // returns an error that `.ok()` turns into `None`.
                let major = unsafe { media_type.GetGUID(&MF_MT_MAJOR_TYPE) }.ok();
                // SAFETY: as above; `MF_MT_SUBTYPE` is a valid GUID attribute.
                let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.ok();
                // SAFETY: as above; `MF_MT_FRAME_SIZE` is a valid UINT64 attribute.
                let size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok();
                println!(
                    "  {label}[{index}] major={} subtype={} size={size:?}",
                    fourcc(major.as_ref()),
                    fourcc(subtype.as_ref())
                );
                index += 1;
            }
        }
    }

    /// Media Foundation media types and video formats are FourCC codes in the first four bytes
    /// of the GUID.
    fn fourcc(guid: Option<&GUID>) -> String {
        let Some(guid) = guid else {
            return "-".into();
        };
        let tail = [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71];
        if guid.data2 != 0 || guid.data3 != 0x0010 || guid.data4 != tail {
            return format!("{guid:?}");
        }
        let text: String = guid
            .data1
            .to_le_bytes()
            .iter()
            .map(|&byte| if byte.is_ascii_graphic() { byte as char } else { '.' })
            .collect();
        format!("{text} ({:08X})", guid.data1)
    }
}

impl Drop for MfEncoder {
    /// Flushes and ends the transform stream so the GPU encoder session is released promptly.
    fn drop(&mut self) {
        // Let the transform release its GPU session now instead of whenever its worker thread
        // notices; a driver allows only a few encoder sessions per process.
        // SAFETY: `self.transform` is a live Media Foundation interface and the drop runs on
        // the thread that created it, before `_com` is dropped (fields drop in declaration
        // order, and `_com` is declared after `transform`).
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    }
}

/// Reads the SPS / PPS parameter sets from the output media type as Annex-B.
///
/// Returns an empty vector when the current output type cannot be read, the
/// `MF_MT_MPEG_SEQUENCE_HEADER` blob is absent, empty, larger than 1 MiB or fails to read.
/// Blobs that are not already Annex-B are converted from AVCC parameter-set format.
///
/// # Safety
///
/// `transform` must be a live Media Foundation transform interface.
unsafe fn sequence_header(transform: &IMFTransform) -> Vec<u8> {
    let Ok(media_type) = transform.GetOutputCurrentType(0) else {
        return Vec::new();
    };
    let Ok(size) = media_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
        return Vec::new();
    };
    if size == 0 || size > 1 << 20 {
        return Vec::new();
    }
    let mut blob = vec![0u8; size as usize];
    if media_type
        .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
        .is_err()
    {
        return Vec::new();
    }
    if starts_with_start_code(&blob) {
        blob
    } else {
        avcc_parameter_sets_to_annex_b(&blob)
    }
}
