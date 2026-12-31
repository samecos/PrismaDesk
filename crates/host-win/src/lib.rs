//! PrismaDesk Windows host engine: capture, GPU color conversion, hardware encoding, audio, input
//! and the async streaming session used by the standalone `prismadesk-host` daemon.
//!
//! The crate is the Windows host side of PrismaDesk. It has two entry points: the standalone
//! `prismadesk-host` binary (`src/main.rs`) and the desktop client's host mode, which reuses the
//! capture, NVENC, audio and input modules. Every public module is re-exported at the crate root,
//! so `HostConfig`, `HostRuntime` and the backend types can be imported directly from
//! `prismadesk_host`.
//!
//! Module map:
//! - [`capture_dxgi_wgc`]: zero-copy DXGI Desktop Duplication, Windows Graphics Capture and a
//!   synthetic test-pattern backend.
//! - [`gpu_shader`]: D3D11 HLSL compute shaders converting BGRA to BT.709 YUV 4:4:4 or splitting
//!   Dual-NV12, plus CPU reference implementations.
//! - [`encode_nvenc`]: NVENC hardware encoder through dynamic `nvEncodeAPI64.dll` FFI, codec and
//!   chroma negotiation, and a synthetic fallback encoder.
//! - [`virtual_display`]: IDD virtual monitor lifecycle, Win32 display-mode matching/restore and
//!   privacy blanking.
//! - [`seamless_app`]: Seamless RemoteApp scanner, sandboxed launcher and Win32 `HWND`
//!   window/popup tree tracker.
//! - [`audio_wasapi`]: 48 kHz stereo WASAPI capture (system loopback or process-isolated) with
//!   resampling and a silent test capturer.
//! - [`input_power`]: Win32 `SendInput` input injection and Session 0 power commands.
//! - [`clipboard_win`]: Win32 clipboard synchronization for text, HTML and PNG/CF_DIB with echo
//!   suppression.
//! - [`control_banner`]: topmost click-through "remote control in progress" banner shown on the
//!   controlled desktop only while an authenticated session is active.
//! - [`net_info`]: local network-interface MAC enumeration reported in signaling `Register`.
//! - [`privacy_curtain`]: local blackout curtain windows and low-level physical input lockout.
//! - [`display_reconciler`]: platform-independent client display topology reconciliation with a
//!   mockable side-effect backend.
//! - [`session_runner`]: host session engine (`HostSessionEngine`), `HostConfig` and the async
//!   `HostRuntime` daemon.
//!
//! Platform support: the engine targets Windows. Windows-only APIs are gated behind
//! `#[cfg(windows)]`, and some components (for example the IDD client) provide a stub on other
//! platforms; pure negotiation, Dual-NV12 math and session-wiring tests use synthetic or dry-run
//! backends.

/// 48 kHz stereo WASAPI capture (system loopback or process-isolated) with resampling and a
/// silent test capturer.
pub mod audio_wasapi;
/// Zero-copy screen and window capture backends (DXGI Desktop Duplication, Windows Graphics
/// Capture, synthetic test pattern).
pub mod capture_dxgi_wgc;
/// Shared atomic `PasteText` validation, deduplication, and write-recheck-inject logic.
pub mod clipboard_paste;
/// Win32 clipboard synchronization with PlainText, HTML and PNG/CF_DIB codecs and echo
/// suppression.
pub mod clipboard_win;
/// On-demand, zero-daemon RDP-to-physical-console handoff helper (`PrismaDeskConsoleHandoff`).
pub mod console_handoff;
/// Topmost click-through "remote control in progress" banner shown on the controlled desktop
/// only while at least one authenticated remote-control session is active.
pub mod control_banner;
/// Platform-independent client display topology reconciliation with a mockable side-effect
/// backend.
pub mod display_reconciler;
/// NVENC hardware encoder (dynamic `nvEncodeAPI64.dll` FFI), codec/chroma negotiation and
/// synthetic fallback.
pub mod encode_nvenc;
/// D3D11 compute-shader dispatchers for BGRA to BT.709 YUV 4:4:4 and Dual-NV12 plus CPU
/// reference conversions.
pub mod gpu_shader;
/// Blocking duplex JSON client for the PrismaDesk IDD virtual-display driver control pipe.
pub mod idd_client;
/// Win32 `SendInput` input injection and Session 0 power commands.
pub mod input_power;
/// Local network-interface MAC enumeration for signaling `Register` Wake-on-LAN hints.
pub mod net_info;
/// NVENC SDK ABI definitions pinned to the SDK header layout.
mod nvenc_api;
/// Local privacy curtain windows (`WDA_EXCLUDEFROMCAPTURE`) and low-level physical input
/// lockout.
pub mod privacy_curtain;
/// Seamless RemoteApp app scanner, sandboxed launcher and Win32 window/popup tree tracking.
pub mod seamless_app;
/// Host session engine, configuration and the async signaling/streaming runtime.
pub mod session_runner;
/// IDD virtual monitor control, Win32 display-mode matching/restore and privacy blanking.
pub mod virtual_display;

pub use audio_wasapi::*;
pub use capture_dxgi_wgc::*;
pub use clipboard_win::*;
pub use console_handoff::*;
pub use control_banner::*;
pub use display_reconciler::*;
pub use encode_nvenc::*;
pub use gpu_shader::*;
pub use input_power::*;
pub use net_info::*;
pub use nvenc_api::*;
pub use privacy_curtain::*;
pub use seamless_app::*;
pub use session_runner::*;
pub use virtual_display::*;

/// Unit and live-hardware tests for the host engine.
///
/// Pure tests exercise codec negotiation, Dual-NV12 math, window tracking, virtual display
/// transitions and session wiring with synthetic or dry-run backends. Tests marked `#[ignore]`
/// need real NVENC/D3D11 hardware, and `#[cfg(windows)]` tests exercise live Win32, DXGI,
/// clipboard or WASAPI state and are only compiled on Windows.
#[cfg(test)]
mod tests {
    use prismadesk_proto::{
        ChromaFormat, ColorBitDepth, ControlMessage, CursorPixelFormat, CursorShapePayload,
        DisplayDescriptor, DisplayTopology, EncodeQualityMode, HostPowerCommand, InputEvent,
        MouseButton, SeamlessClientCommand, SeamlessWindowEvent, SeamlessWindowKind,
        SessionViewMode, VideoCodec, VideoFeedback, VirtualDisplayCommand, WindowBounds,
    };

    use super::*;

    /// Serializes live DXGI Desktop Duplication tests: only one duplication object may exist per
    /// physical output, so parallel tests in this binary would otherwise starve each other.
    #[cfg(windows)]
    fn dxgi_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ========================================================================
    // 1. NVENC RTX 5070 Ti Blackwell Codec / Chroma / Lossless / Dual-NV12 Tests
    // ========================================================================

    #[test]
    fn rtx_5070_ti_blackwell_negotiates_av1_444_hevc_444_lossless_and_dual_nv12() {
        let rtx5070ti = GpuCapabilityProfile::rtx_5070_ti();
        assert_eq!(rtx5070ti.vendor, GpuVendor::Nvidia);
        assert_eq!(rtx5070ti.nvidia_arch, Some(NvidiaArchitecture::Blackwell));
        assert!(rtx5070ti.supports_av1_444);
        assert!(rtx5070ti.supports_hevc_444);
        assert!(rtx5070ti.supports_hevc_lossless);

        // Case A: Client supports AV1 4:4:4 HW decode -> Blackwell RTX 5070 Ti selects AV1 YUV 4:4:4!
        let client_av1_444 = ClientCodecCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: true,
            supports_dual_nv12_shader: true,
            supports_hdr10: true,
            max_refresh_hz: 120,
            supports_420: None,
        };
        let cfg_av1 = NvencSessionConfig::negotiate(
            &rtx5070ti,
            &client_av1_444,
            EncodeQualityMode::VisualLossless444,
            3840,
            2160,
            120,
            120_000,
        );
        assert_eq!(cfg_av1.codec, VideoCodec::Av1);
        assert_eq!(cfg_av1.chroma, ChromaFormat::Yuv444Native);
        assert_eq!(cfg_av1.chroma_format_idc, 3);
        assert_eq!(cfg_av1.bit_depth, ColorBitDepth::Bit8Sdr);
        assert!(
            cfg_av1
                .degradation_reason
                .is_some_and(|reason| { reason.contains("HDR10") && reason.contains("8-bit SDR") })
        );
        assert_eq!(cfg_av1.tuning_info, NvEncTuningInfo::UltraLowLatency);
        assert!(cfg_av1.zero_reorder_delay);
        assert!(cfg_av1.intra_refresh);
        assert!(!cfg_av1.dual_nv12_mode);

        // Case B: Client supports HEVC 4:4:4 HW decode (e.g. Apple Silicon Mac) -> HEVC 4:4:4!
        let client_hevc_444 = ClientCodecCaps {
            supports_hevc_444_hw: true,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: true,
            max_refresh_hz: 120,
            supports_420: None,
        };
        let cfg_hevc = NvencSessionConfig::negotiate(
            &rtx5070ti,
            &client_hevc_444,
            EncodeQualityMode::VisualLossless444,
            3840,
            2160,
            120,
            150_000,
        );
        assert_eq!(cfg_hevc.codec, VideoCodec::Hevc);
        assert_eq!(cfg_hevc.chroma, ChromaFormat::Yuv444Native);
        assert_eq!(cfg_hevc.chroma_format_idc, 3);
        assert!(!cfg_hevc.dual_nv12_mode);

        // Case C: Hardware Lossless LAN mode -> HEVC 4:4:4 NV_ENC_TUNING_INFO_LOSSLESS + constQP = 0!
        let cfg_lossless = NvencSessionConfig::negotiate(
            &rtx5070ti,
            &client_hevc_444,
            EncodeQualityMode::HardwareLossless,
            3840,
            2160,
            120,
            300_000,
        );
        assert_eq!(cfg_lossless.codec, VideoCodec::Hevc);
        assert_eq!(cfg_lossless.chroma, ChromaFormat::Yuv444Native);
        assert_eq!(cfg_lossless.tuning_info, NvEncTuningInfo::Lossless);
        assert_eq!(cfg_lossless.const_qp, Some(0));
        assert_eq!(cfg_lossless.preset, NvEncPresetTier::P1);

        // Case D: Client only decodes 4:2:0 HW (e.g. older iPad/Android) -> Dual-NV12 2-instance 4:4:4!
        let client_420_only = ClientCodecCaps {
            supports_hevc_444_hw: false,
            supports_av1_444_hw: false,
            supports_dual_nv12_shader: true,
            supports_hdr10: false,
            max_refresh_hz: 120,
            supports_420: None,
        };
        let cfg_dual = NvencSessionConfig::negotiate(
            &rtx5070ti,
            &client_420_only,
            EncodeQualityMode::VisualLossless444,
            2732,
            2048,
            120,
            80_000,
        );
        assert_eq!(cfg_dual.chroma, ChromaFormat::Yuv444DualNv12);
        assert!(cfg_dual.dual_nv12_mode);
        assert_eq!(cfg_dual.chroma_format_idc, 1);

        // Case E: AMD Radeon Host GPU -> automatically falls back to Dual-NV12 for crisp 4:4:4!
        let amd_gpu = GpuCapabilityProfile::detect_from_adapter_name("AMD Radeon RX 7900 XTX");
        assert_eq!(amd_gpu.vendor, GpuVendor::Amd);
        assert!(!amd_gpu.supports_hevc_444);
        let cfg_amd_dual = NvencSessionConfig::negotiate(
            &amd_gpu,
            &client_hevc_444,
            EncodeQualityMode::VisualLossless444,
            2560,
            1440,
            120,
            80_000,
        );
        assert_eq!(cfg_amd_dual.chroma, ChromaFormat::Yuv444DualNv12);
        assert!(cfg_amd_dual.dual_nv12_mode);
    }

    // ========================================================================
    // 2. BT.709 YUV 4:4:4 & Dual-NV12 Chroma Split / Reconstruction Accuracy
    // ========================================================================

    #[test]
    fn bt709_yuv444_and_dual_nv12_preserve_1px_subpixel_chroma_accurately() {
        // Verify embedded HLSL compute shaders contain production threadgroups & BT.709 matrices
        assert!(BGRA_TO_YUV444_HLSL.contains("[numthreads(16, 16, 1)]"));
        assert!(BGRA_TO_YUV444_HLSL.contains("0.21260000"));
        assert!(BGRA_TO_DUAL_NV12_HLSL.contains("[numthreads(16, 16, 1)]"));
        assert!(BGRA_TO_DUAL_NV12_HLSL.contains("Stream1Y"));

        // Worst-case 1px alternating R/G/B/Yellow ClearType subpixel pattern (64x32)
        let width = 64usize;
        let height = 32usize;
        let original_bgra =
            SyntheticTestCaptureBackend::generate_subpixel_bgra(width as u32, height as u32, 3);

        // Native YUV 4:4:4 forward + inverse round-trip
        let planes = convert_bgra_to_yuv444_cpu(&original_bgra, width, height).expect("yuv444");
        let recon_444 = reconstruct_yuv444_to_bgra_cpu(&planes);
        assert_eq!(recon_444.len(), original_bgra.len());

        // Dual-NV12 chroma-split forward + inverse round-trip
        let dual = convert_bgra_to_dual_nv12_cpu(&original_bgra, width, height).expect("dual nv12");
        assert_eq!(dual.stream0.y.len(), width * height);
        assert_eq!(dual.stream0.uv.len(), (width / 2) * (height / 2) * 2);
        assert_eq!(dual.stream1.y.len(), width * height);
        assert_eq!(dual.stream1.uv.len(), (width / 2) * (height / 2) * 2);
        let recon_dual = reconstruct_dual_nv12_to_bgra_cpu(&dual);

        // Dual-NV12 reconstruction must be BIT-EXACT identical to Native YUV 4:4:4 reconstruction!
        assert_eq!(
            recon_dual, recon_444,
            "Dual-NV12 must reconstruct exact same 4:4:4 pixels as native planar YUV 4:4:4"
        );

        // Verify per-channel quantization error against original 8-bit BGRA is <= 2 LSB across all subpixels
        let mut max_err = 0i32;
        for (orig, rec) in original_bgra.iter().zip(recon_dual.iter()) {
            let err = (*orig as i32 - *rec as i32).abs();
            if err > max_err {
                max_err = err;
            }
        }
        assert!(
            max_err <= 2,
            "expected max 8-bit BT.709 round-trip quantization error <= 2, got {max_err}"
        );
    }

    // ========================================================================
    // 3. Seamless Window Tree Diffing (Main + #32768 Popup + Modal Dialog)
    // ========================================================================

    #[test]
    fn seamless_window_tracker_diffs_main_popup_menu_combo_tooltip_and_modal_dialog() {
        let mut tracker = SeamlessWindowTracker::new();
        tracker.track_pid(4242);

        let main_hwnd = 0x1001;
        let popup_hwnd = 0x2002;
        let dialog_hwnd = 0x3003;
        let combo_hwnd = 0x4004;
        let tooltip_hwnd = 0x5005;

        // Tick 1: Main application window opens
        let snap1 = vec![WindowSnapshot {
            hwnd: main_hwnd,
            owner_hwnd: 0,
            process_id: 4242,
            class_name: "Chrome_WidgetWin_1".into(),
            title: "Visual Studio Code".into(),
            bounds: WindowBounds {
                x: 16384,
                y: 0,
                width: 1600,
                height: 1000,
            },
            dpi_scale_percent: 150,
            is_resizable: true,
            is_focused: true,
            z_order: 0,
            is_tool_window: false,
            has_caption: true,
        }];
        let ev1 = tracker.reconcile_snapshot(&snap1);
        assert!(ev1.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowCreated { meta }
            if meta.window_id == main_hwnd && meta.kind == SeamlessWindowKind::MainWindow
        )));
        assert!(ev1.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowFocusChanged {
                focused_window_id: Some(id)
            } if *id == main_hwnd
        )));

        // Tick 2: User opens right-click `#32768` popup menu, `ComboLBox`, tooltip, and `#32770` Save Dialog
        let snap2 = vec![
            WindowSnapshot {
                title: "main.rs - Visual Studio Code".into(),
                is_focused: false,
                ..snap1[0].clone()
            },
            WindowSnapshot {
                hwnd: popup_hwnd,
                owner_hwnd: main_hwnd,
                process_id: 4242,
                class_name: "#32768".into(),
                title: String::new(),
                bounds: WindowBounds {
                    x: 16600,
                    y: 250,
                    width: 240,
                    height: 360,
                },
                dpi_scale_percent: 150,
                is_resizable: false,
                is_focused: false,
                z_order: 1,
                is_tool_window: true,
                has_caption: false,
            },
            WindowSnapshot {
                hwnd: dialog_hwnd,
                owner_hwnd: main_hwnd,
                process_id: 9999, // Owned cross-process COM file dialog still tracked via owner_hwnd!
                class_name: "#32770".into(),
                title: "Save As".into(),
                bounds: WindowBounds {
                    x: 16500,
                    y: 120,
                    width: 800,
                    height: 600,
                },
                dpi_scale_percent: 150,
                is_resizable: true,
                is_focused: true,
                z_order: 2,
                is_tool_window: false,
                has_caption: true,
            },
            WindowSnapshot {
                hwnd: combo_hwnd,
                owner_hwnd: dialog_hwnd,
                process_id: 4242,
                class_name: "ComboLBox".into(),
                title: String::new(),
                bounds: WindowBounds {
                    x: 16600,
                    y: 400,
                    width: 300,
                    height: 150,
                },
                dpi_scale_percent: 150,
                is_resizable: false,
                is_focused: false,
                z_order: 3,
                is_tool_window: true,
                has_caption: false,
            },
            WindowSnapshot {
                hwnd: tooltip_hwnd,
                owner_hwnd: main_hwnd,
                process_id: 4242,
                class_name: "tooltips_class32".into(),
                title: "Save file (Ctrl+S)".into(),
                bounds: WindowBounds {
                    x: 16420,
                    y: 60,
                    width: 140,
                    height: 28,
                },
                dpi_scale_percent: 150,
                is_resizable: false,
                is_focused: false,
                z_order: 4,
                is_tool_window: true,
                has_caption: false,
            },
        ];

        let ev2 = tracker.reconcile_snapshot(&snap2);
        assert!(ev2.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowTitleChanged { window_id, title }
            if *window_id == main_hwnd && title == "main.rs - Visual Studio Code"
        )));
        assert!(ev2.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowCreated { meta }
            if meta.window_id == popup_hwnd
                && meta.owner_window_id == main_hwnd
                && meta.kind == SeamlessWindowKind::PopupMenu
        )));
        assert!(ev2.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowCreated { meta }
            if meta.window_id == dialog_hwnd
                && meta.owner_window_id == main_hwnd
                && meta.kind == SeamlessWindowKind::Dialog
        )));
        assert!(ev2.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowCreated { meta }
            if meta.window_id == combo_hwnd && meta.kind == SeamlessWindowKind::ComboDropdown
        )));
        assert!(ev2.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowCreated { meta }
            if meta.window_id == tooltip_hwnd && meta.kind == SeamlessWindowKind::Tooltip
        )));
        assert!(ev2.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowFocusChanged {
                focused_window_id: Some(id)
            } if *id == dialog_hwnd
        )));

        // Tick 3: Popup menu and dialog close; main window moves & regains focus
        let mut moved_main = snap2[0].clone();
        moved_main.bounds.x = 16450;
        moved_main.bounds.width = 1800;
        moved_main.is_focused = true;

        let ev3 = tracker.reconcile_snapshot(&[moved_main]);
        assert!(ev3.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowGeometryChanged { window_id, bounds, .. }
            if *window_id == main_hwnd && bounds.x == 16450 && bounds.width == 1800
        )));
        assert!(ev3.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowClosed { window_id } if *window_id == popup_hwnd
        )));
        assert!(ev3.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowClosed { window_id } if *window_id == dialog_hwnd
        )));
        assert!(ev3.iter().any(|e| matches!(
            e,
            SeamlessWindowEvent::WindowFocusChanged {
                focused_window_id: Some(id)
            } if *id == main_hwnd
        )));
    }

    #[test]
    fn seamless_commands_require_tracked_window_and_close_waits_for_os_confirmation() {
        let mut controller = SeamlessAppController::new().with_dry_run(true);
        let mut virtual_display = VirtualDisplayController::new(DisplayTopology {
            displays: Vec::new(),
            privacy_blank_screen: false,
        })
        .with_dry_run(true);
        let snapshot = WindowSnapshot {
            hwnd: 0x1001,
            owner_hwnd: 0,
            process_id: 4242,
            class_name: "Notepad".into(),
            title: "Unsaved document".into(),
            bounds: WindowBounds {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            dpi_scale_percent: 100,
            is_resizable: true,
            is_focused: true,
            z_order: 0,
            is_tool_window: false,
            has_caption: true,
        };
        controller.tracker_mut().track_pid(4242);
        controller
            .tracker_mut()
            .reconcile_snapshot(std::slice::from_ref(&snapshot));

        let foreign_commands = vec![
            SeamlessClientCommand::MoveOrResizeWindow {
                window_id: 0xDEAD,
                new_bounds: snapshot.bounds,
            },
            SeamlessClientCommand::FocusWindow { window_id: 0xDEAD },
            SeamlessClientCommand::MinimizeWindow { window_id: 0xDEAD },
            SeamlessClientCommand::MaximizeOrRestoreWindow { window_id: 0xDEAD },
            SeamlessClientCommand::CloseWindow { window_id: 0xDEAD },
        ];
        for command in foreign_commands {
            assert!(
                controller
                    .handle_command(command, &mut virtual_display)
                    .is_empty(),
                "foreign HWND commands must not produce state changes"
            );
        }

        assert!(
            controller
                .handle_command(
                    SeamlessClientCommand::CloseWindow { window_id: 0x1001 },
                    &mut virtual_display,
                )
                .is_empty(),
            "WM_CLOSE is a request, not confirmation of closure"
        );
        assert!(
            controller.tracker().get_window(0x1001).is_some(),
            "a save prompt may keep the window alive"
        );
        let cancelled_close = controller
            .tracker_mut()
            .reconcile_snapshot(std::slice::from_ref(&snapshot));
        assert!(!cancelled_close.iter().any(|event| matches!(
            event,
            SeamlessWindowEvent::WindowClosed { window_id: 0x1001 }
        )));

        let confirmed_close = controller.tracker_mut().reconcile_snapshot(&[]);
        assert!(confirmed_close.iter().any(|event| matches!(
            event,
            SeamlessWindowEvent::WindowClosed { window_id: 0x1001 }
        )));
        assert!(controller.tracker().get_window(0x1001).is_none());
    }

    // ========================================================================
    // 4. Virtual Display Topology & Privacy Screen State Transitions
    // ========================================================================

    #[test]
    fn virtual_display_idd_lifecycle_and_privacy_screen_transitions() {
        let initial = DisplayTopology {
            displays: vec![DisplayDescriptor {
                display_id: 0,
                name: r"\\.\DISPLAY1".into(),
                gpu_adapter_name: "NVIDIA GeForce RTX 5070 Ti".into(),
                is_primary: true,
                is_virtual_idd: false,
                is_seamless_sandbox: false,
                desktop_x: 0,
                desktop_y: 0,
                width: 3840,
                height: 2160,
                refresh_hz: 144,
                dpi_scale_percent: 150,
                hdr_enabled: true,
            }],
            privacy_blank_screen: false,
        };

        let mut vd = VirtualDisplayController::new(initial).with_dry_run(true);

        // Create iPad Pro virtual monitor (2732x2048 @ 120Hz).
        // NOTE: `dry_run = true` simulates an INSTALLED PrismaDesk IDD driver so this unit test can
        // exercise the controller logic. In production (`dry_run = false`) the controller refuses to
        // advertise any monitor the driver did not create — see
        // `production_refuses_unbacked_virtual_monitors_without_idd_driver`.
        let topo1 = vd
            .apply_command(VirtualDisplayCommand::CreateMonitor {
                width: 2732,
                height: 2048,
                refresh_hz: 120,
                dpi_scale_percent: 200,
                hdr: true,
                for_seamless_sandbox: false,
            })
            .expect("create iPad Pro virtual display");
        assert_eq!(topo1.displays.len(), 2);
        let ipad_disp = &topo1.displays[1];
        assert!(ipad_disp.is_virtual_idd);
        assert!(!ipad_disp.is_seamless_sandbox);
        assert_eq!(ipad_disp.desktop_x, 3840);
        assert_eq!(ipad_disp.width, 2732);
        assert_eq!(ipad_disp.height, 2048);
        assert_eq!(ipad_disp.refresh_hz, 120);
        let ipad_id = ipad_disp.display_id;

        // Allocate offscreen Seamless App sandbox display
        let sandbox = vd
            .ensure_seamless_sandbox(2560, 1600, 120, 200)
            .expect("create sandbox display");
        assert!(sandbox.is_virtual_idd);
        assert!(sandbox.is_seamless_sandbox);
        assert!(sandbox.desktop_x >= SEAMLESS_SANDBOX_BASE_X);
        // Second call returns the same sandbox without duplicating
        let sandbox2 = vd.ensure_seamless_sandbox(2560, 1600, 120, 200).unwrap();
        assert_eq!(sandbox2.display_id, sandbox.display_id);

        // Resize iPad Pro display to Mac Retina 3024x1964@120Hz
        let topo2 = vd
            .apply_command(VirtualDisplayCommand::ResizeMonitor {
                display_id: ipad_id,
                width: 3024,
                height: 1964,
                refresh_hz: 120,
                dpi_scale_percent: 200,
            })
            .expect("resize virtual display");
        assert_eq!(
            topo2
                .displays
                .iter()
                .find(|d| d.display_id == ipad_id)
                .unwrap()
                .width,
            3024
        );

        // Attempting to remove physical display 0 must fail!
        let err = vd
            .apply_command(VirtualDisplayCommand::RemoveMonitor { display_id: 0 })
            .unwrap_err();
        assert!(matches!(err, VirtualDisplayError::NotVirtualDisplay(0)));

        // Enable & disable physical monitor privacy screen blanking
        let topo_priv = vd
            .apply_command(VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors { enabled: true })
            .expect("enable privacy screen");
        assert!(topo_priv.privacy_blank_screen);

        let topo_unpriv = vd
            .apply_command(VirtualDisplayCommand::SetPrivacyBlankPhysicalMonitors {
                enabled: false,
            })
            .expect("disable privacy screen");
        assert!(!topo_unpriv.privacy_blank_screen);

        // Remove virtual iPad Pro display cleanly
        let topo_removed = vd
            .apply_command(VirtualDisplayCommand::RemoveMonitor {
                display_id: ipad_id,
            })
            .expect("remove virtual display");
        assert!(
            topo_removed
                .displays
                .iter()
                .all(|d| d.display_id != ipad_id)
        );
    }

    // ========================================================================
    // 5. NACK Shard Retransmission, Reference Frame Invalidation, Cursor Cache,
    //    Auth, Seamless Launch, Input & Power Dry-Run End-to-End Wiring
    // ========================================================================

    #[test]
    fn nack_retransmission_and_reference_frame_invalidation_wiring() {
        let cfg = HostConfig {
            access_password: Some("rtx-5070ti-secret".into()),
            dry_run_power: true,
            ..HostConfig::default()
        };
        let mut engine = HostSessionEngine::new_synthetic_rtx5070ti(cfg, 640, 360).expect("engine");

        // 1. Authenticate with valid SHA-256 proof
        let auth_replies = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "macbook-m4".into(),
                password_proof_sha256: compute_password_proof_sha256("rtx-5070ti-secret"),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            })
            .expect("auth");
        assert!(engine.is_authenticated());
        assert!(auth_replies.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, host_gpu_name, .. })
            if host_gpu_name.contains("RTX 5070 Ti")
        )));

        // 2. Client advertises 4:2:0-only HW decoder + Dual-NV12 shader -> host renegotiates Dual-NV12!
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::ClientCodecCapabilities {
                    supports_hevc_444_hw: false,
                    supports_av1_444_hw: false,
                    supports_dual_nv12_shader: true,
                    supports_hdr10: false,
                    max_refresh_hz: 120,
                },
            ))
            .expect("negotiate dual nv12");
        assert!(
            engine
                .track_encoder(1)
                .expect("track 1")
                .config()
                .dual_nv12_mode
        );
        assert_eq!(
            engine.track_encoder(1).expect("track 1").config().chroma,
            ChromaFormat::Yuv444DualNv12
        );

        // 3. Produce tick 1 -> must emit cursor WITH bitmap + shards for BOTH substream 0 and substream 1!
        let tick1 = engine.produce_media_tick().expect("tick 1");
        assert!(
            tick1
                .cursor
                .as_ref()
                .and_then(|c| c.shape.as_ref())
                .is_some()
        );
        assert!(
            tick1
                .video_shards
                .iter()
                .any(|s| s.header.substream_id == 0)
        );
        assert!(
            tick1
                .video_shards
                .iter()
                .any(|s| s.header.substream_id == 1)
        );
        assert!(tick1.audio.is_some());

        // Phase split used by the session runner: capture + encode under the engine lock, FEC outside.
        let raw = engine.capture_and_encode().expect("raw tick");
        let phase_b_shards = packetize_media_tick(&raw).expect("phase B");
        assert!(phase_b_shards.iter().any(|s| s.header.substream_id == 0));
        assert!(phase_b_shards.iter().any(|s| s.header.substream_id == 1));

        let first_shard = &tick1.video_shards[0];
        let target_track = first_shard.header.track_id;
        let target_frame = first_shard.header.frame_id;
        let target_shard_idx = first_shard.header.shard_index;

        // 4. Produce tick 2 -> cursor shape did NOT change, so shape bitmap MUST be omitted (None)!
        let tick2 = engine.produce_media_tick().expect("tick 2");
        let c2 = tick2.cursor.as_ref().expect("cursor tick 2");
        assert!(
            c2.shape.is_none(),
            "cursor shape cache must omit bitmap when shape hash matches"
        );
        assert_ne!(c2.shape_hash, 0);

        // 5. SelectiveNack for lost shard -> must return exact cached shard(s) immediately!
        let nack_actions = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::SelectiveNack {
                    track_id: target_track,
                    frame_id: target_frame,
                    missing_shards: vec![target_shard_idx],
                },
            ))
            .expect("selective nack");
        assert!(
            !nack_actions.is_empty(),
            "NACK retransmit cache must return missing shard(s)"
        );
        assert!(nack_actions.iter().all(|a| matches!(
            a,
            SessionOutboundAction::RetransmitShard(s)
            if s.header.track_id == target_track
                && s.header.frame_id == target_frame
                && s.header.shard_index == target_shard_idx
        )));

        // 6. InvalidateReferenceFrame -> wired directly to NVENC `invalidate_reference_frames`!
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::InvalidateReferenceFrame {
                    track_id: target_track,
                    damaged_frame_id: target_frame,
                    last_good_frame_id: 0,
                },
            ))
            .expect("invalidate ref frame");
        assert_eq!(
            engine
                .track_encoder(1)
                .expect("track 1")
                .last_invalidation(),
            Some(ReferenceInvalidationRecord {
                damaged_frame_id: target_frame,
                last_good_frame_id: 0,
            })
        );

        // 7. Input batch + dry-run power command + seamless app catalog request
        engine
            .handle_control_message(ControlMessage::InputBatch(vec![
                InputEvent::MouseMoveAbsolute {
                    surface_id: 0,
                    norm_x: 0.5,
                    norm_y: 0.5,
                },
                InputEvent::MouseButton {
                    surface_id: 0,
                    button: MouseButton::Left,
                    pressed: true,
                },
                InputEvent::UnicodeText {
                    text: "你好 PrismaDesk".into(),
                },
            ]))
            .expect("inject input batch");
        assert_eq!(engine.input_injector().injected_count(), 3);

        engine
            .handle_control_message(ControlMessage::Power(HostPowerCommand::SendCtrlAltDel))
            .expect("power dry run");
        assert_eq!(
            engine.power_manager().executed_commands(),
            &[HostPowerCommand::SendCtrlAltDel]
        );

        let catalog_actions = engine
            .handle_control_message(ControlMessage::SeamlessCommand(
                SeamlessClientCommand::RequestAppCatalog,
            ))
            .expect("request app catalog");
        assert!(catalog_actions.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::SeamlessEvent(
                SeamlessWindowEvent::AppCatalogUpdated { apps }
            )) if !apps.is_empty()
        )));
    }

    #[test]
    fn cursor_shape_cache_deduplicates_identical_bitmaps_and_sends_on_change() {
        let mut cache = CursorShapeCache::new();
        let arrow = CursorShapePayload {
            format: CursorPixelFormat::Rgba8,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            pixels: vec![255; 16],
        };
        let ibeam = CursorShapePayload {
            format: CursorPixelFormat::MonochromeAndXor,
            width: 2,
            height: 4,
            hotspot_x: 1,
            hotspot_y: 2,
            pixels: vec![0xAA; 16],
        };

        let u1 = cache.build_update(0, 10, 20, true, Some(arrow.clone()));
        assert!(u1.shape.is_some());

        let u2 = cache.build_update(0, 15, 25, true, Some(arrow.clone()));
        assert!(u2.shape.is_none());
        assert_eq!(u1.shape_hash, u2.shape_hash);

        let u3 = cache.build_update(0, 20, 30, true, Some(ibeam));
        assert!(u3.shape.is_some());
        assert_ne!(u3.shape_hash, u1.shape_hash);

        // Switching back to already-cached arrow cursor omits bitmap too!
        let u4 = cache.build_update(0, 25, 35, true, Some(arrow));
        assert!(u4.shape.is_none());
        assert_eq!(u4.shape_hash, u1.shape_hash);
    }

    /// Real DXGI backend: the client must receive the initial cursor state (position + bitmap)
    /// and a keepalive even when the desktop image never changes and the mouse never moves.
    #[cfg(windows)]
    #[test]
    fn dxgi_backend_emits_initial_cursor_state_and_keepalive_without_pointer_motion() {
        use crate::capture_dxgi_wgc::windows_dxgi::DxgiWgcCaptureBackend;

        // DXGI Desktop Duplication allows one duplication per output: serialize with the other
        // live DXGI tests in this binary so parallel runs cannot starve this one.
        let _guard = dxgi_test_lock();

        let Ok(mut backend) = DxgiWgcCaptureBackend::new(0) else {
            eprintln!("skipped: no D3D11 device / DXGI output available in this session");
            return;
        };
        let target = CaptureTarget::DesktopDisplay { display_id: 0 };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut updates = Vec::new();
        while std::time::Instant::now() < deadline && updates.len() < 2 {
            let frame = backend
                .capture_next_frame(target, 4)
                .expect("DXGI capture tick must not fail");
            if let Some(cursor) = frame.and_then(|f| f.cursor_update) {
                updates.push(cursor);
            }
            if let Some(cursor) = backend.take_cursor_update(0) {
                updates.push(cursor);
            }
        }

        if updates.is_empty() {
            eprintln!("skipped: no cursor source available (headless session)");
            return;
        }
        let first = &updates[0];
        let shape = first
            .shape
            .as_ref()
            .expect("initial cursor update must carry the cursor bitmap");
        assert_ne!(first.shape_hash, 0);
        assert!(shape.width > 0 && shape.height > 0);
        assert!(!shape.pixels.is_empty());
        assert!(
            updates.len() >= 2,
            "expected a cursor keepalive within 3s without pointer motion, got {} update(s)",
            updates.len()
        );
        assert!(
            updates.iter().skip(1).any(|u| u.shape.is_none()),
            "a keepalive must not re-send an unchanged cursor bitmap"
        );
    }

    /// Hardware NVENC round-trip tests against the real GPU (ignored by default: they need an
    /// NVIDIA GPU with NVENC and an interactive desktop session).
    #[cfg(windows)]
    mod nvenc_hardware_tests {
        use std::ffi::c_void;
        use std::path::PathBuf;
        use std::process::Command;

        use prismadesk_proto::EncodeQualityMode;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT, ID3D11Resource, ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        use windows::core::Interface;

        use crate::capture_dxgi_wgc::windows_dxgi::DxgiWgcCaptureBackend;
        use crate::capture_dxgi_wgc::{CapturedFrame, CapturedPixelSource};
        use crate::encode_nvenc::{
            ClientCodecCaps, GpuCapabilityProfile, NvencHardwareEncoder, NvencSessionConfig,
            VideoEncoderBackend, probe_nvenc_driver_caps,
        };

        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;

        /// Off-screen BGRA8 texture uploaded with the test pattern, its capture backend and the
        /// CPU copy of the pattern for reference comparisons.
        struct TestSurface {
            backend: DxgiWgcCaptureBackend,
            texture: ID3D11Texture2D,
            pixels: Vec<u8>,
        }

        /// Builds the 1920x1080 BGRA8 test pattern: colour bars, a grey ramp, and a band of 1px
        /// red/green stripes (the worst case for 4:2:0 chroma subsampling).
        fn test_pattern() -> Vec<u8> {
            let mut pixels = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let i = ((y * WIDTH + x) * 4) as usize;
                    let (b, g, r) = if y > HEIGHT / 2 {
                        let v = (x * 255 / WIDTH) as u8;
                        (v, v, v)
                    } else if y > HEIGHT / 4 {
                        if x % 2 == 0 { (0, 0, 255) } else { (0, 255, 0) }
                    } else {
                        match x / (WIDTH / 8) {
                            0 => (255, 255, 255),
                            1 => (0, 255, 255),
                            2 => (255, 255, 0),
                            3 => (0, 255, 0),
                            4 => (255, 0, 255),
                            5 => (0, 0, 255),
                            6 => (255, 0, 0),
                            _ => (0, 0, 0),
                        }
                    };
                    pixels[i] = b;
                    pixels[i + 1] = g;
                    pixels[i + 2] = r;
                    pixels[i + 3] = 255;
                }
            }
            pixels
        }

        /// Creates a 1920x1080 BGRA8 texture on a fresh capture backend and uploads the test
        /// pattern into it.
        fn create_surface() -> TestSurface {
            let backend = DxgiWgcCaptureBackend::new(0).expect("D3D11 device");
            let desc = D3D11_TEXTURE2D_DESC {
                Width: WIDTH,
                Height: HEIGHT,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: `desc` is a valid local descriptor, `texture` is a valid out-pointer for the
            // duration of the call, and the D3D11 device is live.
            unsafe {
                backend
                    .d3d11_device()
                    .CreateTexture2D(&desc, None, Some(&mut texture))
            }
            .expect("create test texture");
            let texture = texture.expect("texture");
            let pixels = test_pattern();
            let resource: ID3D11Resource = texture.cast().expect("ID3D11Resource");
            // SAFETY: `pixels` holds `WIDTH * HEIGHT * 4` bytes from `test_pattern()`, the source
            // depth pitch is `WIDTH * 4`, and the destination texture has the same dimensions, so
            // the upload stays in bounds of both buffers.
            unsafe {
                backend.d3d11_context().UpdateSubresource(
                    &resource,
                    0,
                    None,
                    pixels.as_ptr() as *const c_void,
                    WIDTH * 4,
                    0,
                );
            }
            TestSurface {
                backend,
                texture,
                pixels,
            }
        }

        /// Negotiates the RTX 5070 Ti profile for `quality` against a 4:4:4-capable client.
        fn negotiate(quality: EncodeQualityMode) -> NvencSessionConfig {
            NvencSessionConfig::negotiate(
                &GpuCapabilityProfile::rtx_5070_ti(),
                &ClientCodecCaps::default(),
                quality,
                WIDTH,
                HEIGHT,
                60,
                100_000,
            )
        }

        /// Encodes `frames` copies of the test surface with the hardware encoder and returns the
        /// concatenated bitstream plus `(bytes, is_keyframe)` per frame.
        fn encode_frames(
            surface: &TestSurface,
            cfg: NvencSessionConfig,
            frames: u64,
        ) -> (Vec<u8>, Vec<(usize, bool)>, NvencSessionConfig) {
            let device = surface.backend.d3d11_device();
            let mut encoder =
                NvencHardwareEncoder::try_create(cfg, device.as_raw()).expect("NVENC session");
            assert!(encoder.is_hardware());
            let mut stream = Vec::new();
            let mut info = Vec::new();
            for seq in 1..=frames {
                let frame = CapturedFrame {
                    surface_id: 0,
                    width: WIDTH,
                    height: HEIGHT,
                    frame_seq: seq,
                    capture_timestamp_us: 1_000_000 * seq,
                    dirty_rects: Vec::new(),
                    cursor_update: None,
                    pixels: CapturedPixelSource::GpuD3d11Texture {
                        raw_texture_ptr: surface.texture.as_raw() as usize,
                        raw_device_ptr: device.as_raw() as usize,
                    },
                };
                let out = encoder.encode_frame(&frame, false).expect("NVENC encode");
                assert_eq!(out.len(), 1);
                info.push((out[0].bitstream.len(), out[0].is_keyframe));
                stream.extend_from_slice(&out[0].bitstream);
            }
            let resolved = encoder.config().clone();
            (stream, info, resolved)
        }

        /// Returns the workspace `target/` path used to stage bitstreams for ffmpeg checks.
        fn out_path(name: &str) -> PathBuf {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(name)
        }

        /// Pixel format ffmpeg reports for the stream (e.g. `yuv420p`); `None` when ffmpeg is missing.
        fn probe_pix_fmt(path: &PathBuf, input_format: &str) -> Option<String> {
            let output = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-f",
                    input_format,
                    "-i",
                    path.to_str()?,
                    "-frames:v",
                    "1",
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .ok()?;
            let log = String::from_utf8_lossy(&output.stderr);
            ["yuv444p", "yuv422p", "yuv420p", "yuv410p", "gray"]
                .iter()
                .find(|fmt| log.contains(**fmt))
                .map(|fmt| fmt.to_string())
        }
        /// Decodes the first frame to planar YUV 4:4:4 with ffmpeg; `None` when ffmpeg is missing
        /// or the stream does not decode. `input_format` is the raw demuxer (`hevc` / `obu`).
        fn decode_first_frame_yuv444(path: &PathBuf, input_format: &str) -> Option<Vec<u8>> {
            let output = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    input_format,
                    "-i",
                    path.to_str()?,
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "yuv444p",
                    "-",
                ])
                .output()
                .ok()?;
            let expected = (WIDTH * HEIGHT * 3) as usize;
            (output.status.success() && output.stdout.len() == expected).then_some(output.stdout)
        }

        /// Converts the decoded YUV 4:4:4 frame back to RGB with the given matrix and returns
        /// `(PSNR in dB, max absolute channel error)` against the source BGRA pattern.
        fn psnr(source_bgra: &[u8], yuv: &[u8], bt709: bool) -> (f64, i32) {
            let plane = (WIDTH * HEIGHT) as usize;
            let (kr, kg_b, kg_r, kb) = if bt709 {
                (1.5748, -0.1873, -0.4681, 1.8556)
            } else {
                (1.402, -0.344_136, -0.714_136, 1.772)
            };
            let mut sum_sq = 0.0f64;
            let mut max_err = 0i32;
            for i in 0..plane {
                // Limited-range YCbCr (Y in 16..=235, Cb/Cr in 16..=240); the matrix coefficients
                // are selected by `bt709`.
                let y = (yuv[i] as f64 - 16.0) * 255.0 / 219.0;
                let cb = (yuv[plane + i] as f64 - 128.0) * 255.0 / 224.0;
                let cr = (yuv[2 * plane + i] as f64 - 128.0) * 255.0 / 224.0;
                let r = (y + kr * cr).round().clamp(0.0, 255.0);
                let g = (y + kg_b * cb + kg_r * cr).round().clamp(0.0, 255.0);
                let b = (y + kb * cb).round().clamp(0.0, 255.0);
                for (decoded, original) in [
                    (b, source_bgra[i * 4]),
                    (g, source_bgra[i * 4 + 1]),
                    (r, source_bgra[i * 4 + 2]),
                ] {
                    let err = (decoded - original as f64).abs();
                    sum_sq += err * err;
                    max_err = max_err.max(err as i32);
                }
            }
            let mse = sum_sq / (plane as f64 * 3.0);
            let psnr = if mse == 0.0 {
                99.0
            } else {
                10.0 * (255.0f64 * 255.0 / mse).log10()
            };
            (psnr, max_err)
        }

        /// Asserts that a decoded native 4:4:4 frame keeps 1px chroma detail and matches the
        /// source under BT.709 better than under BT.601.
        fn assert_decoded_native_444(surface: &TestSurface, yuv: &[u8]) {
            let row = ((HEIGHT / 4 + HEIGHT / 8) * WIDTH) as usize;
            let u = &yuv[(WIDTH * HEIGHT) as usize..];
            assert!(
                u[row] != u[row + 1],
                "chroma must alternate per pixel (native 4:4:4), got {} and {}",
                u[row],
                u[row + 1]
            );
            let (psnr709, _) = psnr(&surface.pixels, yuv, true);
            let (psnr601, _) = psnr(&surface.pixels, yuv, false);
            println!(
                "decoded 4:4:4 frame: PSNR BT.709 = {psnr709:.2} dB, BT.601 = {psnr601:.2} dB"
            );
            assert!(
                psnr709 > 30.0 && psnr709 > psnr601,
                "expected a faithful BT.709 4:4:4 frame, got {psnr709:.2} dB (BT.601 {psnr601:.2} dB)"
            );
        }

        /// Reads an NV12 texture back through a staging copy: `(Y plane, interleaved UV plane)`.
        fn read_nv12(
            device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
            context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
            tex: &ID3D11Texture2D,
        ) -> (Vec<u8>, Vec<u8>) {
            use windows::Win32::Graphics::Direct3D11::{
                D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
                D3D11_USAGE_STAGING,
            };
            use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

            let desc = D3D11_TEXTURE2D_DESC {
                Width: WIDTH,
                Height: HEIGHT,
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
            let mut staging = None;
            // SAFETY: `desc` is a valid local NV12 staging descriptor and `staging` is a valid
            // out-pointer; the device is live.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
                .expect("staging texture");
            let staging = staging.expect("staging texture");
            // SAFETY: both textures are valid, live ID3D11Texture2D objects on the same device
            // with identical NV12 `WIDTH x HEIGHT` descriptors.
            unsafe { context.CopyResource(&staging, tex) };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: `staging` was created with CPU read access and `mapped` is a valid
            // out-pointer for the returned row pitch and data pointer; it is unmapped below.
            unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
                .expect("map staging");
            let pitch = mapped.RowPitch as usize;
            let data = mapped.pData as *const u8;
            let mut y = Vec::with_capacity((WIDTH * HEIGHT) as usize);
            for row in 0..HEIGHT as usize {
                // SAFETY: the mapped NV12 staging texture has `pitch >= WIDTH` bytes per row for
                // `HEIGHT` rows, so every slice lies inside one mapped row.
                y.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(data.add(row * pitch), WIDTH as usize)
                });
            }
            let mut uv = Vec::with_capacity((WIDTH * HEIGHT / 2) as usize);
            for row in 0..(HEIGHT / 2) as usize {
                // SAFETY: NV12 chroma rows start at row `HEIGHT` and there are `HEIGHT / 2` of
                // them, all inside the same mapped allocation.
                uv.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(
                        data.add((HEIGHT as usize + row) * pitch),
                        WIDTH as usize,
                    )
                });
            }
            // SAFETY: `staging` is currently mapped by the `Map` call above and is unmapped once.
            unsafe { context.Unmap(&staging, 0) };
            (y, uv)
        }

        /// Verifies that the Dual-NV12 compute shader matches the CPU reference layout within
        /// 1 LSB per sample for both substreams.
        #[test]
        #[ignore = "requires a D3D11 GPU"]
        fn d3d11_dual_nv12_compute_shader_matches_cpu_reference() {
            use crate::gpu_shader::convert_bgra_to_dual_nv12_cpu;
            use crate::gpu_shader::d3d11::D3D11ColorSpaceConverter;

            let surface = create_surface();
            let device = surface.backend.d3d11_device();
            let context = surface.backend.d3d11_context();
            let mut converter =
                D3D11ColorSpaceConverter::new(device.clone(), context.clone()).expect("converter");
            let targets = converter
                .dispatch_bgra_to_dual_nv12(&surface.texture, WIDTH, HEIGHT)
                .expect("dispatch dual nv12");
            let reference =
                convert_bgra_to_dual_nv12_cpu(&surface.pixels, WIDTH as usize, HEIGHT as usize)
                    .expect("cpu reference");

            for (label, tex, expected) in [
                ("stream0", &targets.stream0_nv12, &reference.stream0),
                ("stream1", &targets.stream1_nv12, &reference.stream1),
            ] {
                let (y, uv) = read_nv12(device, context, tex);
                for (plane, gpu, reference) in [("Y", &y, &expected.y), ("UV", &uv, &expected.uv)] {
                    let max_diff = gpu
                        .iter()
                        .zip(reference)
                        .map(|(a, b)| (*a as i32 - *b as i32).abs())
                        .max()
                        .unwrap_or(0);
                    let differing = gpu.iter().zip(reference).filter(|(a, b)| a != b).count();
                    println!(
                        "{label} {plane}: max diff {max_diff}, {differing} of {} samples differ",
                        gpu.len()
                    );
                    assert!(
                        max_diff <= 1,
                        "{label} {plane} plane must match the CPU reference within 1 LSB (GPU float32 rounding), max diff {max_diff}"
                    );
                }
            }
        }

        /// Decodes the first frame as raw planar 4:2:0: full-resolution Y, then interleaved UV.
        fn decode_first_frame_nv12(path: &PathBuf, input_format: &str) -> Option<Vec<u8>> {
            let output = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    input_format,
                    "-i",
                    path.to_str()?,
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "nv12",
                    "-",
                ])
                .output()
                .ok()?;
            let expected = (WIDTH * HEIGHT * 3 / 2) as usize;
            (output.status.success() && output.stdout.len() == expected).then_some(output.stdout)
        }

        /// Reconstructs full 4:4:4 BGRA from two decoded NV12 substreams with the CPU reference
        /// and returns (PSNR in dB, max channel error) against the source pattern.
        fn dual_nv12_psnr(source_bgra: &[u8], stream0: &[u8], stream1: &[u8]) -> (f64, i32) {
            use crate::gpu_shader::{
                DualNv12Frames, Nv12Surface, reconstruct_dual_nv12_to_bgra_cpu,
            };

            let plane = (WIDTH * HEIGHT) as usize;
            let surface = |raw: &[u8]| Nv12Surface {
                width: WIDTH as usize,
                height: HEIGHT as usize,
                y: raw[..plane].to_vec(),
                uv: raw[plane..].to_vec(),
            };
            let dual = DualNv12Frames {
                width: WIDTH as usize,
                height: HEIGHT as usize,
                stream0: surface(stream0),
                stream1: surface(stream1),
            };
            let bgra = reconstruct_dual_nv12_to_bgra_cpu(&dual);

            let mut sum_sq = 0.0f64;
            let mut max_err = 0i32;
            for (decoded, original) in bgra.chunks_exact(4).zip(source_bgra.chunks_exact(4)) {
                for channel in 0..3 {
                    let err = (decoded[channel] as f64 - original[channel] as f64).abs();
                    sum_sq += err * err;
                    max_err = max_err.max(err as i32);
                }
            }
            let mse = sum_sq / (plane as f64 * 3.0);
            let psnr = if mse == 0.0 {
                99.0
            } else {
                10.0 * (255.0f64 * 255.0 / mse).log10()
            };
            (psnr, max_err)
        }

        /// Encodes with the Dual-NV12 profile; returns both substreams, per-frame sizes of
        /// substream 0, and the configuration the encoder actually used.
        fn encode_dual_frames(
            surface: &TestSurface,
            cfg: NvencSessionConfig,
            frames: u64,
        ) -> (Vec<u8>, Vec<u8>, Vec<(usize, bool)>, NvencSessionConfig) {
            let device = surface.backend.d3d11_device();
            let mut encoder =
                NvencHardwareEncoder::try_create(cfg, device.as_raw()).expect("NVENC session");
            let mut stream0 = Vec::new();
            let mut stream1 = Vec::new();
            let mut info = Vec::new();
            for seq in 1..=frames {
                let frame = CapturedFrame {
                    surface_id: 0,
                    width: WIDTH,
                    height: HEIGHT,
                    frame_seq: seq,
                    capture_timestamp_us: 1_000_000 * seq,
                    dirty_rects: Vec::new(),
                    cursor_update: None,
                    pixels: CapturedPixelSource::GpuD3d11Texture {
                        raw_texture_ptr: surface.texture.as_raw() as usize,
                        raw_device_ptr: device.as_raw() as usize,
                    },
                };
                let out = encoder.encode_frame(&frame, false).expect("NVENC encode");
                assert_eq!(out.len(), 2, "Dual-NV12 must produce two substreams");
                assert_eq!((out[0].substream_id, out[1].substream_id), (0, 1));
                assert_eq!(out[0].frame_id, out[1].frame_id);
                info.push((out[0].bitstream.len(), out[0].is_keyframe));
                stream0.extend_from_slice(&out[0].bitstream);
                stream1.extend_from_slice(&out[1].bitstream);
            }
            let resolved = encoder.config().clone();
            (stream0, stream1, info, resolved)
        }

        /// Dual-NV12: one compute-shader pass plus two 4:2:0 NVENC sessions must carry 4:4:4 chroma.
        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_dual_nv12_encodes_two_substreams() {
            let surface = create_surface();
            let client_420_only = ClientCodecCaps {
                supports_hevc_444_hw: false,
                supports_av1_444_hw: false,
                supports_dual_nv12_shader: true,
                supports_hdr10: false,
                max_refresh_hz: 120,
                supports_420: None,
            };
            let cfg = NvencSessionConfig::negotiate(
                &GpuCapabilityProfile::rtx_5070_ti(),
                &client_420_only,
                EncodeQualityMode::VisualLossless444,
                WIDTH,
                HEIGHT,
                60,
                100_000,
            );
            assert!(cfg.dual_nv12_mode);
            assert_eq!(cfg.chroma_format_idc, 1);

            let (stream0, stream1, info, resolved) = encode_dual_frames(&surface, cfg, 5);
            println!(
                "Dual-NV12 {:?} substream 0 (bytes, keyframe): {info:?}",
                resolved.codec
            );
            assert!(info[0].1, "first frame must be a keyframe");

            let demuxer = match resolved.codec {
                prismadesk_proto::VideoCodec::Av1 => "obu",
                _ => "hevc",
            };
            let path0 = out_path("nvenc-selftest-dual0.obu");
            let path1 = out_path("nvenc-selftest-dual1.obu");
            std::fs::write(&path0, &stream0).expect("write substream 0");
            std::fs::write(&path1, &stream1).expect("write substream 1");
            let (Some(raw0), Some(raw1)) = (
                decode_first_frame_nv12(&path0, demuxer),
                decode_first_frame_nv12(&path1, demuxer),
            ) else {
                eprintln!("ffmpeg unavailable or decode failed; skipped decode check");
                return;
            };

            let (psnr, max_err) = dual_nv12_psnr(&surface.pixels, &raw0, &raw1);
            println!(
                "Dual-NV12 reconstructed 4:4:4: PSNR {psnr:.2} dB, max channel error {max_err}"
            );
            assert!(
                psnr > 30.0,
                "two 4:2:0 substreams must reconstruct a faithful 4:4:4 frame, got {psnr:.2} dB"
            );
        }

        /// AV1 is available as 4:2:0 on current drivers (AV1 4:4:4 is rejected by NVENC on this GPU).
        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_av1_420_encodes_and_decodes() {
            let surface = create_surface();
            let cfg = negotiate(EncodeQualityMode::AdaptiveWan);
            assert_eq!(cfg.codec, prismadesk_proto::VideoCodec::Av1);
            assert_eq!(cfg.chroma, prismadesk_proto::ChromaFormat::Yuv420);
            let (stream, info, resolved) = encode_frames(&surface, cfg, 5);
            assert_eq!(resolved.codec, prismadesk_proto::VideoCodec::Av1);
            println!("AV1 4:2:0 frame sizes (bytes, keyframe): {info:?}");
            assert!(info[0].1, "first frame must be a keyframe");
            assert!(
                info[0].0 > 8_000,
                "keyframe should be substantial, got {} bytes",
                info[0].0
            );

            let path = out_path("nvenc-selftest-420.obu");
            std::fs::write(&path, &stream).expect("write bitstream");
            let Some(pix_fmt) = probe_pix_fmt(&path, "obu") else {
                eprintln!(
                    "ffmpeg unavailable or decode failed; skipped decode check ({})",
                    path.display()
                );
                return;
            };
            assert_eq!(pix_fmt, "yuv420p", "AV1 stream must be 4:2:0");
        }
        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_av1_444_encodes_and_decodes() {
            let surface = create_surface();
            let mut cfg = negotiate(EncodeQualityMode::VisualLossless444);
            cfg.codec = prismadesk_proto::VideoCodec::Av1;
            assert_eq!(cfg.chroma, prismadesk_proto::ChromaFormat::Yuv444Native);

            let driver_caps = probe_nvenc_driver_caps(surface.backend.d3d11_device().as_raw());
            println!("NVENC driver caps: {driver_caps:?}");
            let (stream, info, resolved) = encode_frames(&surface, cfg, 5);
            println!(
                "AV1-requested 4:4:4 -> {:?}, frame sizes (bytes, keyframe): {info:?}",
                resolved.codec
            );
            assert!(info[0].1, "first frame must be a keyframe");
            assert!(
                info[0].0 > 8_000,
                "keyframe should be substantial, got {} bytes",
                info[0].0
            );

            if driver_caps.map(|c| c.av1_444) == Some(true) {
                assert_eq!(resolved.codec, prismadesk_proto::VideoCodec::Av1);
            } else {
                assert_eq!(
                    resolved.codec,
                    prismadesk_proto::VideoCodec::Hevc,
                    "without driver AV1 4:4:4 support the encoder must fall back to HEVC 4:4:4"
                );
            }

            let (name, demuxer) = match resolved.codec {
                prismadesk_proto::VideoCodec::Av1 => ("nvenc-selftest-444.obu", "obu"),
                _ => ("nvenc-selftest-444.hevc", "hevc"),
            };
            let path = out_path(name);
            std::fs::write(&path, &stream).expect("write bitstream");
            let Some(yuv) = decode_first_frame_yuv444(&path, demuxer) else {
                eprintln!(
                    "ffmpeg unavailable or decode failed; skipped decode check ({})",
                    path.display()
                );
                return;
            };
            assert_decoded_native_444(&surface, &yuv);
        }

        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_hevc_444_encodes_and_decodes() {
            let surface = create_surface();
            let cfg = negotiate(EncodeQualityMode::VisualLossless444);
            assert_eq!(cfg.codec, prismadesk_proto::VideoCodec::Hevc);
            let (stream, info, resolved) = encode_frames(&surface, cfg, 5);
            assert_eq!(resolved.codec, prismadesk_proto::VideoCodec::Hevc);
            println!("HEVC 4:4:4 frame sizes (bytes, keyframe): {info:?}");
            assert_eq!(
                &stream[..4],
                &[0, 0, 0, 1],
                "stream must start with an Annex-B start code"
            );
            assert!(info[0].1, "first frame must be an IDR");
            assert!(
                info[0].0 > 8_000,
                "IDR should be substantial, got {} bytes",
                info[0].0
            );

            let path = out_path("nvenc-selftest-444.hevc");
            std::fs::write(&path, &stream).expect("write bitstream");
            let Some(yuv) = decode_first_frame_yuv444(&path, "hevc") else {
                eprintln!(
                    "ffmpeg unavailable or decode failed; skipped decode check ({})",
                    path.display()
                );
                return;
            };
            assert_decoded_native_444(&surface, &yuv);
        }

        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_lossless_round_trip_is_within_rounding() {
            let surface = create_surface();
            let (stream, info, _) =
                encode_frames(&surface, negotiate(EncodeQualityMode::HardwareLossless), 3);
            println!("lossless frame sizes (bytes, keyframe): {info:?}");
            let path = out_path("nvenc-selftest-lossless.hevc");
            std::fs::write(&path, &stream).expect("write bitstream");
            let Some(yuv) = decode_first_frame_yuv444(&path, "hevc") else {
                eprintln!(
                    "ffmpeg unavailable or decode failed; skipped decode check ({})",
                    path.display()
                );
                return;
            };

            let (psnr709, max709) = psnr(&surface.pixels, &yuv, true);
            let (psnr601, max601) = psnr(&surface.pixels, &yuv, false);
            println!(
                "lossless round-trip: BT.709 = {psnr709:.2} dB (max err {max709}), BT.601 = {psnr601:.2} dB (max err {max601})"
            );
            assert!(
                psnr709 >= 45.0 && max709 <= 4,
                "hardware lossless 4:4:4 must round-trip within 8-bit YUV rounding, got {psnr709:.2} dB / max {max709}"
            );
        }

        /// `VideoEncoderBackend::force_keyframe()` must emit an immediate hardware IDR + SPS/PPS
        /// on the very next frame without tearing down or resetting the NVENC session.
        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_force_keyframe_emits_clean_idr_without_reinit() {
            let surface = create_surface();
            let device = surface.backend.d3d11_device();
            let mut encoder = NvencHardwareEncoder::try_create(
                negotiate(EncodeQualityMode::VisualLossless444),
                device.as_raw(),
            )
            .expect("NVENC session");

            let make_frame = |seq: u64| CapturedFrame {
                surface_id: 0,
                width: WIDTH,
                height: HEIGHT,
                frame_seq: seq,
                capture_timestamp_us: 100_000 * seq,
                dirty_rects: Vec::new(),
                cursor_update: None,
                pixels: CapturedPixelSource::GpuD3d11Texture {
                    raw_texture_ptr: surface.texture.as_raw() as usize,
                    raw_device_ptr: device.as_raw() as usize,
                },
            };

            let f1 = encoder
                .encode_frame(&make_frame(1), false)
                .expect("frame 1");
            assert!(f1[0].is_keyframe);
            assert_eq!(f1[0].capture_pts_us, 100_000);

            let f2 = encoder
                .encode_frame(&make_frame(2), false)
                .expect("frame 2");
            assert!(!f2[0].is_keyframe);

            encoder.force_keyframe();
            let f3 = encoder
                .encode_frame(&make_frame(3), false)
                .expect("frame 3 forced IDR");
            assert!(
                f3[0].is_keyframe,
                "force_keyframe() must trigger NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS"
            );
            assert_eq!(
                f3[0].frame_id, 3,
                "frame_id counter must stay contiguous without session reinit"
            );
            assert!(f3[0].bitstream.len() > 8_000);

            let f4 = encoder
                .encode_frame(&make_frame(4), false)
                .expect("frame 4 predicted");
            assert!(!f4[0].is_keyframe);
        }

        /// Every DXGI output must become its own hardware-encoded track.
        #[test]
        #[ignore = "requires an NVIDIA GPU with NVENC"]
        fn nvenc_hardware_multi_track_encodes_every_output() {
            use crate::audio_wasapi::{AudioCaptureConfig, VirtualSilentAudioCapturer};
            use crate::capture_dxgi_wgc::FrameCaptureBackend;
            use crate::session_runner::{HostConfig, HostSessionEngine};
            use prismadesk_proto::{ControlMessage, SessionViewMode};

            let backend = DxgiWgcCaptureBackend::new(0).expect("D3D11 device");
            let topo = backend.enumerate_displays().expect("topology");
            let outputs = topo.displays.len();
            assert!(outputs >= 1, "at least one DXGI output is required");
            let device_ptr = backend.d3d11_device().as_raw();
            let gpu =
                GpuCapabilityProfile::detect_from_adapter_name(&topo.displays[0].gpu_adapter_name);
            let display_ids: Vec<u32> = topo.displays.iter().map(|d| d.display_id).collect();

            let mut engine = HostSessionEngine::new(
                HostConfig {
                    access_password: Some("multi-track-pw".into()),
                    ..HostConfig::default()
                },
                Box::new(backend),
                Box::new(VirtualSilentAudioCapturer::new(
                    AudioCaptureConfig::default(),
                )),
                gpu,
                Some(device_ptr),
            )
            .expect("engine");

            let actions = engine
                .handle_control_message(ControlMessage::Authenticate {
                    device_id: "multi-track-test".into(),
                    password_proof_sha256: crate::session_runner::compute_password_proof_sha256(
                        "multi-track-pw",
                    ),
                    requested_mode: SessionViewMode::FullDesktop {
                        active_display_ids: display_ids.clone(),
                    },
                })
                .expect("auth");
            let track_cfgs: Vec<prismadesk_proto::VideoTrackConfig> = actions
                .iter()
                .filter_map(|a| match a {
                    crate::session_runner::SessionOutboundAction::Control(
                        ControlMessage::ConfigureVideoTrack(cfg),
                    ) => Some(cfg.clone()),
                    _ => None,
                })
                .collect();
            println!("outputs: {outputs}, track configs: {track_cfgs:?}");
            assert_eq!(track_cfgs.len(), outputs, "one track per active output");
            assert!(
                engine.all_tracks_hardware(),
                "tracks must use the hardware encoder"
            );

            // A static desktop may not produce a frame on every tick; give each track a few seconds.
            let mut streams: std::collections::BTreeMap<u16, Vec<u8>> =
                std::collections::BTreeMap::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
            while std::time::Instant::now() < deadline
                && (streams.len() < outputs || streams.values().any(|s| s.is_empty()))
            {
                let raw = engine.capture_and_encode().expect("tick");
                for track_frame in raw.frames {
                    streams
                        .entry(track_frame.track_id)
                        .or_default()
                        .extend_from_slice(&track_frame.frame.bitstream);
                }
            }
            if streams.is_empty() {
                eprintln!("skipped: the desktop produced no frames during the test window");
                return;
            }
            println!(
                "track bitstreams (bytes): {:?}",
                streams
                    .iter()
                    .map(|(id, s)| (*id, s.len()))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                streams.len(),
                outputs,
                "every output must produce its own track"
            );
        }
    }

    #[test]
    fn multi_display_session_streams_one_track_per_active_display() {
        let capture = Box::new(SyntheticTestCaptureBackend::new_multi(
            &[(1920, 1080), (2560, 1440)],
            "NVIDIA GeForce RTX 5070 Ti",
        ));
        let mut engine = HostSessionEngine::new(
            HostConfig {
                access_password: Some("multi-track-pw".into()),
                dry_run_power: true,
                ..HostConfig::default()
            },
            capture,
            Box::new(VirtualSilentAudioCapturer::new(
                AudioCaptureConfig::default(),
            )),
            GpuCapabilityProfile::rtx_5070_ti(),
            None,
        )
        .expect("multi-display engine");
        assert_eq!(
            engine.track_ids(),
            vec![1],
            "one track before authentication"
        );

        let actions = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "client".into(),
                password_proof_sha256: compute_password_proof_sha256("multi-track-pw"),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0, 1],
                },
            })
            .expect("auth");
        assert!(actions.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));

        let track_cfgs: Vec<prismadesk_proto::VideoTrackConfig> = actions
            .iter()
            .filter_map(|a| match a {
                SessionOutboundAction::Control(ControlMessage::ConfigureVideoTrack(cfg)) => {
                    Some(cfg.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            track_cfgs.len(),
            2,
            "client must learn one track per active display"
        );
        assert_eq!((track_cfgs[0].target_id, track_cfgs[1].target_id), (0, 1));
        assert_eq!((track_cfgs[0].width, track_cfgs[0].height), (1920, 1080));
        assert_eq!((track_cfgs[1].width, track_cfgs[1].height), (2560, 1440));

        let raw = engine.capture_and_encode().expect("tick");
        let mut track_ids: Vec<u16> = raw.frames.iter().map(|f| f.track_id).collect();
        track_ids.sort_unstable();
        track_ids.dedup();
        assert_eq!(
            track_ids,
            vec![1, 2],
            "each display must produce its own track"
        );

        let shards = packetize_media_tick(&raw).expect("phase B");
        assert!(shards.iter().any(|s| s.header.track_id == 1));
        assert!(shards.iter().any(|s| s.header.track_id == 2));
        engine.retransmit_cache().lock().record_all(shards.clone());

        // A NACK for track 2 must only retransmit track 2's shard.
        let target = shards
            .iter()
            .find(|s| s.header.track_id == 2)
            .expect("track 2 shard");
        let nack = engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::SelectiveNack {
                    track_id: 2,
                    frame_id: target.header.frame_id,
                    missing_shards: vec![target.header.shard_index],
                },
            ))
            .expect("nack");
        assert!(!nack.is_empty());
        assert!(nack.iter().all(
            |a| matches!(a, SessionOutboundAction::RetransmitShard(s) if s.header.track_id == 2)
        ));

        // Reference-frame invalidation reaches that track's encoder only.
        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::InvalidateReferenceFrame {
                    track_id: 2,
                    damaged_frame_id: target.header.frame_id,
                    last_good_frame_id: 0,
                },
            ))
            .expect("rfi");
        assert!(
            engine
                .track_encoder(2)
                .expect("track 2")
                .last_invalidation()
                .is_some()
        );
        assert!(
            engine
                .track_encoder(1)
                .expect("track 1")
                .last_invalidation()
                .is_none()
        );

        // Switching to a single display drops the other track and keeps the remaining id.
        engine
            .handle_control_message(ControlMessage::SwitchViewMode(
                SessionViewMode::FullDesktop {
                    active_display_ids: vec![1],
                },
            ))
            .expect("switch");
        assert_eq!(engine.track_ids(), vec![2]);
    }

    #[test]
    fn peer_liveness_ends_a_silent_peer_and_tolerates_transient_errors() {
        use crate::session_runner::PeerLiveness;
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut live = PeerLiveness::new(t0);

        // A live client pings every second, so silence never runs out while events keep arriving.
        for second in 1..=30 {
            let now = t0 + Duration::from_secs(second);
            live.on_inbound(now);
            assert!(live.silence_remaining(now) > Duration::ZERO);
        }

        // A short burst of receive errors (path change) does not end the session.
        let burst = t0 + Duration::from_secs(31);
        assert!(!live.on_recv_error(burst));
        assert!(!live.on_recv_error(burst + Duration::from_secs(2)));
        // One good datagram clears the streak.
        live.on_inbound(burst + Duration::from_secs(2));
        assert!(!live.on_recv_error(burst + Duration::from_secs(3)));

        // Errors with no good datagram in between for the 3 s streak timeout end it.
        assert!(live.on_recv_error(burst + Duration::from_secs(3) + Duration::from_secs(3)));

        // A peer that stops sending entirely is gone once the 15 s silence timeout has passed.
        let silent = PeerLiveness::new(t0);
        assert!(silent.silence_remaining(t0 + Duration::from_secs(14)) > Duration::ZERO);
        assert_eq!(
            silent.silence_remaining(t0 + Duration::from_secs(15)),
            Duration::ZERO
        );
        assert_eq!(
            silent.silence_remaining(t0 + Duration::from_secs(60)),
            Duration::ZERO
        );
    }

    // ========================================================================
    // 6. Pre-Auth Control Gate & Constant-Time Salted Password Proof Verification
    // ========================================================================

    #[test]
    fn unauthenticated_session_rejects_all_privileged_commands_and_enforces_salted_proof() {
        use prismadesk_proto::{AudioCodec, ClipboardFormatKind, ClipboardPayload};

        let cfg = HostConfig {
            access_password: Some("rtx5070ti-vault-pw".into()),
            dry_run_power: true,
            ..HostConfig::default()
        };
        let mut engine =
            HostSessionEngine::new_synthetic_rtx5070ti(cfg, 1280, 720).expect("engine");
        let session_id = 0xCAFE_BABE_1357_2468u64;
        engine.set_session_id(session_id);
        assert!(!engine.is_authenticated());

        // 1. Ping is still answered pre-auth for RTT liveness
        let ping_out = engine
            .handle_control_message(ControlMessage::Ping {
                client_send_us: 12_345,
            })
            .expect("ping allowed pre-auth");
        assert!(matches!(
            ping_out.as_slice(),
            [SessionOutboundAction::Control(ControlMessage::Pong {
                client_send_us: 12_345,
                ..
            })]
        ));

        // 2. Every privileged ControlMessage MUST be blocked before Authenticate succeeds
        let blocked_messages = vec![
            ControlMessage::InputBatch(vec![InputEvent::KeyboardKey {
                scancode: 0x1E,
                vk_code: 0x41,
                pressed: true,
                is_extended: false,
            }]),
            ControlMessage::Power(HostPowerCommand::SendCtrlAltDel),
            ControlMessage::Clipboard(ClipboardPayload::PlainText("pwned".into())),
            ControlMessage::ClipboardRequest {
                format: ClipboardFormatKind::PlainText,
            },
            ControlMessage::VirtualDisplay(VirtualDisplayCommand::CreateMonitor {
                width: 1920,
                height: 1080,
                refresh_hz: 120,
                dpi_scale_percent: 100,
                hdr: false,
                for_seamless_sandbox: false,
            }),
            ControlMessage::SeamlessCommand(SeamlessClientCommand::RequestAppCatalog),
            ControlMessage::SwitchViewMode(SessionViewMode::FullDesktop {
                active_display_ids: vec![0],
            }),
            ControlMessage::AudioConfig {
                enabled: false,
                codec: AudioCodec::PcmI16Lossless,
                sample_rate_hz: 48_000,
                channels: 2,
            },
        ];

        for msg in blocked_messages {
            let out = engine
                .handle_control_message(msg)
                .expect("rejected cleanly without error");
            assert!(
                out.is_empty(),
                "unauthenticated command must emit zero outbound actions"
            );
        }
        assert_eq!(engine.input_injector().injected_count(), 0);
        assert!(engine.power_manager().executed_commands().is_empty());
        assert!(engine.last_clipboard().is_none());
        assert_eq!(engine.virtual_display().topology().displays.len(), 1);
        assert!(engine.is_audio_enabled());

        // 3. Unsalted SHA256(password) proof MUST be rejected when a non-zero session_id is active!
        let unsalted_reply = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "replay-attacker".into(),
                password_proof_sha256: compute_password_proof_sha256("rtx5070ti-vault-pw"),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            })
            .expect("unsalted auth handled");
        assert!(!engine.is_authenticated());
        assert!(unsalted_reply.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                ..
            })
        )));

        // 4. Salted proof from a DIFFERENT session_id MUST also be rejected!
        let wrong_salt_reply = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "replay-attacker".into(),
                password_proof_sha256: compute_salted_password_proof_sha256(
                    "rtx5070ti-vault-pw",
                    session_id ^ 1,
                ),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            })
            .expect("wrong salt auth handled");
        assert!(!engine.is_authenticated());
        assert!(wrong_salt_reply.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult {
                accepted: false,
                ..
            })
        )));

        // 5. Exact session-bound salted proof SHA256(password || session_id_be) succeeds!
        let good_reply = engine
            .handle_control_message(ControlMessage::Authenticate {
                device_id: "trusted-macbook".into(),
                password_proof_sha256: compute_salted_password_proof_sha256(
                    "rtx5070ti-vault-pw",
                    session_id,
                ),
                requested_mode: SessionViewMode::FullDesktop {
                    active_display_ids: vec![0],
                },
            })
            .expect("valid salted auth");
        assert!(engine.is_authenticated());
        assert!(good_reply.iter().any(|a| matches!(
            a,
            SessionOutboundAction::Control(ControlMessage::AuthResult { accepted: true, .. })
        )));
    }

    // ========================================================================
    // 7. Privacy Mode Filter, Failsafe Chord, & Live Win32 WDA_EXCLUDEFROMCAPTURE + DXGI Capture
    // ========================================================================

    #[test]
    fn privacy_mode_ll_input_filter_and_emergency_failsafe_chords() {
        use std::time::{Duration, Instant};

        // Pure filter verification
        assert!(!should_block_host_ll_input(false, 0));
        assert!(!should_block_host_ll_input(false, PRISMA_INJECTED_MAGIC));
        assert!(should_block_host_ll_input(true, 0));
        assert!(should_block_host_ll_input(true, 0x1234_5678));
        assert!(
            !should_block_host_ll_input(true, PRISMA_INJECTED_MAGIC),
            "remote input tagged with PRISMA_INJECTED_MAGIC must pass through WH_KEYBOARD_LL / WH_MOUSE_LL"
        );

        // Emergency chord 1: LCtrl + LAlt + RCtrl held simultaneously
        let now = Instant::now();
        let mut detector = FailsafeChordDetector::new();
        assert!(!detector.on_key_event(FailsafeChordDetector::VK_LCONTROL_CODE, true, now));
        assert!(!detector.on_key_event(FailsafeChordDetector::VK_LMENU_CODE, true, now));
        assert!(detector.on_key_event(FailsafeChordDetector::VK_RCONTROL_CODE, true, now));

        // Emergency chord 2: 4 rapid VK_PAUSE presses within 2 seconds
        assert!(!detector.on_key_event(FailsafeChordDetector::VK_PAUSE_CODE, true, now));
        assert!(!detector.on_key_event(
            FailsafeChordDetector::VK_PAUSE_CODE,
            true,
            now + Duration::from_millis(200)
        ));
        assert!(!detector.on_key_event(
            FailsafeChordDetector::VK_PAUSE_CODE,
            true,
            now + Duration::from_millis(400)
        ));
        assert!(detector.on_key_event(
            FailsafeChordDetector::VK_PAUSE_CODE,
            true,
            now + Duration::from_millis(600)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn live_win32_privacy_curtain_wda_excludefromcapture_allows_live_dxgi_desktop_capture() {
        let _guard = dxgi_test_lock();
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::{COLORREF, HWND};
        use windows::Win32::Graphics::Gdi::{
            CreateSolidBrush, DeleteObject, FillRect, GetDC, HGDIOBJ, InvalidateRect, ReleaseDC,
            UpdateWindow,
        };
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IsWindow, SW_SHOWNOACTIVATE, ShowWindow,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use windows::core::PCWSTR;

        use crate::capture_dxgi_wgc::windows_dxgi::DxgiWgcCaptureBackend;

        // Ensure physical display is awake from idle DPMS sleep before testing live DXGI capture
        // SAFETY: `SetThreadExecutionState` only takes plain flag bits and has no pointer
        // preconditions; call errors are ignored.
        unsafe {
            use windows::Win32::System::Power::{
                ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
            };
            let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        }

        let Ok(mut dxgi) = DxgiWgcCaptureBackend::new(0) else {
            eprintln!("skipped: no interactive DXGI desktop available in this session");
            return;
        };

        // Create a small bright cyan non-excluded beacon window (220x220 at (96, 96)) underneath
        // topmost windows so even on an all-black desktop wallpaper the underlying desktop is
        // provably bright and non-black, and repainting it triggers a fresh DWM/DXGI frame!
        let static_class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: passing `None` returns the module handle of the current executable; no pointers
        // cross the boundary.
        let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
        // SAFETY: `static_class` is a NUL-terminated UTF-16 literal kept alive for the call and
        // all other pointer arguments are `None`; the returned handle is checked by `expect`.
        let beacon_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(static_class.as_ptr()),
                PCWSTR(static_class.as_ptr()),
                WS_POPUP,
                96,
                96,
                220,
                220,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .expect("create bright beacon window")
        };
        // SAFETY: `beacon_hwnd` is the live window created immediately above and errors are
        // deliberately ignored while showing it.
        unsafe {
            let _ = ShowWindow(beacon_hwnd, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(beacon_hwnd);
        }

        // Paint bright cyan (B=255, G=200, R=40) into the beacon window
        // SAFETY: the closure is only called with the live `beacon_hwnd`; GDI handles are checked
        // for validity and released inside the block before it returns.
        let paint_beacon = |hwnd: HWND, color: u32| unsafe {
            let hdc = GetDC(Some(hwnd));
            if !hdc.is_invalid() {
                let brush = CreateSolidBrush(COLORREF(color));
                let rc = windows::Win32::Foundation::RECT {
                    left: 0,
                    top: 0,
                    right: 220,
                    bottom: 220,
                };
                let _ = FillRect(hdc, &rc, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
                let _ = ReleaseDC(Some(hwnd), hdc);
            }
        };
        paint_beacon(beacon_hwnd, 0x00FF_C828);

        // Activate live Win32 Privacy Curtain (`block_physical_input: false` so developer mouse/kb stay untouched!)
        let mut curtain = PrivacyCurtainController::new();
        assert!(!curtain.is_dry_run());
        let status = curtain.apply(PrivacyModeConfig {
            blank_physical_monitors: true,
            block_physical_input: false,
            mute_local_speakers: false,
        });
        assert!(status.active);
        assert!(
            status.curtain_monitors >= 1,
            "expected at least 1 live Win32 privacy curtain HWND"
        );
        assert!(!status.physical_input_blocked);

        let curtains = curtain.active_curtain_hwnds_and_affinity();
        assert_eq!(curtains.len(), status.curtain_monitors as usize);
        for &(raw_hwnd, affinity) in &curtains {
            assert_ne!(raw_hwnd, 0);
            assert!(
                // SAFETY: `IsWindow` accepts any raw window handle value without dereferencing
                // Rust memory.
                unsafe { IsWindow(Some(HWND(raw_hwnd as *mut _))).as_bool() },
                "curtain HWND must be a live Win32 window"
            );
            assert_eq!(
                affinity, WDA_EXCLUDEFROMCAPTURE_VALUE,
                "curtain HWND must report GetWindowDisplayAffinity == 0x11 (WDA_EXCLUDEFROMCAPTURE)"
            );
        }

        // Let DWM settle with the pitch-black topmost curtain covering the screen, drain any pre-curtain
        // queued DXGI frame, then repaint the underlying beacon window to force a fresh post-curtain frame!
        std::thread::sleep(Duration::from_millis(60));
        let _ = dxgi.capture_next_frame(CaptureTarget::DesktopDisplay { display_id: 0 }, 16);

        let mut captured = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut toggle = false;
        while Instant::now() < deadline {
            toggle = !toggle;
            // SAFETY: `msg`, `beacon_hwnd` and the stack out-pointers are valid for every call;
            // the block only pumps messages and repositions/repaints the live beacon window.
            unsafe {
                use windows::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SWP_NOACTIVATE, SWP_NOSIZE,
                    SWP_NOZORDER, SetWindowPos, TranslateMessage,
                };
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = SetWindowPos(
                    beacon_hwnd,
                    None,
                    if toggle { 96 } else { 100 },
                    96,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(Some(beacon_hwnd), None, false);
                let _ = UpdateWindow(beacon_hwnd);
            }
            paint_beacon(beacon_hwnd, if toggle { 0x00FF_D020 } else { 0x00E0_B030 });
            if let Ok(Some(frame)) =
                dxgi.capture_next_frame(CaptureTarget::DesktopDisplay { display_id: 0 }, 50)
            {
                if let Ok(test_bgra) = dxgi.readback_captured_frame_bgra(&frame) {
                    let non_black = test_bgra
                        .chunks_exact(4)
                        .filter(|px| px[0] > 12 || px[1] > 12 || px[2] > 12)
                        .count();
                    if non_black >= 10_000 {
                        captured = Some((frame, test_bgra, non_black));
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let (frame, bgra, non_black_pixels) = captured.expect("DXGI must capture live non-black desktop while WDA_EXCLUDEFROMCAPTURE black curtain covers monitor");
        assert_eq!(
            bgra.len(),
            (frame.width as usize) * (frame.height as usize) * 4
        );
        println!(
            "Privacy Curtain live DXGI capture: {}x{}, curtains={:?}, non_black_pixels={}/{}",
            frame.width,
            frame.height,
            curtains,
            non_black_pixels,
            (frame.width as usize) * (frame.height as usize)
        );

        // Drop PrivacyCurtainController and beacon window BEFORE any potential assertion panic so cleanup is immediate
        let recorded_hwnds: Vec<isize> = curtains.iter().map(|&(h, _)| h).collect();
        drop(curtain);
        // SAFETY: `beacon_hwnd` is the window created earlier in this test and is destroyed
        // exactly once.
        unsafe {
            let _ = DestroyWindow(beacon_hwnd);
        }

        for raw_hwnd in recorded_hwnds {
            assert!(
                // SAFETY: `IsWindow` accepts any raw window handle value without dereferencing
                // Rust memory.
                !unsafe { IsWindow(Some(HWND(raw_hwnd as *mut _))).as_bool() },
                "dropping PrivacyCurtainController must destroy every curtain HWND"
            );
        }

        assert!(
            non_black_pixels >= 10_000,
            "captured desktop under WDA_EXCLUDEFROMCAPTURE curtain must NOT be black (got only {non_black_pixels} non-black pixels)"
        );
    }

    // ========================================================================
    // 8. Real Win32 Monitor Refresh Rate (160Hz-360Hz), DPI, Mode Matching & Microsecond Pacing
    // ========================================================================

    #[test]
    fn high_refresh_microsecond_frame_pacing_and_match_client_displays_fallback() {
        use prismadesk_proto::ClientDisplaySpec;
        use std::time::Duration;

        assert_eq!(compute_frame_period(160), Duration::from_micros(6_250));
        assert_eq!(compute_frame_period(240), Duration::from_micros(4_166));
        assert_eq!(compute_frame_period(360), Duration::from_micros(2_777));

        let initial = DisplayTopology {
            displays: vec![DisplayDescriptor {
                display_id: 0,
                name: r"\\.\DISPLAY1".into(),
                gpu_adapter_name: "NVIDIA GeForce RTX 5070 Ti".into(),
                is_primary: true,
                is_virtual_idd: false,
                is_seamless_sandbox: false,
                desktop_x: 0,
                desktop_y: 0,
                width: 3840,
                height: 2160,
                refresh_hz: 60,
                dpi_scale_percent: 150,
                hdr_enabled: false,
            }],
            privacy_blank_screen: false,
        };
        let mut vd = VirtualDisplayController::new(initial).with_dry_run(true);

        // Simulated IDD driver (`dry_run`): exercises the mode-matching + hot-plug bookkeeping only.
        // Production without the driver refuses to advertise unbacked monitors (see
        // `production_refuses_unbacked_virtual_monitors_without_idd_driver`).
        // One host output, with additional client monitors in different modes.
        let modes = [
            (3840, 2160, 160, 150),
            (1080, 1920, 60, 125),
            (2560, 1440, 120, 100),
        ];
        let specs = modes
            .iter()
            .enumerate()
            .map(
                |(index, &(width, height, refresh_hz, dpi_scale_percent))| ClientDisplaySpec {
                    display_index: index as u32,
                    width,
                    height,
                    refresh_hz,
                    dpi_scale_percent,
                },
            )
            .collect();
        let matched = vd
            .apply_command(VirtualDisplayCommand::MatchClientDisplays {
                specs,
                restore_on_disconnect: true,
            })
            .expect("match each client mode to an existing or virtual output");
        assert_eq!(matched.displays.len(), modes.len());
        for (index, (d, mode)) in matched.displays.iter().zip(modes).enumerate() {
            assert_eq!((d.width, d.height, d.refresh_hz, d.dpi_scale_percent), mode);
            assert_eq!(d.is_virtual_idd, index > 0);
        }
        assert_eq!(vd.mode_restore_guard().saved_device_count(), 1);
        assert!(vd.mode_restore_guard().restore_on_drop());
    }

    #[test]
    fn reconcile_client_displays_dry_run_reports_per_display_and_takes_report_once() {
        use prismadesk_proto::{ClientMonitorSpec, DisplayMappingStatus};

        let initial = DisplayTopology {
            displays: vec![DisplayDescriptor {
                display_id: 0,
                name: r"\\.\DISPLAY1".into(),
                gpu_adapter_name: "dry-run physical adapter".into(),
                is_primary: true,
                is_virtual_idd: false,
                is_seamless_sandbox: false,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr_enabled: false,
            }],
            privacy_blank_screen: false,
        };
        let requested = vec![
            ClientMonitorSpec {
                display_index: 40,
                desktop_x: 0,
                desktop_y: 0,
                width: 1280,
                height: 720,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                is_primary: true,
            },
            ClientMonitorSpec {
                display_index: 7,
                desktop_x: 1280,
                desktop_y: 0,
                width: 2560,
                height: 1440,
                refresh_hz: 120,
                dpi_scale_percent: 150,
                is_primary: false,
            },
        ];
        let mut controller = VirtualDisplayController::new(initial).with_dry_run(true);

        let topology = controller
            .apply_command(VirtualDisplayCommand::ReconcileClientDisplays {
                request_id: 0x1234_5678,
                displays: requested,
                restore_on_disconnect: true,
            })
            .expect("dry-run reconciliation");
        assert_eq!(topology.displays.len(), 2);
        assert_eq!(controller.mode_restore_guard().saved_device_count(), 1);
        assert!(controller.mode_restore_guard().restore_on_drop());

        let report = controller
            .take_display_mapping_report()
            .expect("pending mapping report");
        assert_eq!(report.request_id, 0x1234_5678);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].status, DisplayMappingStatus::Exact);
        assert_eq!(report.entries[1].status, DisplayMappingStatus::Degraded);
        assert_eq!(report.entries[0].display_index, 40);
        assert_eq!(report.entries[1].display_index, 7);
        assert_eq!(expected_active_display_ids(&report), vec![0, 100]);
        assert_eq!(report.entries[0].applied.as_ref().unwrap().display_id, 0);
        assert_eq!(report.entries[1].applied.as_ref().unwrap().display_id, 100);
        assert!(
            report.entries[1]
                .detail
                .contains("OS arrival/layout/capture are not re-enumerated")
        );
        assert!(controller.take_display_mapping_report().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn production_refuses_unbacked_virtual_monitors_without_idd_driver() {
        let initial = DisplayTopology {
            displays: vec![DisplayDescriptor {
                display_id: 0,
                name: r"\\.\DISPLAY1".into(),
                gpu_adapter_name: "NVIDIA GeForce RTX 5070 Ti".into(),
                is_primary: true,
                is_virtual_idd: false,
                is_seamless_sandbox: false,
                desktop_x: 0,
                desktop_y: 0,
                width: 1920,
                height: 1080,
                refresh_hz: 60,
                dpi_scale_percent: 100,
                hdr_enabled: false,
            }],
            privacy_blank_screen: false,
        };
        // `dry_run = false` = production. With no PrismaDesk IDD driver installed the controller
        // must NOT invent logical monitors that could never stream a single pixel.
        let mut vd = VirtualDisplayController::new(initial);
        let err = vd
            .apply_command(VirtualDisplayCommand::CreateMonitor {
                width: 3840,
                height: 2160,
                refresh_hz: 160,
                dpi_scale_percent: 200,
                hdr: false,
                for_seamless_sandbox: false,
            })
            .expect_err("an unacknowledged IDD create command must not return success");
        assert!(matches!(err, VirtualDisplayError::DriverIo(_)));
        assert_eq!(
            vd.topology().displays.len(),
            1,
            "without the IDD driver no virtual monitor may be advertised"
        );
        assert!(vd.topology().displays.iter().all(|d| !d.is_virtual_idd));
    }

    #[cfg(windows)]
    #[test]
    fn live_win32_enum_display_settings_refresh_rate_and_per_monitor_dpi() {
        use crate::capture_dxgi_wgc::windows_dxgi::{
            DxgiWgcCaptureBackend, query_win32_display_mode_and_dpi,
        };
        use crate::virtual_display::win32_modes::{
            enumerate_attached_display_devices, list_supported_modes,
        };

        let attached = enumerate_attached_display_devices();
        println!("attached Win32 display devices: {attached:?}");
        if attached.is_empty() {
            eprintln!("skipped: headless session without attached display devices");
            return;
        }

        let primary_name = &attached[0];
        let (w, h, hz, dpi_pct) = query_win32_display_mode_and_dpi(primary_name, None, None)
            .expect("query primary mode & DPI");
        let modes = list_supported_modes(primary_name);
        println!(
            "primary {primary_name}: {w}x{h} @ {hz}Hz, DPI={dpi_pct}%, advertised 32bpp modes={}",
            modes.len()
        );
        assert!(w >= 640 && h >= 480);
        assert!((24..=1000).contains(&hz));
        assert!((100..=500).contains(&dpi_pct));
        assert!(!modes.is_empty());

        if let Ok(dxgi) = DxgiWgcCaptureBackend::new(0) {
            let topo = dxgi.enumerate_displays().expect("enumerate_displays");
            assert!(!topo.displays.is_empty());
            let d0 = &topo.displays[0];
            println!("DXGI enumerated display 0: {d0:?}");
            assert!(d0.refresh_hz >= 24);
            assert!((100..=500).contains(&d0.dpi_scale_percent));
        }
    }

    // ========================================================================
    // 9. Win32 OS Clipboard Sync (PlainText, HTML, PNG/CF_DIB & Echo-Suppression)
    // ========================================================================

    #[test]
    fn pure_rust_png_cf_dib_and_cf_html_codecs_roundtrip_bit_exact() {
        // 1. CF_HTML envelope round-trip
        let html = "<div class=\"prisma\"><b>4:4:4 Lossless</b> &amp; 160Hz</div>";
        let wrapped = wrap_cf_html_fragment(html);
        assert!(String::from_utf8_lossy(&wrapped).contains("StartFragment:"));
        assert_eq!(unwrap_cf_html_fragment(&wrapped), html);

        // 2. RGBA -> PNG -> RGBA -> CF_DIB -> RGBA pixel-exact round-trip
        let width = 16u32;
        let height = 12u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.push((x * 15) as u8);
                rgba.push((y * 20) as u8);
                rgba.push(((x + y) * 9) as u8);
                rgba.push(255);
            }
        }
        let png = encode_rgba_to_png(width, height, &rgba).expect("encode PNG");
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);

        let (dw, dh, decoded_rgba) = decode_png_to_rgba(&png).expect("decode PNG");
        assert_eq!((dw, dh), (width, height));
        assert_eq!(decoded_rgba, rgba);

        let dib = rgba_to_cf_dib(width, height, &rgba).expect("encode CF_DIB");
        let (bw, bh, from_dib_rgba) = cf_dib_to_rgba(&dib).expect("decode CF_DIB");
        assert_eq!((bw, bh), (width, height));
        assert_eq!(from_dib_rgba, rgba);
    }

    #[cfg(windows)]
    #[test]
    fn live_win32_clipboard_roundtrip_text_html_png_and_echo_suppression() {
        use prismadesk_proto::{ClipboardFormatKind, ClipboardPayload};

        let mut mgr = WinClipboardManager::new();
        assert!(!mgr.is_dry_run());

        // Snapshot existing plain-text clipboard (if any) so we restore the user's clipboard cleanly
        let saved_text = mgr
            .read_format(ClipboardFormatKind::PlainText)
            .ok()
            .flatten();

        // 1. PlainText round-trip + echo suppression
        let sample_text = ClipboardPayload::PlainText(
            "PrismaDesk Win32 Clipboard Test 你好\r\nLine2\nLine3".into(),
        );
        mgr.write_payload(&sample_text)
            .expect("write PlainText to Win32 clipboard");
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::PlainText)
                .expect("read PlainText"),
            Some(sample_text)
        );
        assert!(
            mgr.poll_change().is_none(),
            "remote->local clipboard write must NEVER trigger an echo-back poll_change event"
        );

        // 2. HTML Format round-trip + echo suppression
        let sample_html = ClipboardPayload::Html("<span>PrismaDesk <b>HTML</b> Sync</span>".into());
        mgr.write_payload(&sample_html)
            .expect("write HTML to Win32 clipboard");
        assert_eq!(
            mgr.read_format(ClipboardFormatKind::Html)
                .expect("read HTML"),
            Some(sample_html)
        );
        assert!(mgr.poll_change().is_none());

        // 3. PNG + synthesized CF_DIB image round-trip + echo suppression
        let mut rgba = Vec::with_capacity(8 * 8 * 4);
        for i in 0..64u8 {
            rgba.extend_from_slice(&[i * 3, 255 - i * 2, i * 4, 255]);
        }
        let png = encode_rgba_to_png(8, 8, &rgba).expect("encode 8x8 PNG");
        mgr.write_payload(&ClipboardPayload::ImagePng(png))
            .expect("write PNG + CF_DIB to Win32 clipboard");
        let Some(ClipboardPayload::ImagePng(read_png)) = mgr
            .read_format(ClipboardFormatKind::ImagePng)
            .expect("read PNG")
        else {
            panic!("expected ImagePng payload back from Win32 clipboard");
        };
        let (w, h, read_rgba) = decode_png_to_rgba(&read_png).expect("decode readback PNG");
        assert_eq!((w, h), (8, 8));
        assert_eq!(read_rgba, rgba);
        assert!(mgr.poll_change().is_none());

        // 4. Simulate an external local application writing new text to the OS clipboard -> poll_change MUST detect it!
        let mut external_app = WinClipboardManager::new();
        let local_copy = ClipboardPayload::PlainText("Local Host User Copied This".into());
        external_app
            .write_payload(&local_copy)
            .expect("external write");
        let detected = mgr
            .poll_change()
            .expect("mgr must detect genuine external OS clipboard change");
        assert_eq!(detected.payload, local_copy);
        assert!(detected.formats.contains(&ClipboardFormatKind::PlainText));

        // Restore user's previous clipboard if one existed
        if let Some(prev) = saved_text {
            let _ = mgr.write_payload(&prev);
        }
    }

    // ========================================================================
    // 10. Atomic Input Batching, HeldInputTracker Zero-Stuck-Key Safety & PRISMA_INJECTED_MAGIC
    // ========================================================================

    #[test]
    fn input_injector_tracks_held_keys_buttons_releases_all_and_stamps_prisma_magic() {
        let mut inj = Win32InputInjector::new().with_dry_run(true);

        // Coalesced chord: LCtrl + LShift + 'S' + Left & Right mouse buttons down
        let count = inj
            .inject_batch(&[
                InputEvent::KeyboardKey {
                    scancode: 0x1D,
                    vk_code: 0xA2,
                    pressed: true,
                    is_extended: false,
                },
                InputEvent::KeyboardKey {
                    scancode: 0x2A,
                    vk_code: 0xA0,
                    pressed: true,
                    is_extended: false,
                },
                InputEvent::KeyboardKey {
                    scancode: 0x1F,
                    vk_code: 0x53,
                    pressed: true,
                    is_extended: false,
                },
                InputEvent::MouseButton {
                    surface_id: 0,
                    button: MouseButton::Left,
                    pressed: true,
                },
                InputEvent::MouseButton {
                    surface_id: 0,
                    button: MouseButton::Right,
                    pressed: true,
                },
            ])
            .expect("inject chord batch");
        assert_eq!(count, 5);
        assert_eq!(
            inj.atomic_send_calls(),
            1,
            "entire 5-event chord must coalesce into 1 atomic batch"
        );
        assert_eq!(inj.held_keys().len(), 3);
        assert_eq!(
            inj.held_buttons(),
            vec![MouseButton::Left, MouseButton::Right]
        );

        // Release 'S' normally
        inj.inject_event(&InputEvent::KeyboardKey {
            scancode: 0x1F,
            vk_code: 0x53,
            pressed: false,
            is_extended: false,
        })
        .expect("release S");
        assert_eq!(inj.held_keys().len(), 2);

        // InputEvent::ReleaseAllKeys must clear and synthesize releases for remaining 2 keys + 2 buttons
        inj.inject_event(&InputEvent::ReleaseAllKeys)
            .expect("ReleaseAllKeys");
        assert!(inj.held_keys().is_empty());
        assert!(inj.held_buttons().is_empty());
        assert!(inj.last_events().iter().any(|e| matches!(
            e,
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
                ..
            }
        )));
        assert!(inj.last_events().iter().any(|e| matches!(
            e,
            InputEvent::KeyboardKey {
                scancode: 0x1D,
                pressed: false,
                ..
            }
        )));

        // Direct `release_all_held()` API check
        inj.inject_event(&InputEvent::KeyboardKey {
            scancode: 0x38,
            vk_code: 0xA4,
            pressed: true,
            is_extended: false,
        })
        .unwrap();
        assert_eq!(inj.release_all_held().unwrap(), 1);
        assert!(inj.held_keys().is_empty());

        // Verify Win32 INPUT structs stamp dwExtraInfo == PRISMA_INJECTED_MAGIC on every event kind
        #[cfg(windows)]
        {
            let mut mapper = SurfaceCoordinateMapper::default();
            mapper.update_from_topology(&DisplayTopology {
                displays: vec![DisplayDescriptor {
                    display_id: 0,
                    name: r"\\.\DISPLAY1".into(),
                    gpu_adapter_name: "input test adapter".into(),
                    is_primary: true,
                    is_virtual_idd: false,
                    is_seamless_sandbox: false,
                    desktop_x: 0,
                    desktop_y: 0,
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    dpi_scale_percent: 100,
                    hdr_enabled: false,
                }],
                privacy_blank_screen: false,
            });
            let extras = crate::input_power::windows_input::inspect_batch_extra_infos(
                &mapper,
                &[
                    InputEvent::MouseMoveAbsolute {
                        surface_id: 0,
                        norm_x: 0.25,
                        norm_y: 0.75,
                    },
                    InputEvent::MouseButton {
                        surface_id: 0,
                        button: MouseButton::Left,
                        pressed: true,
                    },
                    InputEvent::MouseWheel {
                        surface_id: 0,
                        delta_x: 0.0,
                        delta_y: 1.0,
                        is_pixel_precise: false,
                    },
                    InputEvent::KeyboardKey {
                        scancode: 0x1E,
                        vk_code: 0x41,
                        pressed: true,
                        is_extended: false,
                    },
                    InputEvent::UnicodeText { text: "A".into() },
                ],
            );
            assert_eq!(extras.len(), 6); // 1 move + 1 click + 1 wheel + 1 key + 2 unicode down/up
            assert!(
                extras.iter().all(|&tag| tag == PRISMA_INJECTED_MAGIC),
                "every Win32 INPUT must carry PRISMA_INJECTED_MAGIC, got {extras:x?}"
            );
        }
    }

    // ========================================================================
    // 11. Multi-Packet 48kHz Audio Resampling (44.1kHz / 96kHz -> 48kHz), Pacing & Monotonic PTS
    // ========================================================================

    #[test]
    fn wasapi_resampler_44k1_and_96k_to_48k_stereo_pacing_and_shared_pts() {
        use std::time::Duration;

        // 1. Parse WAVEFORMATEXTENSIBLE float (0x03) vs PCM (0x01)
        let mut wf_ext = [0u8; 40];
        wf_ext[0..2].copy_from_slice(&0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
        wf_ext[2..4].copy_from_slice(&6u16.to_le_bytes()); // 6 channels (5.1)
        wf_ext[4..8].copy_from_slice(&96_000u32.to_le_bytes()); // 96 kHz
        wf_ext[12..14].copy_from_slice(&24u16.to_le_bytes()); // blockAlign = 6 * 4
        wf_ext[14..16].copy_from_slice(&32u16.to_le_bytes()); // 32-bit
        wf_ext[16..18].copy_from_slice(&22u16.to_le_bytes()); // cbSize = 22
        wf_ext[24..28].copy_from_slice(&3u32.to_le_bytes()); // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        let parsed = parse_waveformat_bytes(&wf_ext).expect("parse WAVEFORMATEXTENSIBLE");
        assert_eq!(parsed.sample_rate_hz, 96_000);
        assert_eq!(parsed.channels, 6);
        assert_eq!(parsed.sample_format, EndpointSampleFormat::Float32);

        // 2. Resample 44,100 Hz stereo Float32 -> 48,000 Hz stereo i16 (5ms = 240 frames = 960 bytes)
        let mut resampler_44k =
            AudioResampler48kStereo::new(44_100, 2, EndpointSampleFormat::Float32, 5_000);
        let in_frames_44k = 4_410usize; // 100 ms @ 44.1 kHz
        let mut stereo_44k = Vec::with_capacity(in_frames_44k * 2);
        for i in 0..in_frames_44k {
            let s = ((i as f32) * 2.0 * std::f32::consts::PI * 440.0 / 44_100.0).sin() * 0.5;
            stereo_44k.push(s);
            stereo_44k.push(-s);
        }
        resampler_44k.push_interleaved_stereo_f32(&stereo_44k, 100_000);

        let mut packets_44k = Vec::new();
        while let Some((payload, pts)) = resampler_44k.pop_packet_bytes() {
            assert_eq!(
                payload.len(),
                960,
                "5ms @ 48kHz stereo i16 must be 960 bytes"
            );
            packets_44k.push((payload, pts));
        }
        assert!(
            (19..=20).contains(&packets_44k.len()),
            "100ms of 44.1kHz input must yield 19-20 complete 5ms 48kHz packets, got {}",
            packets_44k.len()
        );
        for win in packets_44k.windows(2) {
            assert_eq!(
                win[1].1,
                win[0].1 + 5_000,
                "consecutive sliced 5ms packets must carry strictly monotonic +5000us capture_pts_us"
            );
        }
        // Confirm resampled sine wave carries real signal amplitude
        let peak = packets_44k[0]
            .0
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]).unsigned_abs())
            .max()
            .unwrap_or(0);
        assert!(
            peak > 14_000,
            "resampled 0.5-amplitude sine peak should be ~16383, got {peak}"
        );

        // 3. Resample & downmix 96,000 Hz 5.1 surround (6ch) Float32 -> 48,000 Hz stereo i16
        let mut resampler_96k =
            AudioResampler48kStereo::new(96_000, 6, EndpointSampleFormat::Float32, 5_000);
        let in_frames_96k = 960usize; // 10 ms @ 96 kHz -> exactly 2 packets of 5 ms @ 48 kHz
        let mut surround_bytes = Vec::with_capacity(in_frames_96k * 6 * 4);
        for i in 0..in_frames_96k {
            let s = ((i as f32) * 0.1).sin() * 0.4;
            for ch_val in [s, s, 0.2f32, 0.0f32, 0.1f32, 0.1f32] {
                surround_bytes.extend_from_slice(&ch_val.to_le_bytes());
            }
        }
        // Push an extra frame so linear interpolation across the 960th sample boundary completes the 2nd 5ms block
        for _ in 0..6 {
            surround_bytes.extend_from_slice(&0.0f32.to_le_bytes());
        }
        resampler_96k.push_endpoint_frames(Some(&surround_bytes), in_frames_96k + 1, 500_000);
        let p1 = resampler_96k
            .pop_packet_bytes()
            .expect("packet 1 from 96kHz 5.1");
        let p2 = resampler_96k
            .pop_packet_bytes()
            .expect("packet 2 from 96kHz 5.1");
        assert_eq!(p1.0.len(), 960);
        assert_eq!(p2.0.len(), 960);
        assert!(p2.1 > p1.1);

        // 4. VirtualSilentAudioCapturer real-time pacing + shared video/audio capture_pts_us + RequestKeyframe
        let mut silent = VirtualSilentAudioCapturer::new(AudioCaptureConfig::default());
        let first = silent
            .read_next_packet()
            .unwrap()
            .expect("initial packet immediate");
        assert!(first.capture_pts_us >= 1);
        assert!(
            silent.read_next_packet().unwrap().is_none(),
            "immediate back-to-back 160Hz poll must return None until frame_duration_us elapses"
        );
        std::thread::sleep(Duration::from_millis(7));
        let second = silent
            .read_next_packet()
            .unwrap()
            .expect("packet after 5ms frame duration");
        assert!(second.capture_pts_us > first.capture_pts_us);

        // 5. Verify VideoShardHeader.capture_pts_us, MediaSyncClock, and non-reinitializing RequestKeyframe
        let mut engine =
            HostSessionEngine::new_synthetic_rtx5070ti(HostConfig::default(), 640, 360)
                .expect("engine");
        let tick1 = engine.produce_media_tick().expect("tick 1");
        assert!(tick1.video_shards[0].header.capture_pts_us >= 1);
        assert!(tick1.video_shards[0].header.is_keyframe());

        let tick2 = engine.produce_media_tick().expect("tick 2");
        assert!(!tick2.video_shards[0].header.is_keyframe());
        assert!(
            tick2.video_shards[0].header.capture_pts_us
                >= tick1.video_shards[0].header.capture_pts_us
        );

        engine
            .handle_control_message(ControlMessage::VideoFeedback(
                VideoFeedback::RequestKeyframe { track_id: 1 },
            ))
            .expect("force keyframe");
        let tick3 = engine.produce_media_tick().expect("tick 3 forced IDR");
        assert!(
            tick3.video_shards[0].header.is_keyframe(),
            "RequestKeyframe must force an immediate IDR on the next encoded frame without resetting frame_id"
        );
        assert_eq!(tick3.video_shards[0].header.frame_id, 3);

        let sync_msg = engine.build_media_sync_clock().expect("MediaSyncClock");
        assert!(matches!(
            sync_msg,
            ControlMessage::MediaSyncClock {
                host_monotonic_us,
                track_id: 1,
                video_frame_id: 3,
                ..
            } if host_monotonic_us >= tick3.video_shards[0].header.capture_pts_us
        ));
    }

    #[cfg(windows)]
    #[test]
    fn live_windows_wasapi_capturer_drain_and_process_isolated_activation() {
        use prismadesk_proto::AudioCaptureScope;

        let mut capturer = crate::audio_wasapi::windows_wasapi::WasapiAudioCapturer::new(
            AudioCaptureConfig::default(),
        );
        let drained = capturer
            .drain_packets()
            .expect("drain_packets must succeed");
        for pkt in &drained {
            assert_eq!(pkt.sample_rate_hz, 48_000);
            assert_eq!(pkt.channels, 2);
            assert!(pkt.capture_pts_us >= 1);
        }

        // Exercise real Windows 10/11 ProcessIsolated loopback activation on our own PID
        capturer
            .reconfigure_scope(AudioCaptureScope::ProcessIsolated {
                root_pid: std::process::id(),
            })
            .expect("ProcessIsolated reconfigure must succeed or fall back cleanly");
        assert_eq!(
            capturer.current_scope(),
            AudioCaptureScope::ProcessIsolated {
                root_pid: std::process::id()
            }
        );
        println!(
            "live Windows ProcessIsolated active = {}",
            capturer.is_process_isolated_active()
        );
    }
}
