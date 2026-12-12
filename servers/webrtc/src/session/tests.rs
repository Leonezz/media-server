use std::time::Duration;

use server_utils::contracts::webrtc::IceMode;
use stun_formats::{
    attributes::{
        rfc8445::{IceControlling, Priority, UseCandidate},
        rfc8489::Username,
    },
    builder::MessageBuilder,
    header::TransactionId,
};
use webrtc_formats::sdp_extension::rfc8122::SetupRole;

use super::*;
use crate::{
    cert::ServerCertificate,
    dtls::DtlsSession,
    ice::{IceAgentConfig, IceRole},
    negotiate::SessionRole,
    srtp::SrtpContextPair,
};

fn make_stun_binding(
    local_ufrag: &str,
    remote_ufrag: &str,
    local_pwd: &str,
    nominate: bool,
) -> Vec<u8> {
    let request = MessageBuilder::new()
        .binding()
        .request()
        .transaction_id(TransactionId::new_random())
        .attr(&Username(format!("{local_ufrag}:{remote_ufrag}")))
        .unwrap()
        .attr(&Priority(0x6e00_1eff))
        .unwrap()
        .attr(&IceControlling(7))
        .unwrap();
    let request = if nominate {
        request.attr(&UseCandidate).unwrap()
    } else {
        request
    };
    request
        .with_short_term_integrity(local_pwd)
        .with_fingerprint()
        .build()
        .unwrap()
        .encode()
        .unwrap()
        .to_vec()
}

fn build_test_session(
    t0: Instant,
    server_cert: &ServerCertificate,
    remote_fingerprint: Option<String>,
    dtls_setup: SetupRole,
) -> (
    WebRtcSession,
    SocketAddr,
    String,
    String,
    mpsc::Sender<SessionCommand>,
    mpsc::UnboundedReceiver<SessionNotify>,
) {
    let peer_addr: SocketAddr = "127.0.0.1:54321".parse().unwrap();
    let mut ice = IceAgent::new(t0, IceAgentConfig::default());
    ice.set_remote_credentials("remoteUfrag".into(), "remotePassword1234567890".into());
    let local_ufrag = ice.local_ufrag().to_owned();
    let local_pwd = ice.local_pwd().to_owned();

    let negotiated = NegotiatedSession {
        role: SessionRole::WhipPublish,
        remote_ufrag: "remoteUfrag".into(),
        remote_pwd: "remotePassword1234567890".into(),
        remote_fingerprint,
        remote_candidates: Vec::new(),
        dtls_setup,
        extmap: Default::default(),
        transport_cc: false,
        msid_semantic: webrtc_formats::sdp_extension::rfc8830::MsidSemantic::wms_empty(),
        video: None,
        audio: None,
        answer_sdp: String::new(),
    };

    let (sc_tx, _sc_rx) = mpsc::unbounded_channel();
    let (notify_tx, notify_rx) = mpsc::unbounded_channel();
    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let (frame_tx, _frame_rx) = mpsc::channel(8);
    let (_ctrl_tx, ctrl_rx) = mpsc::channel(8);

    let (hub, _layer) =
        observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
    let obs = WebRtcSessionObs::register(
        &hub,
        "test-session".into(),
        "live/test".into(),
        IceMode::Lite,
        IceRole::Controlled,
        local_ufrag.clone(),
        &negotiated,
        &[],
        0,
    );

    let session = WebRtcSession::new(
        "test-session".into(),
        StreamIdentifier {
            app: "live".into(),
            stream_name: "test".into(),
        },
        ice,
        server_cert.dtls_cert.clone(),
        negotiated,
        BoundUdpSockets {
            v4: None,
            v6: None,
            port: 0,
        },
        sc_tx,
        notify_tx,
        cmd_rx,
        StreamHandle::Publish(PublishResponse {
            frame_sender: frame_tx,
            control_receiver: ctrl_rx,
        }),
        obs,
    )
    .unwrap();

    (
        session,
        peer_addr,
        local_ufrag,
        local_pwd,
        cmd_tx,
        notify_rx,
    )
}

pub(super) async fn assert_patch_responds(commands: &mpsc::Sender<SessionCommand>) {
    let (responder, result) = oneshot::channel();
    commands
        .try_send(SessionCommand::Patch {
            if_match: None,
            payload: WebRtcPatchPayload::TrickleIceSdpFrag(
                "a=mid:0\r\na=end-of-candidates\r\n".into(),
            ),
            responder,
        })
        .unwrap();
    let response = time::timeout(Duration::from_secs(1), result)
        .await
        .expect("PATCH blocked by unrelated session work")
        .unwrap()
        .unwrap();
    assert!(matches!(response, WebRtcPatchSessionResponse::NoContent));
}

#[tokio::test]
async fn closing_whip_releases_only_its_own_publication() {
    use stream_center::{
        errors::StreamCenterError, stream_center::StreamCenter, stream_source::PublishProtocol,
    };

    let mut center = StreamCenter::new();
    let tx = center.get_event_sender();
    let _task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        center.run().await.unwrap()
    }));
    let cert = ServerCertificate::generate().unwrap();
    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "test".into(),
    };
    let context = HashMap::new();
    let publish = || StreamCenter::publish(&tx, PublishProtocol::WebRTC, &id, &context);
    let close = |source| {
        let (mut session, _, _, _, commands, _notify) =
            build_test_session(Instant::now(), &cert, None, SetupRole::Passive);
        session.stream_id = id.clone();
        session.stream_center_tx = tx.clone();
        session.stream_handle = StreamHandle::Publish(source);
        commands.try_send(SessionCommand::Close).unwrap();
        session.run()
    };

    close(publish().await.unwrap()).await;
    let previous = time::timeout(Duration::from_secs(1), async {
        loop {
            match publish().await {
                Ok(publisher) => break publisher,
                Err(StreamCenterError::DuplicateStream(_)) => tokio::task::yield_now().await,
                Err(err) => panic!("unexpected publish error: {err}"),
            }
        }
    })
    .await
    .expect("WHIP publication was not released");

    StreamCenter::unpublish(&tx, &id).await.unwrap();
    let replacement = publish().await.unwrap();
    close(previous).await;
    assert!(StreamCenter::describe(&tx, &id).await.is_ok());
    assert!(!replacement.frame_sender.is_closed());
}

#[tokio::test]
async fn full_tcp_queue_does_not_block_patch_and_retries_stun() {
    let cert = ServerCertificate::generate().unwrap();
    let (session, src_addr, ufrag, pwd, commands, _notify) =
        build_test_session(Instant::now(), &cert, None, SetupRole::Passive);
    let (tcp, mut outbound) = mpsc::channel(1);
    tcp.try_send(Bytes::from_static(b"busy")).unwrap();
    let run = tokio::spawn(session.run());
    commands
        .try_send(SessionCommand::Packet(IncomingPacket {
            transport_id: TransportId::Tcp(42),
            src_addr,
            tcp_tx: Some(tcp),
            data: make_stun_binding(&ufrag, "remoteUfrag", &pwd, true),
        }))
        .unwrap();
    assert_patch_responds(&commands).await;
    assert_eq!(outbound.recv().await.unwrap(), Bytes::from_static(b"busy"));
    let response = time::timeout(Duration::from_secs(1), outbound.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::demux::demux_packet(&response),
        crate::demux::DemuxKind::Stun
    );
    commands.try_send(SessionCommand::Close).unwrap();
    time::timeout(Duration::from_secs(1), run)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn closed_tcp_candidate_cannot_tear_down_nominated_udp() {
    let cert = ServerCertificate::generate().unwrap();
    let (session, src_addr, ufrag, pwd, commands, _notify) =
        build_test_session(Instant::now(), &cert, None, SetupRole::Passive);
    let run = tokio::spawn(session.run());
    let (tcp, writer) = mpsc::channel(1);
    drop(writer);
    for (transport_id, tcp_tx, nominate) in [
        (TransportId::UdpV4, None, true),
        (TransportId::Tcp(42), Some(tcp), false),
    ] {
        commands
            .try_send(SessionCommand::Packet(IncomingPacket {
                transport_id,
                src_addr,
                tcp_tx,
                data: make_stun_binding(&ufrag, "remoteUfrag", &pwd, nominate),
            }))
            .unwrap();
    }
    assert_patch_responds(&commands).await;
    commands.try_send(SessionCommand::Close).unwrap();
    time::timeout(Duration::from_secs(1), run)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn test_dtls_fingerprint_mismatch_aborts_session() {
    let t0 = Instant::now();
    let server_cert = ServerCertificate::generate().unwrap();
    let client_cert = ServerCertificate::generate().unwrap();
    let wrong_cert = ServerCertificate::generate().unwrap();

    let (mut session, peer_addr, _ufrag, _pwd, _cmd_tx, _notify_rx) = build_test_session(
        t0,
        &server_cert,
        Some(wrong_cert.sha256_fingerprint.clone()),
        SetupRole::Passive,
    );

    let mut peer_dtls = DtlsSession::new_client(client_cert.dtls_cert.clone(), t0).unwrap();
    let mut to_server = peer_dtls.handle_timeout(t0).unwrap().outgoing_packets;
    let mut to_client = Vec::new();
    let mut mismatch_err = None;

    'handshake: for step in 1..=16u64 {
        let now = t0 + Duration::from_millis(step * 5);
        for pkt in to_server.drain(..) {
            if let Err(err) = session
                .engine
                .handle_packet(now, TransportId::UdpV4, peer_addr, &pkt)
            {
                mismatch_err = Some(err);
                break 'handshake;
            }
            while let Some(tx) = session.engine.pop_transmit() {
                to_client.push(tx.bytes.to_vec());
            }
        }
        for pkt in to_client.drain(..) {
            let poll = peer_dtls.handle_packet(now, &pkt).unwrap();
            to_server.extend(poll.outgoing_packets);
        }
    }

    assert!(
        mismatch_err.is_some(),
        "expected DTLS fingerprint mismatch error"
    );
    assert!(
        session.engine.is_closed(),
        "engine must be marked closed on mismatch"
    );
    assert!(
        !session.engine.is_srtp_ready(),
        "SRTP keys must not be installed on fingerprint mismatch"
    );
}

#[tokio::test]
async fn test_session_close_command_emits_closed_notify() {
    let t0 = Instant::now();
    let server_cert = ServerCertificate::generate().unwrap();
    let (session, _peer_addr, _ufrag, _pwd, cmd_tx, mut notify_rx) =
        build_test_session(t0, &server_cert, None, SetupRole::Passive);

    let handle = tokio::spawn(session.run());
    cmd_tx.send(SessionCommand::Close).await.unwrap();
    let notify = time::timeout(Duration::from_secs(1), notify_rx.recv())
        .await
        .expect("notify timeout")
        .expect("notify channel closed");
    assert!(matches!(notify, SessionNotify::Closed { .. }));
    handle.await.unwrap();
}

#[test]
fn test_dtls_active_role_for_passive_offer() {
    let t0 = Instant::now();
    let server_cert = ServerCertificate::generate().unwrap();
    let peer_cert = ServerCertificate::generate().unwrap();

    let (mut session, peer_addr, local_ufrag, local_pwd, _cmd_tx, _notify_rx) = build_test_session(
        t0,
        &server_cert,
        Some(peer_cert.sha256_fingerprint.clone()),
        SetupRole::Active,
    );
    assert!(!session.engine.is_dtls_server());

    // Feed STUN Binding -> nominates pair and automatically initiates active DTLS ClientHello!
    let stun = make_stun_binding(&local_ufrag, "remoteUfrag", &local_pwd, true);
    session
        .engine
        .handle_packet(t0, TransportId::UdpV4, peer_addr, &stun)
        .unwrap();

    let mut peer_dtls = DtlsSession::new_server(peer_cert.dtls_cert.clone(), t0).unwrap();
    let mut peer_keys = None;
    let mut to_peer = Vec::new();
    while let Some(tx) = session.engine.pop_transmit() {
        if crate::demux::demux_packet(&tx.bytes) == crate::demux::DemuxKind::Dtls {
            to_peer.push(tx.bytes.to_vec());
        }
    }
    assert!(
        !to_peer.is_empty(),
        "active DTLS engine must initiate ClientHello on ICE pair selection"
    );

    let mut to_session = Vec::new();
    for step in 1..=16u64 {
        let now = t0 + Duration::from_millis(step * 5);
        for pkt in to_peer.drain(..) {
            let poll = peer_dtls.handle_packet(now, &pkt).unwrap();
            if let Some(k) = poll.srtp_keys {
                peer_keys = Some(k);
            }
            to_session.extend(poll.outgoing_packets);
        }
        for pkt in to_session.drain(..) {
            session
                .engine
                .handle_packet(now, TransportId::UdpV4, peer_addr, &pkt)
                .unwrap();
            while let Some(tx) = session.engine.pop_transmit() {
                to_peer.push(tx.bytes.to_vec());
            }
        }
        if session.engine.is_srtp_ready() && peer_keys.is_some() {
            break;
        }
    }

    assert!(session.engine.is_srtp_ready());
    assert!(!session.engine.is_closed());
    let (km, profile) = peer_keys.expect("peer exported SRTP keys");
    let _peer_srtp = SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();
}
