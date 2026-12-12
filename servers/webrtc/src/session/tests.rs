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

fn make_stun_binding(local_ufrag: &str, remote_ufrag: &str, local_pwd: &str) -> Vec<u8> {
    MessageBuilder::new()
        .binding()
        .request()
        .transaction_id(TransactionId::new_random())
        .attr(&Username(format!("{local_ufrag}:{remote_ufrag}")))
        .unwrap()
        .attr(&Priority(0x6e00_1eff))
        .unwrap()
        .attr(&IceControlling(7))
        .unwrap()
        .attr(&UseCandidate)
        .unwrap()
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

#[tokio::test]
async fn audio_only_whep_does_not_select_video_layers_or_request_keyframes_on_lag() {
    use crate::negotiate::{
        WhepClientAnswerParams, WhepOfferParams, generate_whep_offer,
        negotiate_whep_server_offer_as_client,
    };
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };
    use stream_center::{
        stream_center::StreamCenter,
        stream_source::{PlayProtocol, PublishProtocol},
    };

    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "audio".into(),
    };
    let mut center = StreamCenter::new();
    let tx = center.get_event_sender();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let mut sub = StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &id, &HashMap::new())
        .await
        .unwrap();
    // The source still offers video, but this viewer will reject that track.
    assert!(sub.has_video);
    let (control, requests) = mpsc::channel(8);
    sub.control_sender = control;
    for n in 0..400 {
        publisher
            .frame_sender
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    n * 20_000_000,
                ),
                payload: Bytes::from_static(&[0xfc, 0xff, 0xfe]),
            })
            .await
            .unwrap();
    }
    StreamCenter::unpublish(&tx, &id).await.unwrap();
    let first = sub.media_receiver.recv().await.unwrap();
    assert_eq!(sub.media_receiver.len(), 399);

    let now = Instant::now();
    let ice = IceAgent::new(now, IceAgentConfig::default());
    let cert = ServerCertificate::generate().unwrap();
    let offer = generate_whep_offer(WhepOfferParams {
        local_ufrag: ice.local_ufrag(),
        local_pwd: ice.local_pwd(),
        cert_fingerprint: &cert.sha256_fingerprint,
        candidate_ips: &[],
        udp_port: 8000,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: true,
        whep_msid: Default::default(),
    })
    .unwrap();
    let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &offer.answer_sdp,
        local_ufrag: "playerUfrag",
        local_pwd: "playerPassword123456789012",
        cert_fingerprint: &cert.sha256_fingerprint,
        local_candidates: &[],
        want_audio: true,
        want_video: false,
    })
    .unwrap();
    let obs = WebRtcSessionObs::register(
        &observability::ObservabilityHub::noop(),
        "audio".into(),
        id.to_string(),
        IceMode::Lite,
        IceRole::Controlled,
        ice.local_ufrag().to_owned(),
        &offer,
        &[],
        8000,
    );
    // Keep the source unpublished so an accidental round trip would return NotFound.
    let mut session = WebRtcSession::new(
        "audio".into(),
        id,
        ice,
        cert.dtls_cert,
        offer,
        BoundUdpSockets {
            v4: None,
            v6: None,
            port: 8000,
        },
        tx,
        mpsc::unbounded_channel().0,
        mpsc::channel(1).1,
        StreamHandle::Subscribe(Box::new(sub)),
        obs,
    )
    .unwrap();
    session
        .engine
        .handle_patch(now, None, WebRtcPatchPayload::AnswerSdp(answer.local_sdp))
        .unwrap();
    session.handle_whep_egress_batch(first).await;
    assert!(requests.is_empty(), "audio backlog requested video");
    for layer in [None, Some("high".into())] {
        assert!(matches!(
            session.handle_select_layer(layer).await,
            Err(WebRtcSignalingError::BadRequest(_))
        ));
    }
    task.abort();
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
    let stun = make_stun_binding(&local_ufrag, "remoteUfrag", &local_pwd);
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
