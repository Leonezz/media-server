//! Observe the peer's close, independently of the client's return value.
use std::time::Duration;

use moq_formats::transport::params::{GroupOrder, LocationFilter};
use moq_quinn_proto::{ConnectionError, DatagramEvent, Endpoint, EndpointConfig, Event};
use moq_server::{cert::build_quic_server_config, config::MoqServerConfig};
use tokio::sync::mpsc;

use super::*;
use yams_diagnostics::{DiagnosticReport, find_source};

#[tokio::test]
async fn bind_failure_keeps_the_os_error_but_not_the_media_target() {
    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = occupied.local_addr().unwrap();
    let client = MoqClient::new(MoqClientConfig {
        bind_address: Some(address),
        ..MoqClientConfig::default().with_pinned_sha256_hashes(vec!["01".repeat(32)])
    });
    let error = client
        .fetch(
            "moqt://127.0.0.1/route/live/PRIVATE",
            "video",
            LocationFilter::None,
            GroupOrder::Ascending,
        )
        .await
        .expect_err("address is already bound");
    assert_eq!(
        find_source::<std::io::Error>(&error)
            .unwrap_or_else(|| panic!("expected a UDP bind error, got {error:?}"))
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "io.address_in_use");
    assert_eq!(report.frames()[0].operation(), "moq.udp.bind");
    assert!(
        report
            .to_string()
            .contains(&format!("port={}", address.port()))
    );
    assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
}

#[tokio::test]
async fn invalid_setup_and_idle_timeouts_fail_before_binding_socket() {
    use client_utils::errors::ClientUtilsError;

    let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = occupied.local_addr().unwrap();

    for bad in [Duration::ZERO, Duration::MAX] {
        for cfg in [
            MoqClientConfig {
                bind_address: Some(address),
                setup_timeout: bad,
                ..Default::default()
            },
            MoqClientConfig {
                bind_address: Some(address),
                idle_timeout: bad,
                ..Default::default()
            },
            MoqClientConfig {
                bind_address: Some(address),
                keep_alive_interval: Some(bad),
                ..Default::default()
            },
        ] {
            let client = MoqClient::new(cfg);

            let (tx, _rx) = mpsc::channel(1);
            let pull_err = client
                .pull("moqt://127.0.0.1/route/live/demo", tx, None)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    pull_err,
                    MoqClientError::ClientUtils(ClientUtilsError::InvalidTimeout)
                ),
                "{pull_err:?}"
            );

            let fetch_err = client
                .fetch(
                    "moqt://127.0.0.1/route/live/demo",
                    "video",
                    LocationFilter::None,
                    GroupOrder::Ascending,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    fetch_err,
                    MoqClientError::ClientUtils(ClientUtilsError::InvalidTimeout)
                ),
                "{fetch_err:?}"
            );

            let (_tx, rx) = mpsc::channel(1);
            let push_err = client
                .push("moqt://127.0.0.1/route/live/demo", rx, None)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    push_err,
                    MoqClientError::ClientUtils(ClientUtilsError::InvalidTimeout)
                ),
                "{push_err:?}"
            );
        }
    }
}

#[test]
fn a_short_datagram_is_not_retried_as_a_second_packet() {
    check_datagram(Ok(5), 5).unwrap();
    assert!(matches!(
        check_datagram(Ok(3), 5),
        Err(MoqClientError::ShortDatagram {
            written: 3,
            expected: 5
        })
    ));
    let error = check_datagram(Err(std::io::Error::other("PRIVATE")), 5).unwrap_err();
    assert!(find_source::<std::io::Error>(&error).is_some());
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.frames()[0].operation(), "moq.udp.send");
    assert!(!format!("{report} {error:?}").contains("PRIVATE"));
}

#[tokio::test]
async fn publication_timeout_closes_quic_while_waiting_for_setup() {
    assert_setup_timeout(TimeoutStage::PublishSetup, async |client, url| {
        let (_tx, rx) = mpsc::channel(1);
        client.push(url, rx, None).await.map(drop)
    })
    .await;
}

#[tokio::test]
async fn stopping_before_quic_handshake_reports_wire_progress_without_media() {
    use crate::engine::MoqSetupProgress;
    use client_utils::sink::ClientControl;

    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let url = format!("moqt://{}/moq/live/stalled", socket.local_addr().unwrap());
    let client =
        MoqClient::new(MoqClientConfig::default().with_pinned_sha256_hashes(vec!["01".repeat(32)]));
    let (stop, commands) = mpsc::channel(1);
    let (frames, _rx) = mpsc::channel(1);
    let observe_initial = async {
        let mut buf = [0; DATAGRAM_CAPACITY];
        let len = socket.recv(&mut buf).await.unwrap();
        stop.send(ClientControl::Stop).await.unwrap();
        len
    };
    let (len, result) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(observe_initial, client.pull(&url, frames, Some(commands)))
    })
    .await
    .unwrap();
    let report = result.unwrap();
    assert_eq!(report.setup_progress, MoqSetupProgress::Connecting);
    assert!(len > 0 && report.bytes_sent >= len as u64);
    assert_eq!((report.frames_delivered, report.bytes_received), (0, 0));
}

#[tokio::test]
async fn subscription_timeout_closes_quic_while_waiting_for_setup() {
    assert_setup_timeout(TimeoutStage::SubscribeSetup, async |client, url| {
        let (tx, _rx) = mpsc::channel(1);
        client.pull(url, tx, None).await.map(drop)
    })
    .await;
}

#[tokio::test]
async fn fetch_timeout_closes_quic_while_waiting_for_setup() {
    assert_setup_timeout(TimeoutStage::FetchSetup, async |client, url| {
        client
            .fetch(url, "video", LocationFilter::None, GroupOrder::Ascending)
            .await
            .map(drop)
    })
    .await;
}

async fn assert_setup_timeout(
    stage: TimeoutStage,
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
    use moq_formats::transport::messages::{ControlStreamMessage, SetupMessage};
    use moq_quinn_proto::Dir;
    use wire_codec::WireEncode;

    for (stage, is_fetch) in [
        (TimeoutStage::PublishSetup, false),
        (TimeoutStage::FetchSetup, true),
    ] {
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

        // Peer replies with SETUP immediately, then withholds REQUEST_OK.
        let peer = async {
            let mut endpoint = Endpoint::new(
                Arc::new(EndpointConfig::default()),
                Some(Arc::new(server)),
                true,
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
                if !sent_server_setup && peer.streams().accept(Dir::Uni).is_some() {
                    let control = peer.streams().open(Dir::Uni).unwrap();
                    let reply = ControlStreamMessage::Setup(SetupMessage {
                        options: Vec::new(),
                    })
                    .encode_to_bytes()
                    .unwrap();
                    peer.send_stream(control).write(&reply).unwrap();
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
                    .fetch(&url, "video", LocationFilter::None, GroupOrder::Ascending)
                    .await
                    .map(drop)
            } else {
                let (_tx, rx) = mpsc::channel(1);
                client.push(&url, rx, None).await.map(drop)
            }
        };
        let (result, close_reason) =
            time::timeout(Duration::from_secs(4), async { tokio::join!(op, peer) })
                .await
                .expect("setup_deadline must bound post-SETUP admission");
        assert!(
            matches!(result, Err(MoqClientError::Timeout(name)) if name == stage),
            "{stage:?}: {result:?}"
        );
        assert_eq!(close_reason.as_ref(), b"client timeout");
    }
}
