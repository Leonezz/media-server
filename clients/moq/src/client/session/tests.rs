//! Observe the peer's close, independently of the client's return value.
use std::time::Duration;

use moq_server::{cert::build_quic_server_config, config::MoqServerConfig};
use quinn_proto::{ConnectionError, DatagramEvent, Endpoint, EndpointConfig, Event};
use tokio::sync::mpsc;

use super::*;

#[tokio::test]
async fn publication_timeout_closes_quic_while_waiting_for_setup() {
    let (server, resolver) = build_quic_server_config(&MoqServerConfig::default())
        .await
        .unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let url = format!("moqt://{address}/moq/live/setup");
    let client = MoqClient::new(MoqClientConfig {
        setup_timeout: Duration::from_secs(1),
        ..MoqClientConfig::default()
            .with_pinned_sha256_hashes(resolver.hashes_handle().current_sha256_hashes())
    });
    let (_tx, rx) = mpsc::channel(1);

    // Complete QUIC and acknowledge transport packets, withholding MOQT SETUP.
    let peer = async {
        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(server)),
            true,
            None,
        );
        let mut rx = vec![0; DATAGRAM_CAPACITY];
        let mut tx = Vec::with_capacity(DATAGRAM_CAPACITY);
        let mut connection = None;
        let mut established = false;
        loop {
            let (len, source) = socket.recv_from(&mut rx).await.unwrap();
            let now = clock_now();
            tx.clear();
            match endpoint.handle(
                now,
                source,
                Some(address.ip()),
                None,
                BytesMut::from(&rx[..len]),
                &mut tx,
            ) {
                Some(DatagramEvent::NewConnection(incoming)) => {
                    connection = Some(endpoint.accept(incoming, now, &mut tx, None).unwrap());
                }
                Some(DatagramEvent::ConnectionEvent(handle, event)) => {
                    let (active, peer) = connection.as_mut().unwrap();
                    assert_eq!(handle, *active);
                    peer.handle_event(event);
                }
                _ => continue,
            }
            let (handle, peer) = connection.as_mut().unwrap();
            while let Some(event) = peer.poll_endpoint_events() {
                if let Some(reply) = endpoint.handle_event(*handle, event) {
                    peer.handle_event(reply);
                }
            }
            while let Some(event) = peer.poll() {
                match event {
                    Event::Connected => established = true,
                    Event::ConnectionLost { reason } => {
                        assert!(established, "expected an established QUIC session");
                        assert!(
                            matches!(reason, ConnectionError::ApplicationClosed(_)),
                            "{reason:?}"
                        );
                        return;
                    }
                    _ => {}
                }
            }
            tx.clear();
            while let Some(packet) = peer.poll_transmit(clock_now(), 1, &mut tx) {
                socket
                    .send_to(&tx[..packet.size], packet.destination)
                    .await
                    .unwrap();
                tx.clear();
            }
        }
    };
    let (result, ()) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(client.push(&url, rx, None), peer)
    })
    .await
    .expect("client must send CONNECTION_CLOSE on a setup timeout");
    assert!(
        matches!(result, Err(MoqClientError::Timeout("publish setup"))),
        "{result:?}"
    );
}
