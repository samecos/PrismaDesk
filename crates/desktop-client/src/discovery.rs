//! Zero-configuration LAN discovery with strict asymmetric passive-operator mode.
//!
//! `prismadesk-serverd` has no device-list query and the wire protocol has no discovery frame,
//! so opted-in hosts announce themselves with a small JSON beacon over UDP broadcast on
//! `DEFAULT_LAN_DISCOVERY_PORT` (UDP 21120) carrying their direct-LAN UDP port, X25519 public
//! key for end-to-end encrypted LAN sessions, and signaling server.
//!
//! In `ControllerOnly` asymmetric operator mode (`announce == false`), `Discovery` listens
//! **passively** on `:21120` to discover controllable hosts instantly while transmitting
//! **ZERO** outbound beacons advertising the operator's machine.
//!
//! Each `Discovery` owns one background thread (`prisma-discovery`) that receives datagrams with
//! a 120 ms read timeout and broadcasts the current beacon once per second while announcing is
//! enabled (to limited broadcast, loopback and each local `/24` broadcast). Stopping or dropping
//! the value sets the stop flag and joins that thread. Beacons are unauthenticated: malformed,
//! oversized (over `MAX_BEACON_BYTES`) and self-originated datagrams are discarded, the peer
//! table is capped at `MAX_DISCOVERED_PEERS` entries and peers expiring after `PEER_TTL`.
//! The socket sets address reuse (and port reuse on Unix) so multiple instances can share port
//! 21120 on one machine.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_net::discover_local_interface_candidates;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tracing::{debug, warn};

/// Identifies a discovery datagram; bumped when the beacon layout changes incompatibly.
///
/// Receivers compare the beacon's `magic` field against this string in `Beacon::is_valid`.
pub const BEACON_MAGIC: &str = "PRISMADESK-DISCOVERY/1";
/// A peer that has not announced itself for this long is dropped from the list.
///
/// `Discovery::peers` filters entries older than this, and the background thread prunes them on
/// each announcement tick.
pub const PEER_TTL: Duration = Duration::from_secs(6);
/// Interval between outbound beacon broadcasts and peer-expiry sweeps.
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(1);
/// Largest beacon datagram accepted; larger datagrams are dropped before JSON parsing.
const MAX_BEACON_BYTES: usize = 1024;
/// Upper bound on remembered LAN peers (unauthenticated datagrams must never grow memory).
pub const MAX_DISCOVERED_PEERS: usize = 64;

/// JSON payload broadcast by a host that opted into LAN discovery.
///
/// Beacons carry only dialing information and are unauthenticated until a session is
/// established; a controller must still authenticate the host. The X25519 key lets a controller
/// start end-to-end encrypted direct-LAN sessions without a signaling server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    /// Wire format tag, compared against `BEACON_MAGIC` by `Beacon::is_valid`.
    pub magic: String,
    /// Stable device identifier; beacons with an empty id are rejected.
    pub device_id: String,
    /// Human-readable device name shown in discovery lists.
    pub device_name: String,
    /// `windows`, `macos` or another `std::env::consts::OS` value.
    pub platform: String,
    /// Version string of the announcing instance (`CARGO_PKG_VERSION`).
    pub version: String,
    /// UDP port of the host's direct-LAN listener; `0` = direct LAN connections are not accepted.
    pub direct_port: u16,
    /// Signaling endpoint (`host:port`) this instance is registered with, when it has one.
    pub signaling: Option<String>,
    /// Host's static X25519 public key so Direct-LAN sessions establish true ECDH E2EE.
    ///
    /// Absent (`None`) in legacy beacons; deserialization defaults it to `None`.
    #[serde(default)]
    pub public_key_x25519: Option<[u8; 32]>,
    /// True when the host requires the access password before accepting a session.
    pub has_password: bool,
    /// The host is already serving a session.
    pub busy: bool,
}

impl Beacon {
    /// Creates a beacon for `device_id` and `device_name` with the remaining fields unset.
    ///
    /// `magic` is set to `BEACON_MAGIC`, `platform` to the build OS and `version` to this crate's
    /// version; `direct_port` is `0`, `signaling` and `public_key_x25519` are `None`, and
    /// `has_password` and `busy` are false.
    pub fn new(device_id: String, device_name: String) -> Self {
        Self {
            magic: BEACON_MAGIC.into(),
            device_id,
            device_name,
            platform: std::env::consts::OS.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            direct_port: 0,
            signaling: None,
            public_key_x25519: None,
            has_password: false,
            busy: false,
        }
    }

    /// Returns true when `magic` matches `BEACON_MAGIC` and `device_id` is non-empty.
    pub fn is_valid(&self) -> bool {
        self.magic == BEACON_MAGIC && !self.device_id.is_empty()
    }
}

/// A recent LAN peer recorded by the discovery thread.
///
/// The beacon and source address are replaced on every valid announcement carrying the same
/// `device_id`.
#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    /// Most recent valid beacon received from this peer.
    pub beacon: Beacon,
    /// Source address of the last beacon; the LAN address to dial.
    pub addr: SocketAddr,
    /// Instant the last beacon was received, used for ordering and `PEER_TTL` expiry.
    pub last_seen: Instant,
}

impl DiscoveredPeer {
    /// Returns the address of the peer's direct-LAN host listener when it accepts connections.
    ///
    /// Returns `None` when the beacon advertises `direct_port == 0`; the IP comes from the
    /// beacon's source address and the port from the beacon.
    pub fn direct_addr(&self) -> Option<SocketAddr> {
        (self.beacon.direct_port != 0)
            .then(|| SocketAddr::new(self.addr.ip(), self.beacon.direct_port))
    }
}

/// Running announcer + passive listener. Dropping or stopping it ends the background thread.
///
/// Shared state is behind `Arc` handles to the background thread; the beacon and peer map are
/// guarded by `parking_lot::Mutex` and the flags/counter are atomics, so the accessor methods
/// are safe to call from other threads. `stop` joins the background thread and must not be
/// called from inside it.
pub struct Discovery {
    /// Latest beacon payload sent on announcements; edited through `update_beacon`.
    beacon: Arc<Mutex<Beacon>>,
    /// Recently seen peers keyed by `device_id`.
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    /// Whether the background thread transmits this instance's beacon.
    announce_enabled: Arc<AtomicBool>,
    /// Count of successfully sent announcement datagrams since startup.
    announced_packets: Arc<AtomicU64>,
    /// UDP port the discovery socket actually bound (resolved when `port` was 0).
    local_port: u16,
    /// Exit flag polled by the background thread once per loop iteration.
    stop: Arc<AtomicBool>,
    /// Handle to the background thread; taken and joined by `stop`.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Discovery {
    /// Binds the discovery port and starts announcing + listening.
    ///
    /// Convenience wrapper around `start_with_mode` with announcing enabled. Currently unused
    /// outside tests; the binary starts discovery through `start_with_mode` to select passive
    /// operator mode.
    #[allow(dead_code)]
    pub fn start(beacon: Beacon, port: u16) -> std::io::Result<Self> {
        Self::start_with_mode(beacon, port, true)
    }

    /// Binds `port` (`0` selects an ephemeral OS port) and runs LAN discovery.
    ///
    /// When `announce == false` (`RoleMode::ControllerOnly`), the thread listens passively for
    /// host beacons while broadcasting **zero** beacons for this machine. The socket enables
    /// broadcast and address reuse (plus port reuse on Unix) so several instances can bind the
    /// same port, and sets a 120 ms read timeout so the loop wakes regularly to announce and
    /// expire peers. The returned value owns the background thread named `prisma-discovery`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the UDP socket cannot be created, configured or bound, or the
    /// background thread cannot be spawned.
    pub fn start_with_mode(beacon: Beacon, port: u16, announce: bool) -> std::io::Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(Duration::from_millis(120)))?;
        socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
        let socket: std::net::UdpSocket = socket.into();
        let bound_port = socket.local_addr().map_or(port, |a| a.port());

        let beacon = Arc::new(Mutex::new(beacon));
        let peers = Arc::new(Mutex::new(HashMap::new()));
        let announce_enabled = Arc::new(AtomicBool::new(announce));
        let announced_packets = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let beacon = Arc::clone(&beacon);
            let peers = Arc::clone(&peers);
            let announce_enabled = Arc::clone(&announce_enabled);
            let announced_packets = Arc::clone(&announced_packets);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("prisma-discovery".into())
                .spawn(move || {
                    run(
                        socket,
                        bound_port,
                        beacon,
                        peers,
                        announce_enabled,
                        announced_packets,
                        stop,
                    )
                })?
        };
        Ok(Self {
            beacon,
            peers,
            announce_enabled,
            announced_packets,
            local_port: bound_port,
            stop,
            thread: Some(thread),
        })
    }

    /// Enables or disables outbound beacon broadcasts at runtime.
    ///
    /// Takes effect on the next announcement tick; a broadcast already in progress is not
    /// interrupted. Passive reception is not affected.
    pub fn set_announce_enabled(&self, enabled: bool) {
        self.announce_enabled.store(enabled, Ordering::SeqCst);
    }

    /// Returns true when this instance is actively broadcasting its own host beacon.
    pub fn is_announce_enabled(&self) -> bool {
        self.announce_enabled.load(Ordering::SeqCst)
    }

    /// Returns the total outbound announcement datagrams transmitted since startup.
    ///
    /// Only successful `send_to` calls are counted, so this stays `0` in passive operator mode.
    pub fn announced_packets(&self) -> u64 {
        self.announced_packets.load(Ordering::SeqCst)
    }

    /// Returns the local UDP port bound by the discovery listener.
    ///
    /// When `start_with_mode` was passed port `0` this is the ephemeral port chosen by the OS.
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    /// Changes what the next announcements carry (for example the direct port once it is bound).
    ///
    /// The callback runs under the beacon mutex, so it must not block or re-enter `Discovery`.
    pub fn update_beacon(&self, edit: impl FnOnce(&mut Beacon)) {
        edit(&mut self.beacon.lock());
    }

    /// Returns peers seen within `PEER_TTL`, newest announcement first, excluding this instance.
    ///
    /// Own beacons are filtered out by `device_id` in the receive loop before they enter the
    /// table, and stale entries are filtered here even if the expiry sweep has not run yet.
    pub fn peers(&self) -> Vec<DiscoveredPeer> {
        let now = Instant::now();
        let mut list: Vec<DiscoveredPeer> = self
            .peers
            .lock()
            .values()
            .filter(|p| now.duration_since(p.last_seen) <= PEER_TTL)
            .cloned()
            .collect();
        list.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        list
    }

    /// Stops the background thread and waits for it to exit; idempotent.
    ///
    /// Joining blocks until the current socket receive times out (at most the 120 ms read
    /// timeout) or an announcement pass finishes.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Background thread loop: receives beacons, updates the peer table, and broadcasts the
/// current beacon once per `ANNOUNCE_INTERVAL` while announcing is enabled.
///
/// Datagrams larger than `MAX_BEACON_BYTES`, non-UTF-8 text, invalid JSON, beacons failing
/// `Beacon::is_valid` and beacons carrying this instance's own `device_id` are ignored. Receive
/// timeouts are expected and just advance to the announcement check; other socket errors are
/// logged and back off briefly so a broken socket cannot spin the loop. Exits once `stop` is set.
fn run(
    socket: std::net::UdpSocket,
    port: u16,
    beacon: Arc<Mutex<Beacon>>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    announce_enabled: Arc<AtomicBool>,
    announced_packets: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    let targets = broadcast_targets(port);
    // Read into a buffer larger than `MAX_BEACON_BYTES` so oversized LAN datagrams are detected and
    // dropped instead of being silently truncated into a parse attempt.
    let mut buf = [0u8; MAX_BEACON_BYTES * 4];
    let mut next_announce = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                // Hard-cap untrusted LAN datagrams: reject oversized frames before parsing.
                if n > MAX_BEACON_BYTES {
                    continue;
                }
                if let Ok(text) = std::str::from_utf8(&buf[..n])
                    && let Ok(seen) = serde_json::from_str::<Beacon>(text)
                    && seen.is_valid()
                    && seen.device_id != beacon.lock().device_id
                {
                    let mut guard = peers.lock();
                    // Bound the peer table so a LAN attacker cannot grow memory with forged ids.
                    if guard.len() >= MAX_DISCOVERED_PEERS && !guard.contains_key(&seen.device_id) {
                        // Evict the stalest entry instead of accepting unbounded new identities.
                        if let Some(oldest) = guard
                            .iter()
                            .min_by_key(|(_, p)| p.last_seen)
                            .map(|(k, _)| k.clone())
                        {
                            guard.remove(&oldest);
                        }
                    }
                    let entry =
                        guard
                            .entry(seen.device_id.clone())
                            .or_insert_with(|| DiscoveredPeer {
                                beacon: seen.clone(),
                                addr: src,
                                last_seen: Instant::now(),
                            });
                    entry.beacon = seen;
                    entry.addr = src;
                    entry.last_seen = Instant::now();
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(err) => {
                warn!("discovery socket error: {err}");
                // Back off so a persistent socket error does not spin this thread.
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        if Instant::now() >= next_announce {
            next_announce = Instant::now() + ANNOUNCE_INTERVAL;
            if announce_enabled.load(Ordering::SeqCst) {
                let payload = match serde_json::to_vec(&*beacon.lock()) {
                    Ok(p) => p,
                    Err(err) => {
                        warn!("cannot encode discovery beacon: {err}");
                        continue;
                    }
                };
                for target in &targets {
                    match socket.send_to(&payload, target) {
                        Ok(_) => {
                            announced_packets.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(err) => {
                            debug!(%target, "discovery announce failed: {err}");
                        }
                    }
                }
            }
            peers
                .lock()
                .retain(|_, p| Instant::now().duration_since(p.last_seen) <= PEER_TTL);
        }
    }
}

/// Builds the addresses an announcement is sent to.
///
/// Always includes limited broadcast (`255.255.255.255`) and loopback (`127.0.0.1`, so two
/// instances on one machine find each other), plus the `/24` directed broadcast of every local
/// non-loopback IPv4 interface reported by `discover_local_interface_candidates`, deduplicated.
/// All targets use `port`.
fn broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = vec![
        SocketAddr::new(Ipv4Addr::BROADCAST.into(), port),
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
    ];
    for candidate in discover_local_interface_candidates(port) {
        if let SocketAddr::V4(v4) = candidate.addr {
            let [a, b, c, _] = v4.ip().octets();
            if !v4.ip().is_loopback() {
                let target = SocketAddr::new(Ipv4Addr::new(a, b, c, 255).into(), port);
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use prismadesk_proto::DEFAULT_LAN_DISCOVERY_PORT;

    #[test]
    fn beacon_roundtrips_with_x25519_pubkey_and_accepts_legacy_beacons() {
        let mut beacon = Beacon::new("dev-1".into(), "Desk".into());
        beacon.direct_port = 21121;
        beacon.signaling = Some("prisma.lan:21116".into());
        beacon.public_key_x25519 = Some([0xAB; 32]);
        let text = serde_json::to_string(&beacon).unwrap();
        let parsed: Beacon = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, beacon);
        assert_eq!(parsed.public_key_x25519, Some([0xAB; 32]));
        assert!(parsed.is_valid());
        assert!(
            !Beacon {
                magic: "other".into(),
                ..parsed
            }
            .is_valid()
        );

        // Legacy beacon JSON without `public_key_x25519` still parses with `None`.
        let legacy_json = r#"{"magic":"PRISMADESK-DISCOVERY/1","device_id":"old-host","device_name":"Old","platform":"windows","version":"0.1.0","direct_port":21121,"signaling":null,"has_password":true,"busy":false}"#;
        let legacy: Beacon = serde_json::from_str(legacy_json).unwrap();
        assert!(legacy.is_valid());
        assert_eq!(legacy.public_key_x25519, None);
    }

    #[test]
    fn passive_discovery_receives_host_beacons_with_x25519_pubkey_and_transmits_zero_beacons() {
        let operator_beacon = Beacon::new("operator-workstation".into(), "Matrix Operator".into());
        let mut passive =
            Discovery::start_with_mode(operator_beacon, 0, false).expect("bind passive discovery");
        assert!(!passive.is_announce_enabled());
        assert_eq!(passive.announced_packets(), 0);
        let listen_port = passive.local_port();
        assert_ne!(listen_port, 0);

        // Simulated remote host sends a LAN beacon carrying its X25519 public key.
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind sender");
        let mut host_beacon = Beacon::new("rtx5070ti-host".into(), "RTX 5070 Ti Host".into());
        host_beacon.direct_port = 21121;
        host_beacon.has_password = true;
        host_beacon.public_key_x25519 = Some([0x5A; 32]);
        let payload = serde_json::to_vec(&host_beacon).unwrap();
        sender
            .send_to(&payload, SocketAddr::new(Ipv4Addr::LOCALHOST.into(), listen_port))
            .expect("send host beacon");

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut found = None;
        while Instant::now() < deadline {
            let peers = passive.peers();
            if let Some(peer) = peers.first() {
                found = Some(peer.clone());
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let peer = found.expect("passive operator discovery must receive host beacon");
        assert_eq!(peer.beacon.device_id, "rtx5070ti-host");
        assert_eq!(peer.beacon.direct_port, 21121);
        assert_eq!(peer.beacon.public_key_x25519, Some([0x5A; 32]));

        // Wait across more than a full ANNOUNCE_INTERVAL (1.1s) to prove passive mode emits 0 datagrams.
        std::thread::sleep(Duration::from_millis(1150));
        assert_eq!(
            passive.announced_packets(),
            0,
            "ControllerOnly passive discovery must transmit ZERO outbound beacons"
        );
        passive.stop();
    }

    #[test]
    fn direct_addr_needs_a_nonzero_port() {
        let peer = DiscoveredPeer {
            beacon: Beacon::new("dev-2".into(), "Mac".into()),
            addr: "192.168.1.20:21120".parse().unwrap(),
            last_seen: Instant::now(),
        };
        assert!(peer.direct_addr().is_none());
        let mut open = peer.clone();
        open.beacon.direct_port = 21121;
        assert_eq!(
            open.direct_addr().unwrap(),
            "192.168.1.20:21121".parse::<SocketAddr>().unwrap()
        );
    }

    #[test]
    fn broadcast_targets_always_include_broadcast_and_loopback() {
        let targets = broadcast_targets(DEFAULT_LAN_DISCOVERY_PORT);
        assert!(targets.contains(&SocketAddr::new(
            Ipv4Addr::BROADCAST.into(),
            DEFAULT_LAN_DISCOVERY_PORT
        )));
        assert!(targets.contains(&SocketAddr::new(
            Ipv4Addr::LOCALHOST.into(),
            DEFAULT_LAN_DISCOVERY_PORT
        )));
    }
}
