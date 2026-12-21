//! Shared Media Foundation plumbing (Windows only): start-up, the D3D11 device manager that
//! lets transforms use the GPU, hardware transform lookup, and small media-type helpers.
//!
//! Callers initialize COM on each thread with `start` (which returns a RAII `ComGuard`) and
//! initialize Media Foundation once per process. `hardware_transform` enumerates hardware MFTs
//! registered by GPU drivers with `MFTEnumEx`, unlocks asynchronous transforms so they can be
//! driven synchronously, and optionally attaches a `DeviceManager` wrapping a D3D11 device.
//! `device_manager` tries the hardware driver first and falls back to the WARP software
//! renderer.

use std::ptr;
use std::sync::OnceLock;

use windows::Win32::Foundation::{HMODULE, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, ID3D11Device,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIDeviceManager, IMFTransform, MFCreateDXGIDeviceManager, MFMediaType_Video,
    MFSTARTUP_FULL, MFStartup, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFTEnumEx, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_SET_D3D_MANAGER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::core::{GUID, Interface};

/// Process-wide result of the single `MFStartup` call; failures are cached too, so later
/// calls return the first result instead of retrying.
static STARTUP: OnceLock<Result<(), String>> = OnceLock::new();

/// COM initialisation guard for the calling thread; uninitialises on drop.
///
/// Returned by `start`. A guard created when the thread was already initialized in a
/// different apartment model does not call `CoUninitialize` on drop, so it never tears down COM
/// for a thread that did not initialize it here.
pub struct ComGuard {
    /// True when this guard owns the `CoInitializeEx` reference and must call `CoUninitialize`.
    uninitialise: bool,
}

/// Starts COM on this thread and Media Foundation in this process (the latter only once).
///
/// COM is initialized as multithreaded (`COINIT_MULTITHREADED`). If the thread is already
/// initialized with a different apartment model (`RPC_E_CHANGED_MODE`), that is accepted and the
/// returned guard will not uninitialize COM on drop. `MFStartup` is called in full mode
/// (`MFSTARTUP_FULL`) at most once per process and is never paired with `MFShutdown`.
///
/// # Errors
///
/// Returns a formatted error string when `CoInitializeEx` fails for any reason other than
/// `RPC_E_CHANGED_MODE`, or when `MFStartup` fails.
pub fn start() -> Result<ComGuard, String> {
    // SAFETY: `CoInitializeEx` takes no pointers; `None` requests the standard COM library and
    // the call has no preconditions on Windows.
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uninitialise = hr.is_ok();
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        return Err(format!("CoInitializeEx 失败：{hr:?}"));
    }
    let guard = ComGuard { uninitialise };
    STARTUP
        .get_or_init(|| unsafe {
            // SAFETY: `MFStartup` accepts plain version and flag values and returns an HRESULT;
            // it runs once behind `OnceLock` and no `MFShutdown` is issued.
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|err| format!("MFStartup 失败：{err}"))
        })
        .clone()
        .map(|()| guard)
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninitialise {
            // SAFETY: `uninitialise` is true only when this guard's `CoInitializeEx` succeeded on
            // this thread, so each successful call is balanced by one `CoUninitialize`.
            unsafe { CoUninitialize() };
        }
    }
}

/// A D3D11 device handed to Media Foundation transforms so they run on the GPU.
///
/// Owns both the device manager and the D3D11 device it was reset with, keeping the underlying
/// device alive as long as the manager exists.
pub struct DeviceManager {
    /// Device manager passed to transforms through `MFT_MESSAGE_SET_D3D_MANAGER`.
    manager: IMFDXGIDeviceManager,
    /// Owning reference to the D3D11 device registered with `manager`.
    _device: ID3D11Device,
}

/// Creates a D3D11 device and wraps it in a Media Foundation device manager.
///
/// The hardware driver is tried first and the Windows software renderer (WARP) second, so a
/// machine without a usable GPU driver still gets a device the transforms can work with.
///
/// # Errors
///
/// Returns the error from the last attempt, which is the WARP failure when the hardware driver
/// also failed.
pub fn device_manager() -> Result<DeviceManager, String> {
    let mut last = String::new();
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        match device_manager_with(driver) {
            Ok(manager) => return Ok(manager),
            Err(err) => last = err,
        }
    }
    Err(last)
}

/// Creates a D3D11 device for `driver` and registers it with a fresh device manager.
///
/// # Errors
///
/// Returns a formatted error string when `D3D11CreateDevice`, `MFCreateDXGIDeviceManager` or
/// `ResetDevice` fails, or when an API succeeds without returning its object.
fn device_manager_with(driver: D3D_DRIVER_TYPE) -> Result<DeviceManager, String> {
    // SAFETY: Every pointer passed below points to a live stack local or COM object for the
    // duration of the call; optional outputs are initialized and checked immediately.
    unsafe {
        // Highest feature level first; D3D11CreateDevice falls back to the next entry if needed.
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        // BGRA support is required for Media Foundation interop; VIDEO_SUPPORT enables video
        // accelerator interfaces used by Media Foundation transforms.
        D3D11CreateDevice(
            None,
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .map_err(|err| format!("D3D11CreateDevice 失败：{err}"))?;
        let device = device.ok_or_else(|| "D3D11CreateDevice 没有返回设备".to_string())?;

        // The reset token identifies the device generation and must be reused in ResetDevice.
        let mut token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)
            .map_err(|err| format!("MFCreateDXGIDeviceManager 失败：{err}"))?;
        let manager = manager.ok_or_else(|| "没有设备管理器".to_string())?;
        manager
            .ResetDevice(&device, token)
            .map_err(|err| format!("ResetDevice 失败：{err}"))?;
        Ok(DeviceManager {
            manager,
            _device: device,
        })
    }
}

impl DeviceManager {
    /// Returns the D3D11 device that was registered with the manager.
    ///
    /// Used to stage frames for GPU encoders that need the same device as the transform.
    pub fn device(&self) -> &ID3D11Device {
        &self._device
    }
}

/// Tells a transform to use the GPU behind `manager`.
///
/// Sends `MFT_MESSAGE_SET_D3D_MANAGER` with the device manager pointer. Must be called before the
/// transform's media types are set, and `manager` must outlive the transform.
///
/// # Errors
///
/// Returns a formatted error string when `ProcessMessage` fails.
pub fn attach(transform: &IMFTransform, manager: &DeviceManager) -> Result<(), String> {
    // SAFETY: `manager.manager` is a live COM interface pointer for the duration of the call,
    // and `ProcessMessage` only consumes the pointer synchronously.
    unsafe {
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.manager.as_raw() as usize)
            .map_err(|err| format!("设置 D3D 设备管理器失败：{err}"))
    }
}

/// Finds a GPU transform of `category` that accepts `input` and produces `output`.
///
/// The subtypes are video subtypes; `None` leaves that side of the media type unconstrained.
/// Candidates are activated in the order `MFTEnumEx` returns them, and the first usable one wins:
/// a candidate whose device manager cannot be created or attached is skipped when `use_d3d` is
/// true. When `allow_async` is true, asynchronous transforms are unlocked
/// (`MF_TRANSFORM_ASYNC_UNLOCK`) so the caller can drive them synchronously. Pass `false` for
/// callers without an `IMFMediaEventGenerator` pump that tear transforms down while worker
/// callbacks may still be queued: unlocking does not stop an async MFT's internal `RTWorkQ`
/// thread pool, and releasing it can crash the process in the driver's callback (for example
/// `nvEncMFTH264x` entering a destroyed critical section). Hardware transforms are registered by
/// the GPU driver (Intel, AMD, NVIDIA), which is how this client reaches the GPU without any
/// vendor SDK.
///
/// Returns the transform, the device manager it was given (`None` when `use_d3d` is false or
/// the transform runs on system memory), and its friendly name (`"unknown"` when the transform
/// does not expose one). Returns `None` when no matching transform exists.
///
/// # Safety
///
/// COM must be initialized on the calling thread and Media Foundation started, normally through
/// `start`. The returned COM interfaces belong to the calling thread and must be used and
/// released on it.
pub unsafe fn hardware_transform(
    category: GUID,
    input: Option<GUID>,
    output: Option<GUID>,
    use_d3d: bool,
    allow_async: bool,
) -> Option<(IMFTransform, Option<DeviceManager>, String)> {
    let register = |subtype: Option<GUID>| {
        subtype.map(|guid| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: guid,
        })
    };
    let input = register(input);
    let output = register(output);
    // Hardware transforms may be synchronous or asynchronous; both are requested.
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0,
    );
    let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: `activates` and `count` are valid out-pointers; `input`/`output` point to live
    // stack locals for the call, or are null when unconstrained.
    if MFTEnumEx(
        category,
        flags,
        input.as_ref().map(|info| info as *const MFT_REGISTER_TYPE_INFO),
        output.as_ref().map(|info| info as *const MFT_REGISTER_TYPE_INFO),
        &mut activates,
        &mut count,
    )
    .is_err()
        || activates.is_null()
    {
        return None;
    }

    let mut found = None;
    // SAFETY: `MFTEnumEx` succeeded and returned `count` entries in the CoTaskMem-allocated
    // `activates` array, which remains valid until `CoTaskMemFree` below.
    let list = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
    for slot in list.iter_mut() {
        let Some(activate) = slot.take() else {
            continue;
        };
        // SAFETY: `activate` is a live `IMFActivate` moved out of the enumeration array.
        let name = unsafe { friendly_name(&activate) };
        // Check the activation attributes before instantiating the driver transform at all.
        // SAFETY: `activate` inherits `IMFAttributes` and the attribute key is a static GUID.
        let is_async = unsafe { activate.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
        if is_async && !allow_async {
            tracing::debug!(
                transform = %name,
                "skipping asynchronous Media Foundation transform; synchronous caller has no event pump"
            );
            continue;
        }
        // SAFETY: `activate` is a valid COM object for the requested category; ActivateObject
        // returns a fresh `IMFTransform` reference or an error, in which case this candidate is
        // skipped.
        let Ok(transform) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else {
            continue;
        };
        // An asynchronous transform must be unlocked before it can be driven synchronously, and
        // unlocked async MFTs still run their internal work queue after `Release`.
        // SAFETY: `transform` is a live COM object; the attribute keys are static GUIDs.
        if is_async && let Ok(attributes) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
        }
        // Without a device manager the transform reads its input from system memory instead.
        // A transform that cannot accept the GPU manager is skipped rather than run half set up.
        let manager = if use_d3d {
            let Ok(manager) = device_manager() else {
                continue;
            };
            if attach(&transform, &manager).is_err() {
                continue;
            }
            Some(manager)
        } else {
            None
        };
        found = Some((transform, manager, name));
        break;
    }
    // SAFETY: `activates` is the CoTaskMem-allocated array returned by `MFTEnumEx` and is freed
    // exactly once here after the loop no longer touches it.
    unsafe { CoTaskMemFree(Some(activates.cast())) };
    found
}

/// Reads an activation object's friendly-name attribute into a UTF-16 string.
///
/// Falls back to `"unknown"` when the attribute cannot be read.
///
/// # Safety
///
/// `activate` must be a valid, live `IMFActivate` COM interface pointer.
unsafe fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    let mut length = 0u32;
    // SAFETY: `buffer` and `length` are valid stack locals and `activate` is live as required
    // by the caller; GetString writes at most 256 UTF-16 units into `buffer`.
    if activate
        .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buffer, Some(&mut length))
        .is_err()
    {
        return "unknown".into();
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// `MF_MT_FRAME_SIZE` / `MF_MT_FRAME_RATE` / `MF_MT_PIXEL_ASPECT_RATIO` pack two 32-bit values
/// into one 64-bit attribute.
///
/// `high` is the first element and occupies the upper 32 bits: the width for the frame size and
/// the numerator (horizontal value) for the frame rate or pixel aspect ratio. `low` is the
/// height, denominator or vertical aspect value.
pub fn packed(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_attributes_put_the_first_value_in_the_high_half() {
        assert_eq!(packed(1080, 1920), (1080u64 << 32) | 1920);
        assert_eq!(packed(60, 1), (60u64 << 32) | 1);
    }
}
