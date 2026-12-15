//! Shared Media Foundation plumbing (Windows only): start-up, the D3D11 device manager that
//! lets transforms use the GPU, hardware transform lookup, and small media-type helpers.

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

static STARTUP: OnceLock<Result<(), String>> = OnceLock::new();

/// COM initialisation for the calling thread; uninitialises on drop.
pub struct ComGuard {
    uninitialise: bool,
}

/// Starts COM on this thread and Media Foundation in this process (the latter only once).
pub fn start() -> Result<ComGuard, String> {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uninitialise = hr.is_ok();
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        return Err(format!("CoInitializeEx 失败：{hr:?}"));
    }
    let guard = ComGuard { uninitialise };
    STARTUP
        .get_or_init(|| unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|err| format!("MFStartup 失败：{err}"))
        })
        .clone()
        .map(|()| guard)
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninitialise {
            unsafe { CoUninitialize() };
        }
    }
}

/// A D3D11 device handed to Media Foundation transforms so they run on the GPU.
pub struct DeviceManager {
    manager: IMFDXGIDeviceManager,
    _device: ID3D11Device,
}

/// Creates a D3D11 device and wraps it in a Media Foundation device manager. The GPU is
/// tried first and the Windows software renderer second, so a machine without a usable GPU
/// driver still gets a device the transforms can work with.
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

fn device_manager_with(driver: D3D_DRIVER_TYPE) -> Result<DeviceManager, String> {
    unsafe {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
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
    /// The D3D11 device the transforms were given; used to stage frames for GPU encoders.
    pub fn device(&self) -> &ID3D11Device {
        &self._device
    }
}

/// Tells a transform to use the GPU behind `manager`. Must be called before its media types are
/// set, and `manager` must outlive the transform.
pub fn attach(transform: &IMFTransform, manager: &DeviceManager) -> Result<(), String> {
    unsafe {
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.manager.as_raw() as usize)
            .map_err(|err| format!("设置 D3D 设备管理器失败：{err}"))
    }
}

/// Finds a GPU transform of `category` that accepts `input` and produces `output` (video
/// subtypes; `None` leaves that side unconstrained). Returns the transform, the device manager
/// it was given, and its friendly name.
///
/// Hardware transforms are registered by the GPU driver (Intel, AMD, NVIDIA), which is how this
/// client reaches the GPU without any vendor SDK.
pub unsafe fn hardware_transform(
    category: GUID,
    input: Option<GUID>,
    output: Option<GUID>,
    use_d3d: bool,
) -> Option<(IMFTransform, Option<DeviceManager>, String)> {
    let register = |subtype: Option<GUID>| {
        subtype.map(|guid| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: guid,
        })
    };
    let input = register(input);
    let output = register(output);
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0,
    );
    let mut activates: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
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
    let list = unsafe { std::slice::from_raw_parts_mut(activates, count as usize) };
    for slot in list.iter_mut() {
        let Some(activate) = slot.take() else {
            continue;
        };
        let name = unsafe { friendly_name(&activate) };
        let Ok(transform) = (unsafe { activate.ActivateObject::<IMFTransform>() }) else {
            continue;
        };
        // An asynchronous transform must be unlocked before it can be driven synchronously.
        if let Ok(attributes) = unsafe { transform.GetAttributes() }
            && unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0
        {
            let _ = unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
        }
        // Without a device manager the transform reads its input from system memory instead.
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
    unsafe { CoTaskMemFree(Some(activates.cast())) };
    found
}

unsafe fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    let mut length = 0u32;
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
/// into one 64-bit attribute: the first argument is the high half. For the frame size that is
/// the width (height in the low half), for the frame rate the numerator.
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
