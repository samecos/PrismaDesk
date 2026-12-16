//! Dual-port UDP STUN responder.
//!
//! Two independent UDP sockets (default `:21117` and `:21118`) answer
//! [`prismadesk_proto::StunProbeMessage::BindingRequest`] with the reflexive `SocketAddr` observed
//! by the server. Probing both ports from the *same* client socket is what lets
//! [`prismadesk_net::probe_nat_and_reflexive_candidates`] classify `OpenInternet` / cone NAT /
//! `Symmetric { port_stride }` without any third-party STUN service.
//!
//! The responder is stateless and unauthenticated: it keeps no per-client state, reuses a
//! single receive buffer, and replies only to `BindingRequest` frames. Other
//! [`prismadesk_proto::StunProbeMessage`] variants (peer-to-peer punch probes) and non-STUN
//! datagrams are ignored so that a relay or peer probe reaching this port cannot elicit a
//! response. Each socket is driven by its own [`crate::stun::run_stun_responder`] task and
//! stops when the shutdown watch flips to `true` or its sender is dropped. Works on every
//! platform supported by Tokio UDP sockets.

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, warn};

use prismadesk_net::{decode_stun_datagram, encode_stun_datagram};
use prismadesk_proto::StunProbeMessage;

/// Maximum inbound STUN datagram size (a `BindingRequest` is ~60 bytes; stay generous).
///
/// The receive buffer is allocated once per responder task and reused for every datagram.
/// Larger datagrams are truncated by `recv_from`; whatever prefix remains is decoded, and
/// undecodable input is dropped like any other non-STUN datagram.
const MAX_STUN_DATAGRAM: usize = 2048;

/// Runs a STUN responder until `shutdown` flips to `true` (or the sender is dropped).
///
/// Every `BindingRequest` is answered **immediately** with a freshly encoded `BindingResponse`
/// carrying `mapped_addr = <observed source address>` and `server_port = <port of this socket>`,
/// which is what allows the client to compute the symmetric-NAT port stride between the two
/// server ports.
/// The `transaction_id` is echoed unchanged so the client can correlate the reply with its probe.
///
/// Malformed datagrams, decode failures and non-[`StunProbeMessage::BindingRequest`] probes are
/// logged at debug level and dropped; socket I/O errors are logged and the loop continues.
///
/// `server_port` must be the port this socket is actually bound to (normally
/// `socket.local_addr()?.port()`) because it is reported verbatim to the client.
pub async fn run_stun_responder(
    socket: UdpSocket,
    server_port: u16,
    mut shutdown: watch::Receiver<bool>,
) {
    // Single reusable receive buffer: the responder keeps no per-client state between datagrams.
    let mut buf = vec![0u8; MAX_STUN_DATAGRAM];
    loop {
        tokio::select! {
            // `changed()` errors once the sender is dropped, which is treated as a shutdown signal
            // too.
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    debug!(server_port, "STUN responder shutting down");
                    return;
                }
            }
            received = socket.recv_from(&mut buf) => {
                let (len, src) = match received {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(server_port, error = %err, "STUN recv_from failed");
                        continue;
                    }
                };

                let probe = match decode_stun_datagram(&buf[..len]) {
                    Ok(probe) => probe,
                    Err(err) => {
                        debug!(server_port, %src, error = %err, "ignoring non-STUN datagram");
                        continue;
                    }
                };

                match probe {
                    StunProbeMessage::BindingRequest { transaction_id, .. } => {
                        let response = StunProbeMessage::BindingResponse {
                            transaction_id,
                            mapped_addr: src,
                            server_port,
                        };
                        match encode_stun_datagram(&response) {
                            Ok(datagram) => {
                                if let Err(err) = socket.send_to(&datagram, src).await {
                                    warn!(server_port, %src, error = %err, "STUN reply failed");
                                }
                            }
                            Err(err) => {
                                warn!(server_port, error = %err, "failed to encode STUN response");
                            }
                        }
                    }
                    // Peer-to-peer hole-punch probes must never reach a STUN port; ignore them.
                    other => {
                        debug!(server_port, %src, ?other, "ignoring non-binding STUN probe");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn binding_request_is_answered_with_observed_source() {
        let server = UdpSocket::bind("127.0.0.1:0").await.expect("bind server");
        let server_port = server.local_addr().expect("addr").port();
        let (tx, rx) = watch::channel(false);
        let handle = tokio::spawn(run_stun_responder(server, server_port, rx));

        let client = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
        let request = encode_stun_datagram(&StunProbeMessage::BindingRequest {
            transaction_id: 0xABCD_1234,
            device_id: "unit-test".into(),
        })
        .expect("encode");
        client
            .send_to(&request, ("127.0.0.1", server_port))
            .await
            .expect("send");

        let mut buf = [0u8; 512];
        let (len, _from) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
            .await
            .expect("response in time")
            .expect("recv");
        match decode_stun_datagram(&buf[..len]).expect("decode") {
            StunProbeMessage::BindingResponse {
                transaction_id,
                mapped_addr,
                server_port: answered_port,
            } => {
                assert_eq!(transaction_id, 0xABCD_1234);
                assert_eq!(mapped_addr, client.local_addr().expect("client addr"));
                assert_eq!(answered_port, server_port);
            }
            other => panic!("unexpected STUN reply: {other:?}"),
        }

        let _ = tx.send(true);
        handle.await.expect("responder task");
    }
}
