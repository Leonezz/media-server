//! RFC 4571 framing and the lifetime of one inbound ICE-TCP connection.
use std::{future::pending, net::SocketAddr, time::Duration};

use futures::{SinkExt, StreamExt};
use server_utils::tcp::TcpAcceptor;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::mpsc,
    time,
};
use tokio_util::{bytes::Bytes, codec::Framed};
use wire_codec::rfc4571::Rfc4571Framed;
use yams_diagnostics::{Diagnostic, log_failure, reason};

use crate::{session::IncomingPacket, transport::TransportId};

const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_FIRST_PACKET_TIMEOUT: Duration = Duration::from_secs(5);
const TCP_OUTBOUND_QUEUE_CAP: usize = 256;

pub(super) enum TcpMuxEvent {
    Packet(IncomingPacket),
    Closed(u64),
}

pub(super) async fn accept_tcp_opt(
    listener: Option<&mut TcpAcceptor>,
) -> std::io::Result<(TcpStream, SocketAddr)> {
    match listener {
        Some(l) => l.accept().await,
        None => pending().await,
    }
}

pub(super) async fn ice_tcp_connection(
    conn_id: u64,
    stream: TcpStream,
    peer_addr: SocketAddr,
    mux_tx: mpsc::Sender<TcpMuxEvent>,
) {
    drive_connection(conn_id, stream, peer_addr, mux_tx, TCP_WRITE_TIMEOUT).await;
}

async fn drive_connection(
    conn_id: u64,
    stream: impl AsyncRead + AsyncWrite + Unpin,
    peer_addr: SocketAddr,
    mux_tx: mpsc::Sender<TcpMuxEvent>,
    write_timeout: Duration,
) {
    let mut framed = Framed::new(
        stream,
        Rfc4571Framed::new(webrtc_formats::ICE_TCP_MAX_FRAME_LEN),
    );
    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(TCP_OUTBOUND_QUEUE_CAP);

    // Enforce 5-second initial frame deadline to prevent unauthenticated slowloris sockets.
    let deadline = time::Instant::now() + TCP_FIRST_PACKET_TIMEOUT;
    let first_frame = loop {
        match time::timeout_at(deadline, framed.next()).await {
            Ok(Some(Ok(frame))) if frame.is_empty() => tokio::task::yield_now().await,
            Ok(Some(Ok(frame))) => break frame,
            Ok(None) => return,
            Ok(Some(Err(error))) => {
                log_failure!(
                    DEBUG,
                    "webrtc.tcp.first_frame",
                    &error,
                    error.diagnostic_or("webrtc.tcp"),
                    "Invalid initial TCP frame",
                    connection_id = conn_id
                );
                return;
            }
            Err(error) => {
                log_failure!(
                    DEBUG,
                    "webrtc.tcp.first_frame",
                    &error,
                    reason!("webrtc.tcp_timeout"),
                    "Timed out waiting for first packet",
                    connection_id = conn_id
                );
                return;
            }
        }
        if time::Instant::now() >= deadline {
            tracing::debug!(
                operation = "webrtc.tcp.first_frame",
                code = "webrtc.tcp_timeout",
                conn_id,
                "Only empty frames before first packet deadline"
            );
            return;
        }
    };

    if mux_tx
        .send(TcpMuxEvent::Packet(IncomingPacket {
            transport_id: TransportId::Tcp(conn_id),
            src_addr: peer_addr,
            tcp_tx: Some(out_tx),
            data: first_frame.to_vec(),
        }))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            inbound = framed.next() => {
                match inbound {
                    Some(Ok(frame)) if frame.is_empty() => tokio::task::yield_now().await,
                    Some(Ok(frame)) => {
                        if mux_tx
                            .send(TcpMuxEvent::Packet(IncomingPacket {
                                transport_id: TransportId::Tcp(conn_id),
                                src_addr: peer_addr,
                                tcp_tx: None,
                                data: frame.to_vec(),
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(Err(error)) => {
                        log_failure!(DEBUG, "webrtc.tcp.read", &error, error.diagnostic_or("webrtc.tcp"),
                            "TCP frame read failed", connection_id = conn_id);
                        break;
                    }
                    None => break,
                }
            }
            outbound = out_rx.recv() => {
                let Some(bytes) = outbound else { break };
                // A timed-out send can leave a partial RFC 4571 frame on the
                // wire. Close this connection, never retry the frame.
                let len = bytes.len();
                match time::timeout(write_timeout, framed.send(bytes)).await {
                    Ok(Ok(())) if !out_rx.is_closed() => {}
                    Ok(Ok(())) => break,
                    Ok(Err(error)) => {
                        log_failure!(DEBUG, "webrtc.tcp.write", &error, error.diagnostic_or("webrtc.tcp"),
                            "TCP frame write failed", connection_id = conn_id, bytes = len);
                        break;
                    }
                    Err(error) => {
                        log_failure!(DEBUG, "webrtc.tcp.write", &error, reason!("transport_write_timeout"),
                            "TCP frame write timed out", connection_id = conn_id, bytes = len);
                        break;
                    }
                }
            }
        }
    }

    // Release the socket even if the dispatcher is busy processing another peer.
    drop(framed);
    drop(out_rx);
    // Dispatcher shutdown discards all routes, so no acknowledgement is then needed.
    drop(mux_tx.send(TcpMuxEvent::Closed(conn_id)).await);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[tokio::test]
    async fn stalled_write_releases_socket_after_session_deletion() {
        time::timeout(Duration::from_secs(2), async {
            // The peer consumes the length prefix only. A three-byte buffer
            // makes it impossible to finish the rest of the frame.
            let (mut peer, socket) = duplex(3);
            let (tx, mut rx) = mpsc::channel(1);
            let task = tokio::spawn(drive_connection(
                42,
                socket,
                "127.0.0.1:4321".parse().unwrap(),
                tx,
                Duration::from_millis(50),
            ));
            peer.write_all(&[0, 1, 0x01]).await.unwrap();
            let Some(TcpMuxEvent::Packet(packet)) = rx.recv().await else {
                panic!("missing first frame")
            };
            let outbound = packet.tcp_tx.unwrap();
            outbound
                .send(Bytes::from_static(&[0xab; 100]))
                .await
                .unwrap();
            assert_eq!(peer.read_u16().await.unwrap(), 100);
            drop(outbound);
            assert!(matches!(rx.recv().await, Some(TcpMuxEvent::Closed(42))));
            task.await.unwrap();
            let mut remainder = Vec::new();
            peer.read_to_end(&mut remainder).await.unwrap();
            assert!(remainder.len() < 100);
        })
        .await
        .expect("stalled ICE-TCP writer retained the session socket");
    }
}
