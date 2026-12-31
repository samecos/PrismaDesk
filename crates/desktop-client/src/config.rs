//! Persistent client settings: device identity, asymmetric role mode, access password,
//! signaling server, media targets and peers.
//!
//! `AppConfig` is stored as pretty-printed JSON in `client.json` under the per-user config
//! directory resolved by `config_path`: the `APPDATA` folder's `PrismaDesk` subfolder on
//! Windows, `~/Library/Application Support/PrismaDesk` on macOS, and
//! `$XDG_CONFIG_HOME/prismadesk` (or `~/.config/prismadesk`) elsewhere.
//! `load_or_create_at` is the main entry point: it loads an existing file, decrypts Windows
//! DPAPI tokens, repairs blanks and clamps out-of-range media limits, backs up unparsable or
//! undecryptable files instead of overwriting them, and creates a default file on first run.
//! `save` writes the current settings back.
//!
//! Unknown JSON fields are ignored by serde, and because the struct is tagged with
//! `#[serde(default)]` any missing field falls back to the value produced by
//! `AppConfig::default`. The file holds secrets — the access password, the X25519
//! `identity_secret` and the `cluster_key` — so its contents must never be logged, committed
//! or copied into command history. The default role is `RoleMode::ControllerOnly`: even if the
//! file says `allow_incoming = true`, loading forces it back to `false` for that role.
//!
//! # Secret protection on disk
//!
//! On Windows, [`save`] encrypts the non-empty sensitive fields ([`AppConfig::password`],
//! [`AppConfig::identity_secret`] and [`ServerSettings::cluster_key`]) with the Windows Data
//! Protection API (DPAPI, `CryptProtectData` / `CryptUnprotectData`) and stores each as a
//! `dpapi:v1:<hex ciphertext>` token. The in-memory [`AppConfig`] stays plaintext; [`save`]
//! encrypts a copy, and [`load_or_create_at`] decrypts tokens back to plaintext after parsing.
//! Non-sensitive fields (`device_id`, server endpoints, `manual_peers` including
//! `pinned_host_pubkey`) remain plaintext JSON, and empty secret fields stay empty strings
//! (never a meaningless token).
//!
//! DPAPI is called with `CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN` (machine
//! scope, no prompt) and the description `"PrismaDesk client secret"`. Machine scope is
//! required because `PrismaDeskService` / `--console-host` may run as LocalSystem and must
//! decrypt the same `client.json` that an interactive user saved; `CurrentUser` scope would
//! make the service unable to decrypt it. The trade-off is that any other user or an
//! administrator on the same machine can also decrypt these values: machine-scoped DPAPI only
//! protects against the file being copied to another machine or accidentally committed to a
//! repository, and is not equivalent to a hardware-backed key store.
//!
//! Legacy plaintext files keep loading unchanged (any value without the `dpapi:v1:` prefix is
//! treated as plaintext) and are upgraded to tokens on the next [`save`]. A token that is
//! malformed or cannot be decrypted (for example because the file was copied from another
//! machine or corrupted) is treated like an unparsable config: the original is moved to
//! `client.corrupt-<unix-seconds>.json` and a fresh default config is created, without logging
//! the secret or ciphertext. Non-Windows targets have no DPAPI and keep the existing plaintext
//! JSON format in both directions; a `dpapi:v1:` value is not interpreted there.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::display_profile::{DisplayProfile, MonitorMode};

use prismadesk_net::DeviceIdentity;
use prismadesk_proto::{
    ClipboardPolicy, DEFAULT_RELAY_UDP_PORT, DEFAULT_STUN_PRIMARY_PORT,
    DEFAULT_STUN_SECONDARY_PORT, RelayNodeConfig, ServerClusterConfig,
};
use serde::{Deserialize, Serialize};

/// Default UDP port of the host side's direct-LAN listener.
///
/// Used as the initial value of [`AppConfig::direct_port`]; multiple controlled instances on
/// one machine need distinct values (for example through the `--direct-port` command-line flag).
pub const DEFAULT_DIRECT_PORT: u16 = 21121;

/// Minimum supported target refresh rate (Hz).
///
/// [`load_or_create_at`] clamps `AppConfig::max_fps` to at least this value.
pub const MIN_SUPPORTED_FPS: u16 = 15;
/// Maximum supported target refresh rate (Hz) — supports 160Hz, 240Hz, and 360Hz displays.
///
/// [`load_or_create_at`] clamps `AppConfig::max_fps` to this upper bound.
pub const MAX_SUPPORTED_FPS: u16 = 360;
/// Minimum supported video bitrate per track (kbps).
///
/// [`load_or_create_at`] clamps `AppConfig::max_bitrate_kbps` to at least this value.
pub const MIN_SUPPORTED_BITRATE_KBPS: u32 = 2_000;
/// Maximum configurable video bitrate per track (kbps).
///
/// [`load_or_create_at`] clamps `AppConfig::max_bitrate_kbps` to this upper bound.
pub const MAX_SUPPORTED_BITRATE_KBPS: u32 = 500_000;

/// Asymmetric operating role of this PrismaDesk instance ("Matrix" operator security model).
///
/// Serialized as `snake_case` in `client.json`. [`RoleMode::ControllerOnly`] is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoleMode {
    /// Strict asymmetric operator mode ("Matrix" model: you control them, they CANNOT control you).
    ///
    /// Zero inbound UDP listeners, zero signaling host registrations, and zero LAN beacon
    /// broadcasts; the instance still passively listens for discovery packets. Loading a config
    /// with this role forces `allow_incoming` to `false`.
    #[default]
    ControllerOnly,
    /// Explicitly opted-in host/peer mode for machines intended to be remotely controlled.
    ///
    /// Enables inbound hosting only when `allow_incoming` is also `true`; see
    /// [`AppConfig::is_hosting_enabled`].
    HostOrPeer,
}

/// Self-hosted signaling / STUN / relay endpoints. Empty `signaling` means "no server".
///
/// The struct is tagged `#[serde(default)]`: missing fields deserialize as empty strings from
/// the [`Default`] implementation below, and unknown fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerSettings {
    /// `host:port` of the `prismadesk-serverd` signaling endpoint; empty disables the cluster.
    pub signaling: String,
    /// Explicit STUN endpoint; empty derives `<signaling host>:21117` in [`Self::normalized`].
    pub stun_primary: String,
    /// Explicit secondary STUN endpoint; empty derives `<signaling host>:21118`.
    pub stun_secondary: String,
    /// Explicit UDP relay endpoint; empty derives `<signaling host>:21119`.
    pub relay_udp: String,
    /// Shared cluster access key; empty means no key is sent in the cluster config.
    ///
    /// On Windows a non-empty value is persisted as a machine-scoped DPAPI token
    /// (`dpapi:v1:<hex>`) and decrypted on load; empty stays empty. Legacy plaintext values
    /// still load, and non-Windows targets keep plaintext.
    pub cluster_key: String,
}

impl Default for ServerSettings {
    /// Returns settings with every endpoint and the cluster key empty.
    fn default() -> Self {
        Self {
            signaling: String::new(),
            stun_primary: String::new(),
            stun_secondary: String::new(),
            relay_udp: String::new(),
            cluster_key: String::new(),
        }
    }
}

impl ServerSettings {
    /// Fills STUN / relay endpoints from the signaling host when they are not set explicitly.
    ///
    /// Returns `None` when `signaling` is empty after trimming leading and trailing
    /// whitespace. Otherwise the signaling string is trimmed and the host part (everything before
    /// the last `:`, or the whole string when there is no `:`) is combined with the default
    /// STUN and relay ports for every blank endpoint. `cluster_key` is copied verbatim, without
    /// trimming.
    pub fn normalized(&self) -> Option<Self> {
        let signaling = self.signaling.trim();
        if signaling.is_empty() {
            return None;
        }
        let host = signaling.rsplit_once(':').map_or(signaling, |(h, _)| h);
        let fill = |explicit: &str, port: u16| {
            let explicit = explicit.trim();
            if explicit.is_empty() {
                format!("{host}:{port}")
            } else {
                explicit.to_string()
            }
        };
        Some(Self {
            signaling: signaling.to_string(),
            stun_primary: fill(&self.stun_primary, DEFAULT_STUN_PRIMARY_PORT),
            stun_secondary: fill(&self.stun_secondary, DEFAULT_STUN_SECONDARY_PORT),
            relay_udp: fill(&self.relay_udp, DEFAULT_RELAY_UDP_PORT),
            cluster_key: self.cluster_key.clone(),
        })
    }

    /// Builds the cluster configuration passed to networking code, or `None` when no signaling
    /// server is configured.
    ///
    /// Uses [`Self::normalized`], so blank STUN and relay fields are derived from the signaling
    /// host. A single UDP relay node named `self-hosted` is emitted with
    /// `tls443_endpoint: None`; because normalization always fills `relay_udp` when signaling
    /// is present, the relay list has exactly one entry whenever this returns `Some`.
    /// `cluster_access_key` is `Some` of the trimmed key when it is non-empty and `None`
    /// otherwise.
    pub fn to_cluster(&self) -> Option<ServerClusterConfig> {
        let s = self.normalized()?;
        let key = s.cluster_key.trim();
        Some(ServerClusterConfig {
            signaling_endpoint: s.signaling,
            stun_primary: s.stun_primary,
            stun_secondary: s.stun_secondary,
            relay_nodes: if s.relay_udp.is_empty() {
                Vec::new()
            } else {
                vec![RelayNodeConfig {
                    region_name: "self-hosted".into(),
                    udp_endpoint: s.relay_udp,
                    tls443_endpoint: None,
                }]
            },
            cluster_access_key: (!key.is_empty()).then(|| key.to_string()),
        })
    }
}

/// 手动保存的远端设备（支持跨网信令设备号与固定 IP:端口直连）。
///
/// Entries are stored in [`AppConfig::manual_peers`] and saved to `client.json`. Older files
/// that omit `pinned_host_pubkey` or `direct_addr` still load because both default to empty
/// strings. After the first successful cluster connection the desktop client records the host's
/// negotiated X25519 public key here as 64 hex characters; later connections reject a
/// mismatched signaling-supplied key with `HostKeyMismatch` before any handshake or
/// authentication traffic until the operator explicitly resets the pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualPeer {
    /// Host-side device id the peer registered with its signaling server.
    pub device_id: String,
    /// Display name shown to the operator for this peer.
    pub name: String,
    /// `host:port` of the signaling server the peer is registered with; empty = my own server.
    pub signaling: String,
    /// Optional direct-LAN `IP:PORT` endpoint (or bare IP defaulting to `DEFAULT_DIRECT_PORT`).
    #[serde(default)]
    pub direct_addr: String,
    /// TOFU-pinned 32-byte X25519 host public key as 64 hex characters; empty = not pinned yet.
    #[serde(default)]
    pub pinned_host_pubkey: String,
}

impl ManualPeer {
    /// Parses [`Self::pinned_host_pubkey`] into raw X25519 key bytes.
    ///
    /// An empty (or whitespace-only) value means no pin has been recorded yet and yields
    /// `Ok(None)`, so the first connection trusts and records the negotiated host key. A
    /// non-empty value must be exactly 64 hex characters; otherwise an actionable error is
    /// returned without echoing the stored value.
    pub fn pinned_host_pubkey_bytes(&self) -> Result<Option<[u8; 32]>, String> {
        let raw = self.pinned_host_pubkey.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        hex_decode(raw).map(Some).ok_or_else(|| {
            "主机公钥指纹格式无效（需为 64 位十六进制 X25519 公钥），请在设备页重置钉扎后重试"
                .to_string()
        })
    }

    /// Stores `key` as the TOFU pin in lowercase 64-character hex.
    pub fn set_pinned_host_pubkey(&mut self, key: [u8; 32]) {
        self.pinned_host_pubkey = hex_encode(&key);
    }

    /// Returns `true` when any pin string is stored; validate it with
    /// [`Self::pinned_host_pubkey_bytes`].
    pub fn has_pinned_host_pubkey(&self) -> bool {
        !self.pinned_host_pubkey.trim().is_empty()
    }
}

/// 多屏远程投送时的窗口呈现方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProjectionDisplayMode {
    /// 每块物理屏独立进入原生全屏空间（对标微软 Windows App macOS 体验，支持手势切回桌面）。
    #[default]
    NativeFullscreenSpaces,
    /// 无边框铺满各物理屏（零标题栏、零动画秒切，兼容关闭「显示器具有单独的空间」）。
    BorderlessSpan,
    /// 标准独立窗口（保留标题栏，按各物理屏工作区排布）。
    WindowedMultiScreen,
}

impl ProjectionDisplayMode {
    /// 返回全部可选投送模式，按推荐顺序排列。
    pub const ALL: [Self; 3] = [
        Self::NativeFullscreenSpaces,
        Self::BorderlessSpan,
        Self::WindowedMultiScreen,
    ];

    /// 返回适合下拉框展示的简洁中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::NativeFullscreenSpaces => "原生多屏全屏空间（推荐）",
            Self::BorderlessSpan => "无边框铺满各物理屏",
            Self::WindowedMultiScreen => "标准独立窗口",
        }
    }

    /// 返回悬停提示用的中文说明。
    pub fn description(self) -> &'static str {
        match self {
            Self::NativeFullscreenSpaces => {
                "主窗口承接主屏、其余物理屏各开独立视口，错峰进入原生全屏空间（自动隐藏菜单栏与 Dock，支持手势切回桌面）。"
            }
            Self::BorderlessSpan => {
                "零标题栏、无阴影、零动画瞬时铺满各物理屏逻辑边界；兼容在 macOS 关闭「显示器具有单独的空间」而不黑副屏。"
            }
            Self::WindowedMultiScreen => {
                "保留系统标题栏，按各物理屏工作区自动排布，便于与本机应用并排使用。"
            }
        }
    }
}

/// 连接建立后的默认会话视图呈现方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLaunchMode {
    /// 在当前窗口内进入纯净远程会话视图（仅顶部连接栏，零多余工具栏）。
    #[default]
    WindowedImmersive,
    /// 连接建立后自动进入单窗口真·全屏沉浸模式。
    AutoFullscreen,
    /// 连接建立后自动开启多屏纯净投送（单显示器环境下自动回退为真·全屏）。
    AutoMultiScreenProjection,
}

impl SessionLaunchMode {
    /// 返回全部可选启动呈现模式，按推荐顺序排列。
    pub const ALL: [Self; 3] = [
        Self::WindowedImmersive,
        Self::AutoFullscreen,
        Self::AutoMultiScreenProjection,
    ];

    /// 返回适合下拉框展示的简洁中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::WindowedImmersive => "窗口内纯净视图（默认）",
            Self::AutoFullscreen => "连接后自动全屏",
            Self::AutoMultiScreenProjection => "连接后自动开启多屏投送",
        }
    }

    /// 返回悬停提示用的中文说明。
    pub fn description(self) -> &'static str {
        match self {
            Self::WindowedImmersive => {
                "建连后在当前窗口内直接展示纯净远程桌面，顶部提供可固定或自动隐藏的连接栏。"
            }
            Self::AutoFullscreen => {
                "建连后自动进入单窗口真·全屏沉浸模式，鼠标悬停顶部中央可唤出连接栏。"
            }
            Self::AutoMultiScreenProjection => {
                "建连且多屏画面就绪后，若两端均为多显示器则自动开启多屏纯净投送；单屏环境自动回退为真·全屏。"
            }
        }
    }
}

/// 远控总带宽上限策略（控制端 -> 被控端实时下发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandwidthProfile {
    /// 智能感知：Tailscale / 打洞 / 中继 / RTT≥12ms 自动锁定 20 Mbps + 60fps；物理局域网不限流。
    #[default]
    Auto,
    /// 弱网省流模式（10 Mbps 总物理带宽上限）。
    Saver10M,
    /// 广域网均衡推荐（20 Mbps 总物理带宽上限）。
    Wan20M,
    /// 广域网高清（35 Mbps 总物理带宽上限）。
    Hd35M,
    /// 局域网原画（不限流，使用宿主机高码率默认）。
    LanUnlimited,
    /// 自定义总物理带宽上限（`remote_bandwidth_cap_mbps`）。
    Custom,
}

impl BandwidthProfile {
    /// 按界面展示顺序返回全部可选档位。
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::Saver10M,
        Self::Wan20M,
        Self::Hd35M,
        Self::LanUnlimited,
        Self::Custom,
    ];

    /// 返回简洁中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "智能自动（广域网 20 Mbps ±50%）",
            Self::Saver10M => "10 Mbps 弱网省流（5–15M）",
            Self::Wan20M => "20 Mbps 广域网均衡（10–30M）",
            Self::Hd35M => "35 Mbps 性能高清（18–52M）",
            Self::LanUnlimited => "局域网原画（不限流）",
            Self::Custom => "自定义上限",
        }
    }
}

/// Minimum configurable controller-side total wire bandwidth cap (Mbps).
pub const MIN_REMOTE_BANDWIDTH_CAP_MBPS: u16 = 3;
/// Maximum configurable controller-side total wire bandwidth cap (Mbps).
pub const MAX_REMOTE_BANDWIDTH_CAP_MBPS: u16 = 300;

/// Keyboard shortcut translation mode for macOS controllers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardMappingMode {
    /// Automatically enable Mac-to-Windows editing shortcuts only when the host explicitly
    /// declares Windows; otherwise preserve raw key forwarding.
    #[default]
    Auto,
    /// Map common Mac editing shortcuts (`Cmd+C/X/V/A/S/F/Z`, `Cmd+Shift+Z`) to Windows.
    MacToWindows,
    /// Forward raw key positions without Mac-to-Windows shortcut translation.
    Raw,
}

impl KeyboardMappingMode {
    pub const ALL: [Self; 3] = [Self::Auto, Self::MacToWindows, Self::Raw];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动（仅 Windows 目标启用）",
            Self::MacToWindows => "Mac 常用快捷键",
            Self::Raw => "原始键位",
        }
    }
}

/// Concrete resolved shortcut mapping applied by the input pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedKeyboardMapping {
    MacToWindows,
    Raw,
}

/// Desktop client configuration persisted to `client.json`.
///
/// Missing JSON fields deserialize from [`AppConfig::default`] because of `#[serde(default)]`,
/// and unknown fields are ignored. [`load_or_create_at`] additionally fills blank identity
/// fields, clamps the media limits and re-applies the role invariant before returning the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Device id other machines use to connect to this instance's host side (when hosting is
    /// enabled).
    ///
    /// Generated on first run as `<sanitized-hostname>-<4 hex>`; regenerated from defaults when
    /// blank at load time. The controller-side id is derived from it by
    /// [`Self::viewer_device_id`].
    pub device_id: String,
    /// Human-readable machine name; defaults to the OS hostname and is never auto-generated.
    pub device_name: String,
    /// Asymmetric role mode: defaults to `RoleMode::ControllerOnly` so operator workstations
    /// never expose an inbound host surface.
    pub role_mode: RoleMode,
    /// Access password required from peers; auto-generated 8-char alphanumeric secret on first
    /// creation.
    ///
    /// An empty string means passwordless access: [`Self::is_passwordless`] is `true` and
    /// [`Self::host_password`] returns `None`. The field is the single source of truth.
    ///
    /// On Windows a non-empty value is persisted as a machine-scoped DPAPI token
    /// (`dpapi:v1:<hex>`) and decrypted on load; empty stays empty. Legacy plaintext values
    /// still load, and non-Windows targets keep plaintext.
    pub password: String,
    /// X25519 identity secret as 64 hex characters (32 bytes). Persisted so the device keeps one
    /// identity across restarts.
    ///
    /// A blank value is replaced with a fresh random secret on load. Invalid hex is not repaired
    /// on load; [`Self::identity`] then falls back to an ephemeral generated identity.
    ///
    /// On Windows a non-empty value is persisted as a machine-scoped DPAPI token
    /// (`dpapi:v1:<hex>`) and decrypted on load; empty stays empty. Legacy plaintext values
    /// still load, and non-Windows targets keep plaintext.
    pub identity_secret: String,
    /// Signaling, STUN and relay endpoints for cluster connections.
    pub server: ServerSettings,
    /// Manually configured remote peers reached through a signaling server.
    pub manual_peers: Vec<ManualPeer>,
    /// Whether other machines may connect to this instance (`false` by default in
    /// `ControllerOnly` mode).
    ///
    /// Only meaningful with `RoleMode::HostOrPeer`; loading a `ControllerOnly` config forces
    /// this back to `false`.
    pub allow_incoming: bool,
    /// Asymmetric clipboard security policy enforced by the controller client.
    pub clipboard_policy: ClipboardPolicy,
    /// Stream remote audio packets by default when connecting to a host.
    pub audio_enabled: bool,
    /// Ask the host to match the local monitor layout on connection. Otherwise keep its layout.
    pub match_client_resolution: bool,
    /// Default overrides keyed by local OS output, independent of its position in the layout.
    pub display_modes: BTreeMap<String, MonitorMode>,
    /// A device without an entry inherits both the default modes and automatic matching policy.
    pub device_display_profiles: BTreeMap<String, DisplayProfile>,
    /// Stream and render all remote monitors simultaneously in the Multi-Screen Wall by default.
    pub multi_screen_all_at_once: bool,
    /// Automatically open per-monitor satellite windows when both local and remote sides have
    /// multiple displays.
    pub auto_open_multi_screen_windows: bool,
    /// Preferred presentation mode when projecting remote displays onto local monitors.
    pub projection_display_mode: ProjectionDisplayMode,
    /// 连接建立后的默认会话视图呈现方式（单设备可在投射设置中单独覆盖）。
    pub session_launch_mode: SessionLaunchMode,
    /// 已加入收藏的设备键集合。
    pub favorite_devices: BTreeSet<String>,
    /// 用户为设备设置的本地显示备注名（键为设备规范键）。
    pub device_aliases: BTreeMap<String, String>,
    /// 按设备键保存的远端访问密码（内存明文，Windows 磁盘下走机器级 DPAPI 加密）。
    pub saved_device_passwords: BTreeMap<String, String>,
    /// 用户明确标记为「免密直接连接」的设备键集合。
    pub passwordless_devices: BTreeSet<String>,
    /// Global Mac-to-Windows keyboard shortcut translation preference.
    pub keyboard_mapping_mode: KeyboardMappingMode,
    /// Optional per-device override for keyboard shortcut translation mode.
    pub device_keyboard_mappings: BTreeMap<String, KeyboardMappingMode>,
    /// Whether macOS controller automatically pushes local plain-text clipboard edits while
    /// actively controlling a host whose policy allows client-to-host sync. Off by default.
    pub mac_auto_clipboard_sync: bool,
    /// Whether the user has already seen and confirmed the first-time prompt for Mac automatic
    /// clipboard sync.
    pub mac_auto_clipboard_prompted: bool,
    /// Preferred encode quality mode: `444`, `lossless` or `adaptive`.
    ///
    /// Any other value falls back to 4:4:4 in [`Self::quality_mode`].
    pub quality: String,
    /// Maximum target refresh rate in Hz; clamped to `MIN_SUPPORTED_FPS..=MAX_SUPPORTED_FPS`
    /// when loaded.
    pub max_fps: u16,
    /// Maximum video bitrate per track in kbps; clamped to
    /// `MIN_SUPPORTED_BITRATE_KBPS..=MAX_SUPPORTED_BITRATE_KBPS` when loaded.
    pub max_bitrate_kbps: u32,
    /// Controller-side total physical bandwidth budget policy sent to controlled hosts.
    pub bandwidth_profile: BandwidthProfile,
    /// Custom controller-side total wire bandwidth cap in Mbps when `bandwidth_profile == Custom`.
    pub remote_bandwidth_cap_mbps: u16,
    /// Prefer 4:2:0 chroma subsampling over 4:4:4 on bandwidth-constrained WAN/tunnel paths.
    pub wan_prefer_yuv420: bool,
    /// UDP port of the host side's direct-LAN listener; defaults to [`DEFAULT_DIRECT_PORT`].
    ///
    /// Separate instances on one machine need different ports; the `--direct-port`
    /// command-line flag overrides this value for a single run without editing the file.
    pub direct_port: u16,
    /// Path of the `ffmpeg` executable used by the software decoder / encoder; empty = search.
    pub ffmpeg: String,
}

impl Default for AppConfig {
    /// Builds a first-run configuration: `ControllerOnly` role with `allow_incoming` off,
    /// random device-id suffix, generated password and identity secret, `444` quality,
    /// 160 Hz target refresh rate, 120000 kbps bitrate cap, bidirectional clipboard policy, audio
    /// enabled, automatic resolution matching off, and multi-screen wall on.
    fn default() -> Self {
        let host = hostname();
        Self {
            device_id: format!("{}-{}", sanitize_id(&host), short_random_hex()),
            device_name: host,
            role_mode: RoleMode::ControllerOnly,
            password: generate_random_password(),
            identity_secret: hex_encode(&rand::random::<[u8; 32]>()),
            server: ServerSettings::default(),
            manual_peers: Vec::new(),
            allow_incoming: false,
            clipboard_policy: ClipboardPolicy::Bidirectional,
            audio_enabled: true,
            match_client_resolution: false,
            display_modes: BTreeMap::new(),
            device_display_profiles: BTreeMap::new(),
            multi_screen_all_at_once: true,
            auto_open_multi_screen_windows: true,
            projection_display_mode: ProjectionDisplayMode::default(),
            session_launch_mode: SessionLaunchMode::default(),
            favorite_devices: BTreeSet::new(),
            device_aliases: BTreeMap::new(),
            saved_device_passwords: BTreeMap::new(),
            passwordless_devices: BTreeSet::new(),
            keyboard_mapping_mode: KeyboardMappingMode::Auto,
            device_keyboard_mappings: BTreeMap::new(),
            mac_auto_clipboard_sync: false,
            mac_auto_clipboard_prompted: false,
            quality: "444".into(),
            max_fps: 160,
            max_bitrate_kbps: 120_000,
            bandwidth_profile: BandwidthProfile::Auto,
            remote_bandwidth_cap_mbps: 20,
            wan_prefer_yuv420: true,
            direct_port: DEFAULT_DIRECT_PORT,
            ffmpeg: String::new(),
        }
    }
}

impl AppConfig {
    /// Keep the original automatic matching setting compatible with existing installations.
    pub fn default_display_profile(&self) -> DisplayProfile {
        DisplayProfile {
            auto_match: self.match_client_resolution,
            monitors: self.display_modes.clone(),
            launch_mode: None,
        }
    }

    pub fn display_profile(&self, device: &str) -> DisplayProfile {
        self.device_display_profiles
            .get(device)
            .cloned()
            .unwrap_or_else(|| self.default_display_profile())
    }

    /// 返回连接指定设备时的生效启动呈现模式（优先采用单设备投射设置覆盖）。
    pub fn effective_launch_mode(&self, device_key: &str) -> SessionLaunchMode {
        self.device_display_profiles
            .get(device_key)
            .and_then(|profile| profile.launch_mode)
            .unwrap_or(self.session_launch_mode)
    }

    /// 返回指定设备已保存的非空访问密码。
    pub fn saved_password_for(&self, key: &str) -> Option<&str> {
        self.saved_device_passwords
            .get(key)
            .map(String::as_str)
            .filter(|pw| !pw.is_empty())
    }

    /// 保存或清除指定设备的访问密码；设置非空密码时自动清除免密标记。
    pub fn set_saved_password(&mut self, key: &str, password: String) {
        if password.is_empty() {
            self.saved_device_passwords.remove(key);
        } else {
            self.passwordless_devices.remove(key);
            self.saved_device_passwords.insert(key.to_owned(), password);
        }
    }

    /// 标记或取消指定设备的免密直连状态；开启免密时自动清除已保存密码。
    pub fn mark_device_passwordless(&mut self, key: &str, passwordless: bool) {
        if passwordless {
            self.saved_device_passwords.remove(key);
            self.passwordless_devices.insert(key.to_owned());
        } else {
            self.passwordless_devices.remove(key);
        }
    }

    /// 切换指定设备的收藏状态，返回切换后是否已收藏。
    pub fn toggle_favorite(&mut self, key: &str) -> bool {
        if self.favorite_devices.contains(key) {
            self.favorite_devices.remove(key);
            false
        } else {
            self.favorite_devices.insert(key.to_owned());
            true
        }
    }

    /// Returns the device identity derived from `identity_secret`.
    ///
    /// Falls back to a freshly generated ephemeral [`DeviceIdentity`] when `identity_secret`
    /// is not a valid 64-character hex string; the fallback is not written back to the config.
    pub fn identity(&self) -> DeviceIdentity {
        match hex_decode(&self.identity_secret) {
            Some(bytes) => DeviceIdentity::from_secret_bytes(bytes),
            None => DeviceIdentity::generate(),
        }
    }

    /// True iff this machine is explicitly configured to accept incoming remote-control sessions.
    ///
    /// Both conditions are required: `role_mode == RoleMode::HostOrPeer` and `allow_incoming`.
    pub fn is_hosting_enabled(&self) -> bool {
        self.role_mode == RoleMode::HostOrPeer && self.allow_incoming
    }

    /// Enables inbound hosting (`RoleMode::HostOrPeer` + `allow_incoming = true`).
    pub fn enable_hosting(&mut self) {
        self.role_mode = RoleMode::HostOrPeer;
        self.allow_incoming = true;
    }

    /// Forces strict asymmetric operator mode (`RoleMode::ControllerOnly` + `allow_incoming = false`).
    pub fn enforce_controller_only(&mut self) {
        self.role_mode = RoleMode::ControllerOnly;
        self.allow_incoming = false;
    }

    /// Device id used by the connecting side. It must differ from the host id: `serverd` keeps one
    /// signaling connection per device id, and a second registration under the same id would take
    /// the host's hole-punch notifications away from it.
    pub fn viewer_device_id(&self) -> String {
        format!("{}-ctl", self.device_id)
    }

    /// True when this instance accepts connections without any password (empty access password).
    /// The access password field is the single source of truth: clearing it opens access.
    pub fn is_passwordless(&self) -> bool {
        self.password.is_empty()
    }

    /// Switches between passwordless open access (`true`, clears the password) and password
    /// protection (`false`, generates an 8-character password when none is set).
    pub fn set_passwordless(&mut self, passwordless: bool) {
        if passwordless {
            self.password.clear();
        } else if self.password.is_empty() {
            self.password = generate_random_password();
        }
    }

    /// Password peers must present; `None` when this instance is explicitly left open (`""`).
    pub fn host_password(&self) -> Option<String> {
        (!self.password.is_empty()).then(|| self.password.clone())
    }

    /// Maps `quality` to the protocol encode mode: `lossless` selects `HardwareLossless`,
    /// `adaptive` selects `AdaptiveWan`, and any other value (including `444`) selects
    /// `VisualLossless444`.
    pub fn quality_mode(&self) -> prismadesk_proto::EncodeQualityMode {
        use prismadesk_proto::EncodeQualityMode;
        match self.quality.as_str() {
            "lossless" => EncodeQualityMode::HardwareLossless,
            "adaptive" => EncodeQualityMode::AdaptiveWan,
            _ => EncodeQualityMode::VisualLossless444,
        }
    }

    /// Resolves the effective shortcut translation mode for `device_key`.
    /// Never infers a platform from device names or GPU strings.
    pub fn effective_keyboard_mapping(
        &self,
        device_key: &str,
        detected_platform: Option<prismadesk_proto::HostPlatform>,
    ) -> ResolvedKeyboardMapping {
        let mode = self
            .device_keyboard_mappings
            .get(device_key)
            .copied()
            .unwrap_or(self.keyboard_mapping_mode);
        match mode {
            KeyboardMappingMode::MacToWindows => ResolvedKeyboardMapping::MacToWindows,
            KeyboardMappingMode::Raw => ResolvedKeyboardMapping::Raw,
            KeyboardMappingMode::Auto => {
                if detected_platform == Some(prismadesk_proto::HostPlatform::Windows) {
                    ResolvedKeyboardMapping::MacToWindows
                } else {
                    ResolvedKeyboardMapping::Raw
                }
            }
        }
    }
}

/// Generates a uniform random 8-character ASCII alphanumeric password (`[A-Za-z0-9]{8}`).
///
/// Byte values of 248 and above are rejected so every character has the same probability; the
/// result always has exactly 8 characters.
pub fn generate_random_password() -> String {
    const CHARSET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    // 62 * 4 = 248: reject >= 248 to eliminate modulo bias completely.
    let mut out = String::with_capacity(8);
    while out.len() < 8 {
        let byte = rand::random::<u8>();
        if byte < 248 {
            out.push(CHARSET[(byte % 62) as usize] as char);
        }
    }
    out
}

/// Per-user configuration file path.
///
/// Returns `client.json` inside the platform config directory:
/// - Windows: the `APPDATA` folder joined with `PrismaDesk`.
/// - macOS: `HOME/Library/Application Support/PrismaDesk`.
/// - Other platforms: `XDG_CONFIG_HOME/prismadesk`, or `HOME/.config/prismadesk` when
///   `XDG_CONFIG_HOME` is unset.
///
/// When the relevant environment variable is missing, the directory is resolved relative to the
/// current directory (`./PrismaDesk`, `./Library/Application Support/PrismaDesk` or
/// `./.config/prismadesk`). Does not touch the filesystem.
pub fn config_path() -> PathBuf {
    let dir = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("PrismaDesk")
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Library/Application Support/PrismaDesk")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".config")
            })
            .join("prismadesk")
    };
    dir.join("client.json")
}

/// Loads the configuration file, creating it with secure defaults on first run.
///
/// `override_path` selects a specific file (two instances on one machine need separate ones; the
/// `--config` flag supplies it); `None` uses [`config_path`]. Returns the effective config and
/// the path that was used.
///
/// After JSON parsing, sensitive fields carrying the Windows DPAPI token prefix `dpapi:v1:` are
/// decrypted back to plaintext (legacy plaintext values are used as-is; see the module docs).
/// When the file parses, the returned config is repaired in memory but not written back: a blank
/// `device_id` is replaced with a fresh default id, a blank `identity_secret` with a random
/// 32-byte hex secret, `max_fps` and `max_bitrate_kbps` are clamped to the supported ranges,
/// and `allow_incoming` is forced to `false` when `role_mode` is `RoleMode::ControllerOnly`.
///
/// When the file exists but cannot be parsed, or a DPAPI token cannot be decrypted, a clear
/// error (never containing secret material) is printed to stderr and the original is renamed to
/// a sibling with a timestamped extension (`client.corrupt-<unix-seconds>.json`) so it is
/// preserved; only after that succeeds is a new default config saved and returned. If the
/// backup cannot be made, or the config path is not a regular file, the original is left
/// untouched and defaults are returned in memory without writing them. The same
/// default-and-save path runs when the file is missing; save failures are ignored.
pub fn load_or_create_at(override_path: Option<&std::path::Path>) -> (AppConfig, PathBuf) {
    let path = override_path.map(PathBuf::from).unwrap_or_else(config_path);
    match std::fs::read_to_string(&path) {
        Ok(raw) => match parse_and_decrypt_config(&raw) {
            Ok(mut cfg) => {
                if cfg.device_id.trim().is_empty() {
                    cfg.device_id = AppConfig::default().device_id;
                }
                if cfg.identity_secret.trim().is_empty() {
                    cfg.identity_secret = hex_encode(&rand::random::<[u8; 32]>());
                }
                cfg.max_fps = cfg.max_fps.clamp(MIN_SUPPORTED_FPS, MAX_SUPPORTED_FPS);
                let mut defaults = cfg.default_display_profile();
                defaults.normalize();
                cfg.display_modes = defaults.monitors;
                for profile in cfg.device_display_profiles.values_mut() {
                    profile.normalize();
                }
                cfg.max_bitrate_kbps = cfg
                    .max_bitrate_kbps
                    .clamp(MIN_SUPPORTED_BITRATE_KBPS, MAX_SUPPORTED_BITRATE_KBPS);
                cfg.remote_bandwidth_cap_mbps = cfg
                    .remote_bandwidth_cap_mbps
                    .clamp(MIN_REMOTE_BANDWIDTH_CAP_MBPS, MAX_REMOTE_BANDWIDTH_CAP_MBPS);
                if cfg.role_mode == RoleMode::ControllerOnly {
                    cfg.allow_incoming = false;
                }
                return (cfg, path);
            }
            Err(err) => {
                // An existing but unparsable/undecryptable config must NEVER be silently
                // destroyed: preserve it as a timestamped `.corrupt` backup and continue with
                // secure defaults in memory.
                eprintln!(
                    "PrismaDesk: config {} could not be loaded ({}); preserving it as a corrupt backup",
                    path.display(),
                    err
                );
                if let Some(cfg) = preserve_corrupt_config_and_reset(&path) {
                    return (cfg, path);
                }
                return (AppConfig::default(), path);
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // First run: fall through and create the default file below.
        }
        Err(err) => {
            // The file exists but cannot be read as UTF-8 text (or at all): treat it like a
            // corrupt config so it is never silently overwritten.
            eprintln!(
                "PrismaDesk: config {} could not be read ({}); preserving it as a corrupt backup",
                path.display(),
                err
            );
            if let Some(cfg) = preserve_corrupt_config_and_reset(&path) {
                return (cfg, path);
            }
            return (AppConfig::default(), path);
        }
    }
    let cfg = AppConfig::default();
    let _ = save(&cfg, &path);
    (cfg, path)
}

/// Returns a copy of `cfg` with its non-empty secret fields replaced by persisted tokens.
///
/// `cfg` itself is never modified. On Windows [`protect_secret`] encrypts each non-empty secret
/// with machine-scoped DPAPI and returns a `dpapi:v1:<hex>` token; on other platforms it copies
/// the value unchanged so the on-disk format remains plaintext. Empty strings always stay empty.
fn config_for_disk(cfg: &AppConfig) -> Result<AppConfig, String> {
    let mut disk = cfg.clone();
    disk.password = protect_secret(&cfg.password).map_err(|e| format!("encrypt password: {e}"))?;
    disk.identity_secret = protect_secret(&cfg.identity_secret)
        .map_err(|e| format!("encrypt identity_secret: {e}"))?;
    disk.server.cluster_key = protect_secret(&cfg.server.cluster_key)
        .map_err(|e| format!("encrypt server.cluster_key: {e}"))?;
    let mut encrypted_passwords = BTreeMap::new();
    for (device_key, secret) in &cfg.saved_device_passwords {
        if secret.is_empty() {
            continue;
        }
        let protected =
            protect_secret(secret).map_err(|e| format!("encrypt saved_device_passwords: {e}"))?;
        encrypted_passwords.insert(device_key.clone(), protected);
    }
    disk.saved_device_passwords = encrypted_passwords;
    Ok(disk)
}

/// Parses `raw` as [`AppConfig`] and decrypts any `dpapi:v1:` tokens in sensitive fields.
///
/// Errors name the failing field / reason only; secret values and ciphertext are never included.
fn parse_and_decrypt_config(raw: &str) -> Result<AppConfig, String> {
    let mut cfg: AppConfig = serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))?;
    decrypt_loaded_config(&mut cfg)?;
    Ok(cfg)
}

/// Decrypts `dpapi:v1:` tokens in the sensitive fields of `cfg` in place.
///
/// Legacy plaintext values pass through unchanged. On non-Windows [`unprotect_secret`] is an
/// identity function, so values are left exactly as stored. Errors name the field and the
/// decoding/DPAPI failure only.
fn decrypt_loaded_config(cfg: &mut AppConfig) -> Result<(), String> {
    let password = unprotect_secret(&cfg.password).map_err(|e| format!("password: {e}"))?;
    let identity_secret =
        unprotect_secret(&cfg.identity_secret).map_err(|e| format!("identity_secret: {e}"))?;
    let cluster_key = unprotect_secret(&cfg.server.cluster_key)
        .map_err(|e| format!("server.cluster_key: {e}"))?;
    let mut decrypted_passwords = BTreeMap::new();
    for (device_key, stored) in &cfg.saved_device_passwords {
        let plain = unprotect_secret(stored).map_err(|e| format!("saved_device_passwords: {e}"))?;
        if !plain.is_empty() {
            decrypted_passwords.insert(device_key.clone(), plain);
        }
    }
    cfg.password = password;
    cfg.identity_secret = identity_secret;
    cfg.server.cluster_key = cluster_key;
    cfg.saved_device_passwords = decrypted_passwords;
    Ok(())
}

/// Moves an unparsable/undecryptable config aside and writes a fresh default config.
///
/// Computes the `client.corrupt-<unix-seconds>.json` sibling path and delegates to
/// [`preserve_corrupt_config_into`].
fn preserve_corrupt_config_and_reset(path: &std::path::Path) -> Option<AppConfig> {
    let backup = path.with_extension(format!(
        "corrupt-{}.json",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    ));
    preserve_corrupt_config_into(path, &backup)
}

/// Backs up `path` to `backup` and, only if that succeeds, saves fresh defaults to `path`.
///
/// Returns `Some(default_config)` when `path` was a regular file that was successfully renamed
/// to `backup` and the new default was written (write failures are ignored, matching the
/// first-run behavior). Returns `None` without touching `path` when it is not a regular file or
/// the rename fails, so a valid original file can never be overwritten without a backup.
fn preserve_corrupt_config_into(
    path: &std::path::Path,
    backup: &std::path::Path,
) -> Option<AppConfig> {
    if !std::fs::metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
    {
        eprintln!(
            "PrismaDesk: config path {} is not a regular file; refusing to overwrite it",
            path.display()
        );
        return None;
    }
    match std::fs::rename(path, backup) {
        Ok(()) => {
            eprintln!(
                "PrismaDesk: original config preserved as {}",
                backup.display()
            );
            let cfg = AppConfig::default();
            let _ = save(&cfg, path);
            Some(cfg)
        }
        Err(err) => {
            eprintln!(
                "PrismaDesk: config {} could not be backed up ({}); refusing to overwrite it",
                path.display(),
                err
            );
            None
        }
    }
}

/// Writes `cfg` to `path` as pretty-printed JSON, creating parent directories when needed.
///
/// The file is overwritten in place (not atomically). On Windows, non-empty sensitive fields
/// (`password`, `identity_secret`, `server.cluster_key`) are encrypted with machine-scoped DPAPI
/// and written as `dpapi:v1:<hex>` tokens; the in-memory `cfg` is not modified. Non-sensitive
/// fields stay plaintext, empty secrets stay empty, and non-Windows targets keep plaintext JSON.
/// On Unix targets (including macOS) the parent directory is restricted to `0700` and the config
/// file to `0600` so other local users cannot read plaintext secrets.
/// Returns `Err` with a message naming the failing path on I/O errors, the failing field and
/// DPAPI error on encryption failures (never the secret value), or the serializer error text on
/// serialization failures.
pub fn save(cfg: &AppConfig, path: &std::path::Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("chmod 0700 {}: {e}", parent.display()))?;
        }
    }
    let disk = config_for_disk(cfg)?;
    let json = serde_json::to_string_pretty(&disk).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod 0600 {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Prefix marking a Windows DPAPI-protected secret value in `client.json`.
///
/// Format: `dpapi:v1:` followed by lowercase hex ciphertext ([`hex_encode`]). Empty secrets are
/// never encrypted, and on Windows a legacy plaintext value that starts with this reserved
/// prefix is interpreted as a token (and quarantined if it cannot be decoded/decrypted).
#[cfg(any(windows, test))]
const DPAPI_PREFIX: &str = "dpapi:v1:";

/// Returns `true` when `value` has the Windows DPAPI token prefix `dpapi:v1:`.
#[cfg(any(windows, test))]
fn is_dpapi_token(value: &str) -> bool {
    value.starts_with(DPAPI_PREFIX)
}

/// Encodes raw DPAPI ciphertext bytes as a `dpapi:v1:<hex>` token.
#[cfg(any(windows, test))]
fn encode_dpapi_token(cipher: &[u8]) -> String {
    format!("{DPAPI_PREFIX}{}", hex_encode(cipher))
}

/// Decodes the hex payload of a `dpapi:v1:` token into raw ciphertext bytes.
///
/// The payload must be non-empty, even-length and strictly ASCII hexadecimal. Errors never
/// include the payload, so malformed tokens cannot leak into logs.
#[cfg(any(windows, test))]
fn decode_dpapi_payload(payload: &str) -> Result<Vec<u8>, String> {
    if payload.is_empty() {
        return Err("DPAPI token has an empty payload".to_string());
    }
    hex_decode_bytes(payload)
        .ok_or_else(|| "DPAPI token payload is not valid hexadecimal".to_string())
}

/// Decodes an even-length, strictly hexadecimal string into raw bytes (no trimming).
///
/// Unlike [`hex_decode`] (fixed 32-byte keys, optional surrounding whitespace), this accepts any
/// length including zero, rejects whitespace and signs (e.g. `+a`, which `u8::from_str_radix`
/// would accept), and returns `None` on odd length or non-hex input.
#[cfg(any(windows, test))]
fn hex_decode_bytes(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        out.push((hex_nibble(chunk[0])? << 4) | hex_nibble(chunk[1])?);
    }
    Some(out)
}

/// Maps one ASCII hex digit to its value, rejecting all other bytes.
#[cfg(any(windows, test))]
fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Protects one sensitive field value for persistence.
///
/// On Windows, a non-empty `value` is encrypted with machine-scoped DPAPI
/// (`CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN`) and returned as
/// `dpapi:v1:<hex>`; an empty string stays empty. On other platforms this returns the value
/// unchanged (existing plaintext format).
#[cfg(windows)]
fn protect_secret(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let cipher = dpapi::protect(value.as_bytes())?;
    Ok(encode_dpapi_token(&cipher))
}

/// Restores one sensitive field value loaded from disk.
///
/// On Windows, a value starting with `dpapi:v1:` is decoded and decrypted with DPAPI; any other
/// value is treated as legacy plaintext and returned unchanged. Errors carry only the decoding
/// or Win32 failure reason, never the plaintext or ciphertext. On other platforms this is an
/// identity function (plaintext behavior is unchanged).
#[cfg(windows)]
fn unprotect_secret(value: &str) -> Result<String, String> {
    if !is_dpapi_token(value) {
        return Ok(value.to_string());
    }
    let payload = &value[DPAPI_PREFIX.len()..];
    let cipher = decode_dpapi_payload(payload)?;
    let plain = dpapi::unprotect(&cipher)?;
    String::from_utf8(plain).map_err(|_| "DPAPI token did not decrypt to UTF-8".to_string())
}

/// Non-Windows stub: sensitive fields stay plaintext on disk.
#[cfg(not(windows))]
fn protect_secret(value: &str) -> Result<String, String> {
    Ok(value.to_string())
}

/// Non-Windows stub: values are returned as stored (plaintext behavior unchanged).
#[cfg(not(windows))]
fn unprotect_secret(value: &str) -> Result<String, String> {
    Ok(value.to_string())
}

/// Minimal Windows DPAPI bindings (`crypt32.dll`) plus `LocalFree` (`kernel32.dll`).
///
/// No extra crate features are needed: the `DATA_BLOB` layout and the two DPAPI entry points are
/// declared directly. Protection uses `CRYPTPROTECT_LOCAL_MACHINE` so a LocalSystem
/// `PrismaDeskService` / `--console-host` process can decrypt the config saved by an interactive
/// user, and `CRYPTPROTECT_UI_FORBIDDEN` because no interactive prompt is ever acceptable in a
/// service or GUI process. Machine scope means any other user or administrator on the same
/// machine can also decrypt the values; it only protects against copying the file to another
/// machine or committing it to a repository.
#[cfg(windows)]
mod dpapi {
    /// Win32 `BOOL`.
    type Bool = i32;
    /// Win32 `DWORD`.
    type Dword = u32;

    /// Never display a DPAPI prompt; fail instead of blocking a service or headless process.
    const CRYPTPROTECT_UI_FORBIDDEN: Dword = 0x1;
    /// Use the machine-scoped master key so LocalSystem services can decrypt the same blob.
    const CRYPTPROTECT_LOCAL_MACHINE: Dword = 0x4;

    /// Optional description stored alongside the protected blob (NUL-terminated UTF-16 source).
    const DESCRIPTION: &str = "PrismaDesk client secret\0";

    /// Minimal `DATA_BLOB` (`CRYPT_INTEGER_BLOB`) matching the Win32 C layout.
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    // SAFETY: signatures mirror the crypt32.dll exports; callers pass live DATA_BLOB
    // pointers, keep the optional pointer parameters null, and free output buffers with
    // LocalFree after copying.
    #[link(name = "crypt32")]
    unsafe extern "system" {
        /// `CryptProtectData` — encrypts a `DATA_BLOB` with DPAPI.
        fn CryptProtectData(
            data_in: *mut DataBlob,
            data_descr: *const u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *const core::ffi::c_void,
            flags: Dword,
            data_out: *mut DataBlob,
        ) -> Bool;
        /// `CryptUnprotectData` — decrypts a DPAPI `DATA_BLOB`.
        fn CryptUnprotectData(
            data_in: *mut DataBlob,
            data_descr: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *const core::ffi::c_void,
            flags: Dword,
            data_out: *mut DataBlob,
        ) -> Bool;
    }

    // SAFETY: mirrors kernel32!LocalFree; only called with buffers returned by crypt32.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        /// `LocalFree` — releases a buffer allocated by DPAPI.
        fn LocalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    /// Owns a `LocalAlloc` buffer returned by crypt32 and frees it on drop.
    struct LocalAllocBlob(*mut u8);

    impl Drop for LocalAllocBlob {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a buffer allocated by DPAPI with LocalAlloc and has not
                // been freed elsewhere.
                unsafe {
                    let _ = LocalFree(self.0.cast());
                }
            }
        }
    }

    /// Copies and frees an output `DataBlob` produced by DPAPI.
    ///
    /// # Safety
    ///
    /// `output` must be a successful out-parameter: either null `pb_data` or a pointer returned
    /// by DPAPI via `LocalAlloc` with `cb_data` initialized bytes.
    unsafe fn take_output(output: DataBlob) -> Result<Vec<u8>, String> {
        if output.pb_data.is_null() {
            return Err("DPAPI returned no data".to_string());
        }
        let guard = LocalAllocBlob(output.pb_data);
        if output.cb_data == 0 {
            return Ok(Vec::new());
        }
        // SAFETY: DPAPI wrote `cb_data` initialized bytes at `pb_data`; the guard keeps the
        // allocation alive until after the copy and frees it once on drop.
        let bytes = unsafe { std::slice::from_raw_parts(guard.0, output.cb_data as usize) };
        Ok(bytes.to_vec())
    }

    /// Encrypts `data` with machine-scoped DPAPI (`CRYPTPROTECT_LOCAL_MACHINE |
    /// CRYPTPROTECT_UI_FORBIDDEN`) and returns the ciphertext bytes.
    pub(super) fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
        let len = u32::try_from(data.len())
            .map_err(|_| "secret is too large to protect with DPAPI".to_string())?;
        let mut input = DataBlob {
            cb_data: len,
            pb_data: data.as_ptr().cast_mut(),
        };
        let description: Vec<u16> = DESCRIPTION.encode_utf16().collect();
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: `input`, its backing slice and `description` stay alive for the call; the
        // optional pointers are null as allowed; `output` is a valid out-parameter. On success
        // DPAPI allocates `output.pb_data` via LocalAlloc and `take_output` copies and frees it.
        let ok = unsafe {
            CryptProtectData(
                &mut input,
                description.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `ok != 0` means `output` is a DPAPI-allocated output blob.
        unsafe { take_output(output) }
    }

    /// Decrypts DPAPI ciphertext produced by [`protect`] (or any DPAPI blob readable by this
    /// machine) and returns the plaintext bytes.
    pub(super) fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
        let len = u32::try_from(cipher.len())
            .map_err(|_| "DPAPI token is too large to unprotect".to_string())?;
        if len == 0 {
            return Err("DPAPI token has an empty payload".to_string());
        }
        let mut input = DataBlob {
            cb_data: len,
            pb_data: cipher.as_ptr().cast_mut(),
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        // SAFETY: `input` and its backing slice stay alive for the call; the optional pointers
        // are null as allowed; `output` is a valid out-parameter. No prompt is shown because
        // CRYPTPROTECT_UI_FORBIDDEN is set. On success `take_output` copies and frees `output`.
        let ok = unsafe {
            CryptUnprotectData(
                &mut input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(format!(
                "CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: `ok != 0` means `output` is a DPAPI-allocated output blob.
        unsafe { take_output(output) }
    }
}

/// Returns the local hostname from `COMPUTERNAME` (Windows) or `HOSTNAME` (Unix).
///
/// The first non-blank value is trimmed; falls back to `prismadesk` when neither variable is set.
fn hostname() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(key)
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
    }
    "prismadesk".into()
}

/// Normalizes a raw hostname into a lowercase, URL-safe device-id prefix.
///
/// ASCII alphanumeric characters are kept in lowercase, every run of other characters collapses to
/// a single `-` (never at the start), and at most 32 characters are kept before trimming
/// trailing dashes. Returns `device` when the sanitized result would be empty.
fn sanitize_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() { "device".into() } else { out }
}

/// Returns four lowercase hex characters from two random bytes.
fn short_random_hex() -> String {
    hex_encode(&rand::random::<[u8; 2]>())
}

/// Encodes `bytes` as lowercase hexadecimal, two characters per byte.
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Decodes a 64-character hex string into 32 bytes.
///
/// Leading and trailing whitespace is trimmed; both upper- and lowercase hex digits are accepted.
/// Returns `None` when the trimmed length is not exactly 64 or a pair fails
/// `u8::from_str_radix(..., 16)`.
pub fn hex_decode(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks_exact(2).enumerate() {
        let text = std::str::from_utf8(chunk).ok()?;
        out[i] = u8::from_str_radix(text, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_app_config_is_asymmetric_controller_only_with_generated_password_and_160fps() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.role_mode, RoleMode::ControllerOnly);
        assert!(!cfg.allow_incoming);
        assert!(!cfg.is_hosting_enabled());
        assert_eq!(cfg.password.len(), 8);
        assert!(
            cfg.password.chars().all(|c| c.is_ascii_alphanumeric()),
            "generated password must be 8-char alphanumeric, got {:?}",
            cfg.password
        );
        assert!(cfg.host_password().is_some());
        assert_eq!(cfg.max_fps, 160);
        assert_eq!(cfg.max_bitrate_kbps, 120_000);
        assert_eq!(cfg.clipboard_policy, ClipboardPolicy::Bidirectional);
        assert!(cfg.audio_enabled);
        assert!(!cfg.match_client_resolution);
        assert!(cfg.multi_screen_all_at_once);

        let cfg2 = AppConfig::default();
        assert_ne!(
            cfg.password, cfg2.password,
            "passwords must be randomly generated"
        );
    }

    #[test]
    fn empty_password_means_passwordless_access_and_survives_save_load() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.is_passwordless());
        cfg.set_passwordless(true);
        assert!(cfg.password.is_empty());
        assert!(cfg.is_passwordless());
        assert!(
            cfg.host_password().is_none(),
            "empty password must disable the password check"
        );
        cfg.set_passwordless(false);
        assert!(!cfg.is_passwordless());
        assert_eq!(cfg.password.len(), 8);
        assert!(cfg.host_password().is_some());

        // An explicitly saved empty password must load back as passwordless, never regenerated.
        let mut open = AppConfig::default();
        open.set_passwordless(true);
        let dir =
            std::env::temp_dir().join(format!("prismadesk-config-test-{}", std::process::id()));
        let path = dir.join("client.json");
        let _ = std::fs::remove_dir_all(&dir);
        save(&open, &path).expect("save open config");
        let (loaded, _) = load_or_create_at(Some(&path));
        assert!(loaded.password.is_empty());
        assert!(loaded.host_password().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_settings_derive_stun_and_relay_from_signaling_host() {
        let s = ServerSettings {
            signaling: "prisma.example.com:21116".into(),
            ..ServerSettings::default()
        };
        let cluster = s.to_cluster().expect("configured");
        assert_eq!(cluster.stun_primary, "prisma.example.com:21117");
        assert_eq!(cluster.stun_secondary, "prisma.example.com:21118");
        assert_eq!(
            cluster.relay_nodes[0].udp_endpoint,
            "prisma.example.com:21119"
        );
        assert!(cluster.cluster_access_key.is_none());
        assert!(ServerSettings::default().to_cluster().is_none());
    }

    #[test]
    fn identity_secret_roundtrips_and_viewer_id_differs_from_host_id() {
        let cfg = AppConfig::default();
        let secret = hex_decode(&cfg.identity_secret).expect("valid hex");
        assert_eq!(hex_encode(&secret), cfg.identity_secret);
        assert_eq!(
            cfg.identity().public_bytes(),
            DeviceIdentity::from_secret_bytes(secret).public_bytes()
        );
        assert_ne!(cfg.viewer_device_id(), cfg.device_id);
        assert!(hex_decode("zz").is_none());
    }

    #[test]
    fn device_ids_are_lowercase_and_url_safe() {
        assert_eq!(sanitize_id("My PC (Work)"), "my-pc-work");
        assert_eq!(sanitize_id("///"), "device");
    }

    #[test]
    fn manual_peer_without_pinned_host_pubkey_loads_with_empty_pin() {
        // Legacy client.json entries only contain device_id, name and signaling.
        let raw = r#"{"device_id":"host-1","name":"Office PC","signaling":"sig.example:21116"}"#;
        let peer: ManualPeer = serde_json::from_str(raw).expect("legacy manual peer");
        assert_eq!(peer.device_id, "host-1");
        assert_eq!(peer.name, "Office PC");
        assert_eq!(peer.signaling, "sig.example:21116");
        assert!(peer.pinned_host_pubkey.is_empty());
        assert!(!peer.has_pinned_host_pubkey());
        assert_eq!(peer.pinned_host_pubkey_bytes(), Ok(None));
    }

    #[test]
    fn manual_peer_pinned_host_pubkey_parses_roundtrips_and_rejects_malformed_values() {
        let mut peer = ManualPeer {
            device_id: "host-1".into(),
            name: "Office PC".into(),
            signaling: String::new(),
            direct_addr: String::new(),
            pinned_host_pubkey: String::new(),
        };
        assert!(!peer.has_pinned_host_pubkey());
        peer.set_pinned_host_pubkey([0xab; 32]);
        assert_eq!(peer.pinned_host_pubkey, "ab".repeat(32));
        assert!(peer.has_pinned_host_pubkey());
        assert_eq!(peer.pinned_host_pubkey_bytes(), Ok(Some([0xab; 32])));

        // Whitespace is ignored and uppercase hex is accepted.
        peer.pinned_host_pubkey = format!("  {}  ", "AB".repeat(32));
        assert_eq!(peer.pinned_host_pubkey_bytes(), Ok(Some([0xab; 32])));

        for bad in [
            "abcd".to_string(),
            "zz".repeat(32),
            "aa".repeat(31),
            format!("{}a", "aa".repeat(32)),
        ] {
            peer.pinned_host_pubkey = bad;
            let err = peer
                .pinned_host_pubkey_bytes()
                .expect_err("malformed pin must be rejected");
            assert!(err.contains("64 位十六进制"));
        }
    }

    #[test]
    fn manual_peer_pinned_host_pubkey_survives_save_and_load() {
        let dir =
            std::env::temp_dir().join(format!("prismadesk-config-pin-test-{}", std::process::id()));
        let path = dir.join("client.json");
        let _ = std::fs::remove_dir_all(&dir);
        let mut cfg = AppConfig::default();
        let mut peer = ManualPeer {
            device_id: "host-1".into(),
            name: "Office PC".into(),
            signaling: "sig.example:21116".into(),
            direct_addr: String::new(),
            pinned_host_pubkey: String::new(),
        };
        peer.set_pinned_host_pubkey([0x42; 32]);
        cfg.manual_peers.push(peer);
        save(&cfg, &path).expect("save pinned config");
        let (loaded, _) = load_or_create_at(Some(&path));
        assert_eq!(loaded.manual_peers.len(), 1);
        assert_eq!(loaded.manual_peers[0].device_id, "host-1");
        assert_eq!(
            loaded.manual_peers[0].pinned_host_pubkey_bytes(),
            Ok(Some([0x42; 32]))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_temp_config_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "prismadesk-config-{tag}-{}-{}",
            std::process::id(),
            short_random_hex()
        ))
    }

    fn corrupt_backups_in(dir: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with("client.corrupt-") && name.ends_with(".json")
                            })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn dpapi_token_helpers_roundtrip_hex_and_reject_malformed_payloads() {
        assert!(is_dpapi_token("dpapi:v1:00ff"));
        assert!(!is_dpapi_token("plain-secret"));
        assert!(!is_dpapi_token(""));
        assert!(!is_dpapi_token("DPAPI:V1:00ff"));

        assert_eq!(hex_encode(&[0x0a, 0xff, 0x00]), "0aff00");
        assert_eq!(hex_decode_bytes("0aff00"), Some(vec![0x0a, 0xff, 0x00]));
        assert_eq!(hex_decode_bytes("0AFF"), Some(vec![0x0a, 0xff]));
        assert_eq!(hex_decode_bytes(""), Some(Vec::new()));
        assert_eq!(hex_decode_bytes("0"), None);
        assert_eq!(hex_decode_bytes("0g"), None);
        assert_eq!(hex_decode_bytes("+a"), None);
        assert_eq!(hex_decode_bytes(" 0a"), None);

        let token = encode_dpapi_token(&[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(token, "dpapi:v1:deadbeef");
        assert!(is_dpapi_token(&token));
        let payload = token.strip_prefix(DPAPI_PREFIX).expect("prefix");
        assert_eq!(
            decode_dpapi_payload(payload),
            Ok(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert!(decode_dpapi_payload("").is_err());
        assert!(decode_dpapi_payload("abc").is_err());
        let err = decode_dpapi_payload("deadbeefzz").expect_err("non-hex payload rejected");
        assert!(
            !err.contains("deadbeefzz"),
            "error must not echo the payload"
        );
    }

    #[test]
    fn empty_secret_is_never_encrypted() {
        assert_eq!(protect_secret("").expect("protect empty"), "");
        assert_eq!(unprotect_secret("").expect("unprotect empty"), "");
    }

    #[test]
    fn legacy_plaintext_blank_fields_are_repaired_and_role_invariant_holds() {
        let dir = unique_temp_config_dir("legacy-repair");
        let path = dir.join("client.json");
        let legacy = serde_json::json!({
            "device_id": "",
            "role_mode": "controller_only",
            "allow_incoming": true,
            "password": "LegacyPassword1",
            "identity_secret": "",
            "max_fps": 1,
            "max_bitrate_kbps": 1
        });
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(&path, serde_json::to_string(&legacy).unwrap()).expect("write legacy");
        let (loaded, _) = load_or_create_at(Some(&path));
        assert!(
            !loaded.device_id.trim().is_empty(),
            "blank device_id is regenerated"
        );
        assert_eq!(
            loaded.identity_secret.len(),
            64,
            "blank identity_secret is regenerated"
        );
        assert!(hex_decode(&loaded.identity_secret).is_some());
        assert_eq!(loaded.password, "LegacyPassword1");
        assert_eq!(loaded.max_fps, MIN_SUPPORTED_FPS);
        assert_eq!(loaded.max_bitrate_kbps, MIN_SUPPORTED_BITRATE_KBPS);
        assert_eq!(loaded.role_mode, RoleMode::ControllerOnly);
        assert!(
            !loaded.allow_incoming,
            "ControllerOnly forces allow_incoming=false"
        );
        assert!(corrupt_backups_in(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_config_is_not_overwritten_when_backup_rename_fails() {
        let dir = unique_temp_config_dir("corrupt-no-overwrite");
        let path = dir.join("client.json");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let original_text = r#"{"password":"dpapi:v1:deadbeef"}"#;
        std::fs::write(&path, original_text).expect("write original");
        // A non-empty directory at the backup path makes the rename fail on every platform.
        let blocker = dir.join("blocked-backup.json");
        std::fs::create_dir_all(blocker.join("nested")).expect("create blocking dir");

        assert!(preserve_corrupt_config_into(&path, &blocker).is_none());
        assert_eq!(
            std::fs::read_to_string(&path).expect("original still present"),
            original_text,
            "unbacked-up config must never be overwritten with defaults"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn save_encrypts_sensitive_fields_with_dpapi_and_load_restores_them() {
        let dir = unique_temp_config_dir("dpapi-roundtrip");
        let path = dir.join("client.json");
        let mut cfg = AppConfig::default();
        cfg.device_id = "roundtrip-host-1234".into();
        cfg.device_name = "Roundtrip Host".into();
        cfg.password = "PlainPassword9xQ".into();
        cfg.identity_secret = hex_encode(&[0x11; 32]);
        cfg.server.signaling = "sig.example:21116".into();
        cfg.server.cluster_key = "PlainClusterKey9xQ".into();
        let mut peer = ManualPeer {
            device_id: "peer-host-1".into(),
            name: "Office PC".into(),
            signaling: "sig.example:21116".into(),
            direct_addr: String::new(),
            pinned_host_pubkey: String::new(),
        };
        peer.set_pinned_host_pubkey([0x42; 32]);
        cfg.manual_peers.push(peer);
        let original = cfg.clone();

        save(&cfg, &path).expect("save encrypted config");
        assert_eq!(cfg, original, "save must not mutate the in-memory config");

        let raw = std::fs::read_to_string(&path).expect("read saved config");
        for secret in [&cfg.password, &cfg.identity_secret, &cfg.server.cluster_key] {
            assert!(
                !raw.contains(secret.as_str()),
                "saved client.json must not contain plaintext secrets"
            );
        }
        let value: serde_json::Value = serde_json::from_str(&raw).expect("saved JSON parses");
        for field in [
            &value["password"],
            &value["identity_secret"],
            &value["server"]["cluster_key"],
        ] {
            let token = field.as_str().expect("secret field is a string");
            assert!(token.starts_with(DPAPI_PREFIX), "expected DPAPI token");
            assert!(
                token.len() > DPAPI_PREFIX.len(),
                "token must carry ciphertext"
            );
        }
        // Non-sensitive fields stay plaintext JSON.
        assert_eq!(value["device_id"].as_str(), Some(cfg.device_id.as_str()));
        assert_eq!(
            value["device_name"].as_str(),
            Some(cfg.device_name.as_str())
        );
        assert_eq!(
            value["server"]["signaling"].as_str(),
            Some(cfg.server.signaling.as_str())
        );
        let pin = "42".repeat(32);
        assert_eq!(
            value["manual_peers"][0]["pinned_host_pubkey"].as_str(),
            Some(pin.as_str())
        );

        let (loaded, loaded_path) = load_or_create_at(Some(&path));
        assert_eq!(loaded_path, path);
        assert_eq!(
            loaded, original,
            "load must restore the original plaintext config"
        );
        assert!(
            corrupt_backups_in(&dir).is_empty(),
            "valid encrypted config must not be quarantined"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn empty_sensitive_fields_stay_empty_and_passwordless_config_roundtrips() {
        let dir = unique_temp_config_dir("dpapi-empty");
        let path = dir.join("client.json");
        let mut cfg = AppConfig::default();
        cfg.set_passwordless(true);
        cfg.server.cluster_key.clear();
        let original = cfg.clone();

        save(&cfg, &path).expect("save passwordless config");
        let raw = std::fs::read_to_string(&path).expect("read saved config");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("saved JSON parses");
        assert_eq!(
            value["password"].as_str(),
            Some(""),
            "empty password stays empty"
        );
        assert_eq!(
            value["server"]["cluster_key"].as_str(),
            Some(""),
            "empty cluster key stays empty"
        );
        let token = value["identity_secret"]
            .as_str()
            .expect("identity_secret is a string");
        assert!(is_dpapi_token(token));
        assert!(token.len() > DPAPI_PREFIX.len());
        assert!(!raw.contains(&original.identity_secret));

        let (loaded, _) = load_or_create_at(Some(&path));
        assert_eq!(loaded, original);
        assert!(loaded.is_passwordless());
        assert!(loaded.host_password().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn legacy_plaintext_config_loads_and_is_encrypted_on_next_save() {
        let dir = unique_temp_config_dir("dpapi-legacy");
        let path = dir.join("client.json");
        let identity = hex_encode(&[0x5a; 32]);
        let legacy = serde_json::json!({
            "device_id": "legacy-host-0001",
            "device_name": "Legacy Host",
            "role_mode": "controller_only",
            "password": "LegacyPassword1",
            "identity_secret": identity,
            "server": {
                "signaling": "legacy.example:21116",
                "cluster_key": "LegacyClusterKey1"
            },
            "allow_incoming": false,
            "max_fps": 9999,
            "max_bitrate_kbps": 120000,
            "direct_port": DEFAULT_DIRECT_PORT
        });
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(&path, serde_json::to_string_pretty(&legacy).unwrap())
            .expect("write legacy plaintext config");

        let (mut loaded, _) = load_or_create_at(Some(&path));
        assert_eq!(loaded.password, "LegacyPassword1");
        assert_eq!(loaded.identity_secret, identity);
        assert_eq!(loaded.server.cluster_key, "LegacyClusterKey1");
        assert_eq!(loaded.device_id, "legacy-host-0001");
        assert_eq!(loaded.max_fps, MAX_SUPPORTED_FPS, "clamp still applies");
        assert!(corrupt_backups_in(&dir).is_empty());

        // Legacy plaintext stays on disk until the next save upgrades it to DPAPI tokens.
        let untouched = std::fs::read_to_string(&path).expect("read legacy config");
        assert!(untouched.contains("LegacyPassword1"));

        loaded.device_name = "Legacy Host Renamed".into();
        save(&loaded, &path).expect("upgrade legacy config");
        let upgraded = std::fs::read_to_string(&path).expect("read upgraded config");
        assert!(!upgraded.contains("LegacyPassword1"));
        assert!(!upgraded.contains(&identity));
        assert!(!upgraded.contains("LegacyClusterKey1"));
        let upgraded_value: serde_json::Value =
            serde_json::from_str(&upgraded).expect("upgraded JSON parses");
        for field in [
            &upgraded_value["password"],
            &upgraded_value["identity_secret"],
            &upgraded_value["server"]["cluster_key"],
        ] {
            let token = field.as_str().expect("secret field is a string");
            assert!(token.starts_with(DPAPI_PREFIX), "expected DPAPI token");
        }

        let (reloaded, _) = load_or_create_at(Some(&path));
        assert_eq!(reloaded, loaded);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn malformed_or_corrupt_dpapi_token_is_backed_up_and_not_treated_as_passwordless() {
        for bad_token in ["dpapi:v1:not-hex", "dpapi:v1:", "dpapi:v1:deadbeef"] {
            let dir = unique_temp_config_dir("dpapi-corrupt");
            let path = dir.join("client.json");
            let original_raw = serde_json::json!({
                "device_id": "victim-host-0001",
                "device_name": "Victim Host",
                "role_mode": "host_or_peer",
                "allow_incoming": true,
                "password": bad_token,
                "identity_secret": hex_encode(&[0x33; 32]),
                "server": {
                    "signaling": "victim.example:21116",
                    "cluster_key": "VictimClusterKey1"
                },
                "max_fps": 120,
                "max_bitrate_kbps": 50000,
                "direct_port": DEFAULT_DIRECT_PORT
            });
            let original_text = serde_json::to_string_pretty(&original_raw).unwrap();
            std::fs::create_dir_all(&dir).expect("create temp dir");
            std::fs::write(&path, &original_text).expect("write corrupt config");

            let (loaded, loaded_path) = load_or_create_at(Some(&path));
            assert_eq!(loaded_path, path);

            // Original file was preserved byte-for-byte as a timestamped corrupt backup.
            let backups = corrupt_backups_in(&dir);
            assert_eq!(
                backups.len(),
                1,
                "exactly one corrupt backup for {bad_token}"
            );
            let preserved = std::fs::read_to_string(&backups[0]).expect("read backup");
            assert_eq!(
                preserved, original_text,
                "backup must preserve the original file"
            );

            // A fresh valid default config replaced client.json: not passwordless, not the
            // victim config, and without the bad token.
            assert_ne!(loaded.device_id, "victim-host-0001");
            assert!(
                !loaded.is_passwordless(),
                "decryption failure must not become an empty password"
            );
            assert_eq!(loaded.password.len(), 8);
            assert_eq!(loaded.role_mode, RoleMode::ControllerOnly);
            assert!(!loaded.allow_incoming);
            let new_text = std::fs::read_to_string(&path).expect("read fresh config");
            assert!(!new_text.contains("VictimClusterKey1"));
            let new_value: serde_json::Value =
                serde_json::from_str(&new_text).expect("fresh JSON parses");
            let new_password = new_value["password"].as_str().expect("password string");
            assert_ne!(new_password, bad_token);
            assert!(
                is_dpapi_token(new_password),
                "fresh default password is saved as a DPAPI token"
            );
            let (reloaded, _) = load_or_create_at(Some(&path));
            assert_eq!(reloaded.device_id, loaded.device_id);
            assert_eq!(reloaded.password, loaded.password);
            assert!(
                corrupt_backups_in(&dir).len() == 1,
                "valid fresh config loads cleanly"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn display_profile_inherits_legacy_matching_until_overridden_for_one_device() {
        let mut cfg: AppConfig =
            serde_json::from_str(r#"{"match_client_resolution":true}"#).unwrap();
        let mut defaults = DisplayProfile {
            auto_match: true,
            launch_mode: None,
            ..Default::default()
        };
        assert_eq!(cfg.display_profile("office"), defaults);
        cfg.device_display_profiles
            .insert("office".into(), DisplayProfile::default());
        cfg.display_modes
            .entry("panel".into())
            .or_default()
            .refresh_hz = Some(144);
        defaults.monitors = cfg.display_modes.clone();
        assert_eq!(cfg.display_profile("home"), defaults);
        assert_eq!(cfg.display_profile("office"), DisplayProfile::default());
        cfg.device_display_profiles.remove("office");
        assert_eq!(cfg.display_profile("office"), defaults);
    }

    #[test]
    fn display_profiles_roundtrip_and_drop_invalid_overrides_on_load() {
        let dir = unique_temp_config_dir("display-profiles");
        let path = dir.join("client.json");
        let mut cfg = AppConfig::default();
        let mut mode = MonitorMode {
            resolution: Some([2560, 1440]),
            refresh_hz: Some(120),
            dpi_scale_percent: Some(150),
        };
        cfg.display_modes.insert("panel".into(), mode);
        cfg.display_modes
            .insert("empty".into(), MonitorMode::default());
        mode.refresh_hz = Some(75);
        mode.dpi_scale_percent = Some(50);
        cfg.device_display_profiles.insert(
            "office".into(),
            DisplayProfile {
                auto_match: true,
                monitors: BTreeMap::from([("panel".into(), mode)]),
                launch_mode: None,
            },
        );
        save(&cfg, &path).unwrap();
        let (loaded, _) = load_or_create_at(Some(&path));
        std::fs::remove_dir_all(dir).unwrap();
        cfg.display_modes.remove("empty");
        assert_eq!(
            loaded.default_display_profile(),
            cfg.default_display_profile()
        );
        let office = loaded.display_profile("office");
        assert!(office.auto_match);
        mode.dpi_scale_percent = None;
        assert_eq!(office.monitors["panel"], mode);
    }

    #[test]
    fn projection_display_mode_defaults_for_legacy_json_and_roundtrips() {
        let legacy: AppConfig = serde_json::from_str("{}").expect("legacy empty config");
        assert_eq!(
            legacy.projection_display_mode,
            ProjectionDisplayMode::NativeFullscreenSpaces
        );
        for mode in ProjectionDisplayMode::ALL {
            let mut cfg = AppConfig::default();
            cfg.projection_display_mode = mode;
            let json = serde_json::to_string(&cfg).expect("serialize config");
            let parsed: AppConfig = serde_json::from_str(&json).expect("deserialize config");
            assert_eq!(parsed.projection_display_mode, mode);
            assert!(!mode.label().is_empty());
            assert!(!mode.description().is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn saved_device_passwords_roundtrip_through_dpapi_and_never_persist_plaintext_on_windows() {
        let dir = unique_temp_config_dir("saved-device-passwords");
        let path = dir.join("client.json");
        let mut cfg = AppConfig::default();
        cfg.session_launch_mode = SessionLaunchMode::AutoFullscreen;
        cfg.favorite_devices.insert("office-pc".into());
        cfg.device_aliases
            .insert("office-pc".into(), "公司主力机".into());
        cfg.set_saved_password("office-pc", "RemoteSecret7x!".into());
        cfg.set_saved_password("empty-entry", String::new());
        cfg.mark_device_passwordless("lab-box", true);
        cfg.manual_peers.push(ManualPeer {
            device_id: "office-pc".into(),
            name: "Office".into(),
            signaling: "sig.example:21116".into(),
            direct_addr: "192.168.10.20:21121".into(),
            pinned_host_pubkey: String::new(),
        });
        assert_eq!(cfg.saved_password_for("office-pc"), Some("RemoteSecret7x!"));
        assert_eq!(cfg.saved_password_for("empty-entry"), None);
        assert!(cfg.passwordless_devices.contains("lab-box"));

        save(&cfg, &path).expect("save config with saved device password");
        let raw = std::fs::read_to_string(&path).expect("read config file");
        assert!(
            !raw.contains("RemoteSecret7x!"),
            "saved_device_passwords must never be written in plaintext on Windows"
        );
        let value: serde_json::Value = serde_json::from_str(&raw).expect("parse saved JSON");
        let token = value["saved_device_passwords"]["office-pc"]
            .as_str()
            .expect("DPAPI token present");
        assert!(is_dpapi_token(token));
        assert!(value["saved_device_passwords"].get("empty-entry").is_none());

        let (loaded, _) = load_or_create_at(Some(&path));
        assert_eq!(
            loaded.session_launch_mode,
            SessionLaunchMode::AutoFullscreen
        );
        assert!(loaded.favorite_devices.contains("office-pc"));
        assert_eq!(
            loaded.device_aliases.get("office-pc").map(String::as_str),
            Some("公司主力机")
        );
        assert_eq!(
            loaded.saved_password_for("office-pc"),
            Some("RemoteSecret7x!")
        );
        assert!(loaded.passwordless_devices.contains("lab-box"));
        assert_eq!(loaded.manual_peers[0].direct_addr, "192.168.10.20:21121");

        // Switching a device from saved password to passwordless clears its secret.
        let mut updated = loaded.clone();
        updated.mark_device_passwordless("office-pc", true);
        assert_eq!(updated.saved_password_for("office-pc"), None);
        assert!(updated.passwordless_devices.contains("office-pc"));

        // Legacy JSON missing new fields loads safely with defaults.
        let legacy: AppConfig = serde_json::from_str("{}").expect("legacy JSON");
        assert_eq!(
            legacy.session_launch_mode,
            SessionLaunchMode::WindowedImmersive
        );
        assert!(legacy.favorite_devices.is_empty());
        assert!(legacy.device_aliases.is_empty());
        assert!(legacy.saved_device_passwords.is_empty());
        assert!(legacy.passwordless_devices.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
