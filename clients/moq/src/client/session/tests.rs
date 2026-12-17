//! Observe the peer's close, independently of the client's return value.
use std::time::Duration;

use moq_formats::primitives::Location;
use moq_server::{cert::build_quic_server_config, config::MoqServerConfig};
use quinn_proto::{ConnectionError, DatagramEvent, Endpoint, EndpointConfig, Event};
use tokio::sync::mpsc;

use super::*;

#[tokio::test]
async fn publication_timeout_closes_quic_while_waiting_for_setup() {
    assert_setup_timeout("publish setup", async |client, url| {
        let (_tx, rx) = mpsc::channel(1);
        client.push(url, rx, None).await
    })
    .await;
}

#[tokio::test]
async fn subscription_timeout_closes_quic_while_waiting_for_setup() {
    assert_setup_timeout("subscribe setup", async |client, url| {
        let (tx, _rx) = mpsc::channel(1);
        client.pull(url, tx, None).await
    })
    .await;
}

#[tokio::test]
async fn fetch_timeout_closes_quic_while_waiting_for_setup() {
    assert_setup_timeout("fetch setup", async |client, url| {
        client
            .fetch(url, "video", Location::ZERO, Location::ZERO)
            .await
            .map(drop)
    })
    .await;
}

async fn assert_setup_timeout(
    stage: &'static str,
    request: impl AsyncFnOnce(&MoqClient, &str) -> MoqClientResult<()>,
) {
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
                        let ConnectionError::ApplicationClosed(close) = reason else {
                            panic!("expected a QUIC application close, got {reason:?}");
                        };
                        return close.reason;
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
    let (result, close_reason) = time::timeout(Duration::from_secs(5), async {
        tokio::join!(request(&client, &url), peer)
    })
    .await
    .expect("client must send CONNECTION_CLOSE on a setup timeout");
    assert!(
        matches!(result, Err(MoqClientError::Timeout(name)) if name == stage),
        "{result:?}"
    );
    assert_eq!(close_reason.as_ref(), b"client timeout");
}

#[tokio::test]
async fn push_and_fetch_timeout_at_setup_deadline_when_server_sends_setup_but_withholds_admission()
{
    use moq_formats::{
        primitives::RequestId,
        transport::{
            messages::{ControlStreamMessage, SetupMessage},
            params::SetupOption,
        },
    };
    use quinn_proto::Dir;
    use wire_codec::WireEncode;

    for (stage, is_fetch) in [("publish setup", false), ("fetch setup", true)] {
        let (server, resolver) = build_quic_server_config(&MoqServerConfig::default())
            .await
            .unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let url = format!("moqt://{address}/moq/live/admit");
        let client = MoqClient::new(MoqClientConfig {
            setup_timeout: Duration::from_millis(600),
            publish_mode: crate::engine::MoqPublishMode::PublishNamespace,
            ..MoqClientConfig::default()
                .with_pinned_sha256_hashes(resolver.hashes_handle().current_sha256_hashes())
        });

        // Peer replies with SERVER_SETUP immediately, then withholds REQUEST_OK / FETCH_OK!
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
            let mut sent_server_setup = false;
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
                    if let Event::ConnectionLost {
                        reason: ConnectionError::ApplicationClosed(close),
                    } = event
                    {
                        return close.reason;
                    }
                }
                if !sent_server_setup && let Some(ctrl_bi) = peer.streams().accept(Dir::Bi) {
                    let reply = ControlStreamMessage::Setup(SetupMessage {
                        options: vec![SetupOption::MaxRequestId(RequestId(32))],
                    })
                    .encode_to_bytes()
                    .unwrap();
                    peer.send_stream(ctrl_bi).write(&reply).unwrap();
                    sent_server_setup = true;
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

        let op = async {
            if is_fetch {
                client
                    .fetch(&url, "video", Location::ZERO, Location::ZERO)
                    .await
                    .map(drop)
            } else {
                let (_tx, rx) = mpsc::channel(1);
                client.push(&url, rx, None).await
            }
        };
        let (result, close_reason) =
            time::timeout(Duration::from_secs(4), async { tokio::join!(op, peer) })
                .await
                .expect("setup_deadline must bound post-SETUP admission");
        assert!(
            matches!(result, Err(MoqClientError::Timeout(name)) if name == stage),
            "{stage}: {result:?}"
        );
        assert_eq!(close_reason.as_ref(), b"client timeout");
    }
}
