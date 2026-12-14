//! Zero-configuration LAN discovery.
//!
//! `prismadesk-serverd` has no device-list query and the wire protocol has no discovery frame,
//! so every client announces itself with a small JSON beacon over UDP broadcast on
//! [`DEFAULT_LAN_DISCOVERY_PORT`] and collects the beacons of the others. The beacon carries the
//! host's direct-LAN UDP port and the signaling server it is registered with, which is everything
//! a peer needs to open a session.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use prismadesk_net::discover_local_interface_candidates;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use tracing::{debug, warn};

/// Identifies a discovery datagram; bumped when the beacon layout changes.
pub const BEACON_MAGIC: &str = "PRISMADESK-DISCOVERY/1";
/// A peer that has not announced itself for this long is dropped from the list.
pub const PEER_TTL: Duration = Duration::from_secs(6);
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(1);
const MAX_BEACON_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Beacon {
    pub magic: String,
    pub device_id: String,
    pub device_name: String,
    /// `windows`, `macos` or another `std::env::consts::OS` value.
    pub platform: String,
    pub version: String,
    /// UDP port of the host's direct-LAN listener; `0` = direct LAN connections are not accepted.
    pub direct_port: u16,
    /// Signaling endpoint (`host:port`) this instance is registered with, when it has one.
    pub signaling: Option<String>,
    pub has_password: bool,
    /// The host is already serving a session.
    pub busy: bool,
}

impl Beacon {
    pub fn new(device_id: String, device_name: String) -> Self {
        Self {
            magic: BEACON_MAGIC.into(),
            device_id,
            device_name,
            platform: std::env::consts::OS.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            direct_port: 0,
            signaling: None,
            has_password: false,
            busy: false,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.magic == BEACON_MAGIC && !self.device_id.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub beacon: Beacon,
    /// Source address of the last beacon; the LAN address to dial.
    pub addr: SocketAddr,
    pub last_seen: Instant,
}

impl DiscoveredPeer {
    /// Address of the peer's direct-LAN host listener, when it accepts direct connections.
    pub fn direct_addr(&self) -> Option<SocketAddr> {
        (self.beacon.direct_port != 0).then(|| SocketAddr::new(self.addr.ip(), self.beacon.direct_port))
    }
}

/// Running announcer + listener. Dropping or stopping it ends the background thread.
pub struct Discovery {
    beacon: Arc<Mutex<Beacon>>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Discovery {
    /// Binds the discovery port and starts announcing. Fails when the port cannot be bound.
    pub fn start(beacon: Beacon, port: u16) -> std::io::Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        socket.set_broadcast(true)?;
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
        let socket: std::net::UdpSocket = socket.into();

        let beacon = Arc::new(Mutex::new(beacon));
        let peers = Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let beacon = Arc::clone(&beacon);
            let peers = Arc::clone(&peers);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("prisma-discovery".into())
                .spawn(move || run(socket, port, beacon, peers, stop))?
        };
        Ok(Self {
            beacon,
            peers,
            stop,
            thread: Some(thread),
        })
    }

    /// Changes what the next announcements carry (for example the direct port once it is bound).
    pub fn update_beacon(&self, edit: impl FnOnce(&mut Beacon)) {
        edit(&mut self.beacon.lock());
    }

    /// Peers seen recently, newest announcement first, without this instance itself.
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

fn run(
    socket: std::net::UdpSocket,
    port: u16,
    beacon: Arc<Mutex<Beacon>>,
    peers: Arc<Mutex<HashMap<String, DiscoveredPeer>>>,
    stop: Arc<AtomicBool>,
) {
    let targets = broadcast_targets(port);
    let mut buf = [0u8; MAX_BEACON_BYTES];
    let mut next_announce = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Ok(text) = std::str::from_utf8(&buf[..n])
                    && let Ok(seen) = serde_json::from_str::<Beacon>(text)
                    && seen.is_valid()
                    && seen.device_id != beacon.lock().device_id
                {
                    let mut guard = peers.lock();
                    let entry = guard.entry(seen.device_id.clone()).or_insert_with(|| DiscoveredPeer {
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
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        if Instant::now() >= next_announce {
            next_announce = Instant::now() + ANNOUNCE_INTERVAL;
            let payload = match serde_json::to_vec(&*beacon.lock()) {
                Ok(p) => p,
                Err(err) => {
                    warn!("cannot encode discovery beacon: {err}");
                    continue;
                }
            };
            for target in &targets {
                if let Err(err) = socket.send_to(&payload, target) {
                    debug!(%target, "discovery announce failed: {err}");
                }
            }
            peers.lock().retain(|_, p| Instant::now().duration_since(p.last_seen) <= PEER_TTL);
        }
    }
}

/// Addresses an announcement is sent to: limited broadcast, loopback (so two instances on one
/// machine find each other) and the `/24` broadcast of every local IPv4 interface.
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
    fn beacon_roundtrips_and_rejects_other_magic() {
        let mut beacon = Beacon::new("dev-1".into(), "Desk".into());
        beacon.direct_port = 21121;
        beacon.signaling = Some("prisma.lan:21116".into());
        let text = serde_json::to_string(&beacon).unwrap();
        let parsed: Beacon = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, beacon);
        assert!(parsed.is_valid());
        assert!(!Beacon { magic: "other".into(), ..parsed }.is_valid());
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
        assert!(targets.contains(&SocketAddr::new(Ipv4Addr::BROADCAST.into(), DEFAULT_LAN_DISCOVERY_PORT)));
        assert!(targets.contains(&SocketAddr::new(Ipv4Addr::LOCALHOST.into(), DEFAULT_LAN_DISCOVERY_PORT)));
    }
}
