//! Persistent client settings: device identity, asymmetric role mode, access password,
//! signaling server, media targets and peers.
//!
//! `AppConfig` is stored as pretty-printed JSON in `client.json` under the per-user config
//! directory resolved by `config_path`: the `APPDATA` folder's `PrismaDesk` subfolder on
//! Windows, `~/Library/Application Support/PrismaDesk` on macOS, and
//! `$XDG_CONFIG_HOME/prismadesk` (or `~/.config/prismadesk`) elsewhere.
//! `load_or_create_at` is the main entry point: it loads an existing file, repairs blanks and
//! clamps out-of-range media limits, backs up unparsable files instead of overwriting them, and
//! creates a default file on first run. `save` writes the current settings back.
//!
//! Unknown JSON fields are ignored by serde, and because the struct is tagged with
//! `#[serde(default)]` any missing field falls back to the value produced by
//! `AppConfig::default`. The file holds secrets — the access password, the X25519
//! `identity_secret` and the `cluster_key` — so its contents must never be logged, committed
//! or copied into command history. The default role is `RoleMode::ControllerOnly`: even if the
//! file says `allow_incoming = true`, loading forces it back to `false` for that role.

use std::path::PathBuf;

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
/// Maximum supported video bitrate per track (kbps) for multi-4K @ 160Hz 4:4:4 / Lossless.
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

/// A peer that is not on the local network, reached through a signaling server by device id.
///
/// Entries are stored in [`AppConfig::manual_peers`] and saved to `client.json`; all three
/// fields must be present when a peer object is deserialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualPeer {
    /// Host-side device id the peer registered with its signaling server.
    pub device_id: String,
    /// Display name shown to the operator for this peer.
    pub name: String,
    /// `host:port` of the signaling server the peer is registered with; empty = my own server.
    pub signaling: String,
}

/// Desktop client configuration persisted to `client.json`.
///
/// Missing JSON fields deserialize from [`AppConfig::default`] because of `#[serde(default)]`,
/// and unknown fields are ignored. [`load_or_create_at`] additionally fills blank identity
/// fields, clamps the media limits and re-applies the role invariant before returning the config.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    pub password: String,
    /// X25519 identity secret as 64 hex characters (32 bytes). Persisted so the device keeps one
    /// identity across restarts.
    ///
    /// A blank value is replaced with a fresh random secret on load. Invalid hex is not repaired
    /// on load; [`Self::identity`] then falls back to an ephemeral generated identity.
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
    /// Request host display resolution & refresh rate matching upon connection.
    pub match_client_resolution: bool,
    /// Stream and render all remote monitors simultaneously in the Multi-Screen Wall by default.
    pub multi_screen_all_at_once: bool,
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
            multi_screen_all_at_once: true,
            quality: "444".into(),
            max_fps: 160,
            max_bitrate_kbps: 120_000,
            direct_port: DEFAULT_DIRECT_PORT,
            ffmpeg: String::new(),
        }
    }
}

impl AppConfig {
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
/// When the file parses, the returned config is repaired in memory but not written back: a blank
/// `device_id` is replaced with a fresh default id, a blank `identity_secret` with a random
/// 32-byte hex secret, `max_fps` and `max_bitrate_kbps` are clamped to the supported ranges,
/// and `allow_incoming` is forced to `false` when `role_mode` is `RoleMode::ControllerOnly`.
///
/// When the file exists but cannot be parsed, it is renamed to a sibling with a timestamped
/// extension (`client.corrupt-<unix-seconds>.json`) so the original is preserved; a message is
/// printed to stderr if the rename succeeds. A new default config is then saved and returned. The
/// same default-and-save path runs when the file is missing or unreadable; save failures are
/// ignored.
pub fn load_or_create_at(override_path: Option<&std::path::Path>) -> (AppConfig, PathBuf) {
    let path = override_path.map(PathBuf::from).unwrap_or_else(config_path);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(mut cfg) = serde_json::from_str::<AppConfig>(&raw) {
            if cfg.device_id.trim().is_empty() {
                cfg.device_id = AppConfig::default().device_id;
            }
            if cfg.identity_secret.trim().is_empty() {
                cfg.identity_secret = hex_encode(&rand::random::<[u8; 32]>());
            }
            cfg.max_fps = cfg.max_fps.clamp(MIN_SUPPORTED_FPS, MAX_SUPPORTED_FPS);
            cfg.max_bitrate_kbps = cfg
                .max_bitrate_kbps
                .clamp(MIN_SUPPORTED_BITRATE_KBPS, MAX_SUPPORTED_BITRATE_KBPS);
            if cfg.role_mode == RoleMode::ControllerOnly {
                cfg.allow_incoming = false;
            }
            return (cfg, path);
        }
        // An existing but unparsable config must NEVER be silently destroyed: preserve it as a
        // timestamped `.corrupt` backup and continue with secure defaults in memory.
        let backup = path.with_extension(format!(
            "corrupt-{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        ));
        if std::fs::rename(&path, &backup).is_ok() {
            eprintln!(
                "PrismaDesk: config {} could not be parsed; original preserved as {}",
                path.display(),
                backup.display()
            );
        }
    }
    let cfg = AppConfig::default();
    let _ = save(&cfg, &path);
    (cfg, path)
}

/// Writes `cfg` to `path` as pretty-printed JSON, creating parent directories when needed.
///
/// The file is overwritten in place (not atomically). Returns `Err` with a message naming the
/// failing path on I/O errors, or the serializer error text on serialization failures.
pub fn save(cfg: &AppConfig, path: &std::path::Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| format!("write {}: {e}", path.display()))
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
        assert_ne!(cfg.password, cfg2.password, "passwords must be randomly generated");
    }

    #[test]
    fn empty_password_means_passwordless_access_and_survives_save_load() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.is_passwordless());
        cfg.set_passwordless(true);
        assert!(cfg.password.is_empty());
        assert!(cfg.is_passwordless());
        assert!(cfg.host_password().is_none(), "empty password must disable the password check");
        cfg.set_passwordless(false);
        assert!(!cfg.is_passwordless());
        assert_eq!(cfg.password.len(), 8);
        assert!(cfg.host_password().is_some());

        // An explicitly saved empty password must load back as passwordless, never regenerated.
        let mut open = AppConfig::default();
        open.set_passwordless(true);
        let dir = std::env::temp_dir().join(format!(
            "prismadesk-config-test-{}",
            std::process::id()
        ));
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
        assert_eq!(cluster.relay_nodes[0].udp_endpoint, "prisma.example.com:21119");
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
}
