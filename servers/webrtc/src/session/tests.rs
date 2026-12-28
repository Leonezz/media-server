use ice_formats::IceMode;
use std::time::Duration;
use stream_types::StreamIdentifier;

use stream_center::{
    events::PublishRequest,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
};
use stun_formats::{
    attributes::{
        rfc8445::{IceControlling, Priority, UseCandidate},
        rfc8489::Username,
    },
    builder::Signing,
    header::TransactionId,
    message::Message as StunMessage,
    methods::StunMethod,
};
use tokio_util::{bytes::Bytes, task::AbortOnDropHandle};
use webrtc_formats::sdp_extension::rfc8122::SetupRole;

use super::*;
use crate::{
    cert::ServerCertificate,
    dtls::DtlsSession,
    ice::{IceAgentConfig, IceRole},
    negotiate::SessionRole,
};

fn make_stun_binding(
    local_ufrag: &str,
    remote_ufrag: &str,
    local_pwd: &str,
    nominate: bool,
) -> Vec<u8> {
    let request = StunMessage::request(StunMethod::BINDING, TransactionId::new_random())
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
        .finish(Signing::fingerprint().with_short_term_integrity(local_pwd))
        .unwrap()
        .encode()
        .unwrap()
        .to_vec()
}

pub(super) fn spawn_center() -> (StreamCenterHandle, AbortOnDropHandle<()>) {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let task = AbortOnDropHandle::new(tokio::spawn(async move { center.run().await.unwrap() }));
    (handle, task)
}

fn stream_id() -> StreamIdentifier {
    StreamIdentifier::new("live".into(), "test".into()).unwrap()
}

#[test]
fn signaling_status_does_not_echo_a_stream_key() {
    use crate::errors::signaling_error;
    use stream_center::errors::StreamCenterError;

    let id = StreamIdentifier::new("live".into(), "PRIVATE".into()).unwrap();
    assert!(matches!(
        signaling_error(StreamCenterError::DuplicateStream(id.clone())),
        WebRtcSignalingError::Conflict(text) if !text.contains("PRIVATE")
    ));
    assert!(matches!(
        signaling_error(StreamCenterError::StreamNotFound(id)),
        WebRtcSignalingError::NotFound(text) if !text.contains("PRIVATE")
    ));
}

async fn build_test_session(
    center: &StreamCenterHandle,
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
    mpsc::Receiver<SessionNotify>,
) {
    let peer_addr: SocketAddr = "127.0.0.1:54321".parse().unwrap();
    let mut ice = IceAgent::new(t0, IceAgentConfig::default());
    ice.set_remote_credentials("remoteUfrag".into(), "remotePassword1234567890".into());
    let local_ufrag = ice.local_ufrag().to_owned();
    let local_pwd = ice.local_pwd().to_owned();

    let negotiated = NegotiatedSession {
        role: SessionRole::WhipPublish,
        local_cname: "test-whip".into(),
        local_ice: crate::negotiate::LocalIce {
            bundle_tag: "0".into(),
            attributes: Default::default(),
        },
        remote_ufrag: "remoteUfrag".into(),
        remote_pwd: "remotePassword1234567890".into(),
        remote_fingerprint,
        remote_candidates: Vec::new(),
        dtls_setup,
        extmap: Default::default(),
        transport_cc: false,
        rtcp_rsize: false,
        msid_semantic: webrtc_formats::sdp_extension::rfc8830::MsidSemantic::wms_empty(),
        video: None,
        audio: None,
        video_fec: None,
        audio_fec: None,
        datachannel: None,
        answer_sdp: String::new(),
    };

    let publication = center
        .publish(PublishRequest::new(PublishProtocol::WebRTC, stream_id()))
        .await
        .unwrap();
    let (notify_tx, notify_rx) = mpsc::channel(16);
    let (cmd_tx, cmd_rx) = mpsc::channel(32);

    let hub = observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
    let obs = WebRtcSessionObs::register(
        &hub,
        "test-session".into(),
        "live/test".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &negotiated,
        &[],
        0,
    );

    let session = WebRtcSession::new(
        "test-session".into(),
        ice,
        server_cert.dtls_cert.clone(),
        negotiated,
        BoundUdpSockets {
            v4: None,
            v6: None,
            port: 0,
        },
        notify_tx,
        cmd_rx,
        StreamHandle::Publish(publication),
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

pub(super) fn patch_grant() -> Box<AuthorizedRequest<ResourceIntent>> {
    use futures::FutureExt;
    use server_utils::auth::{
        AdmissionService, AuthCredential, AuthProtocol, RequestMeta, ResourceAction, authorize,
    };
    Box::new(
        authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::WebRtcResource,
                Some("127.0.0.1:9000".parse().unwrap()),
                None,
            ),
            ResourceIntent {
                session_id: "test-session".into(),
                action: ResourceAction::Patch,
            },
            &AuthCredential::None,
        )
        .now_or_never()
        .unwrap()
        .unwrap(),
    )
}

pub(super) async fn assert_patch_responds(commands: &mpsc::Sender<SessionCommand>, ufrag: &str) {
    let (responder, result) = webrtc_signaling::server::test_reply();
    commands
        .try_send(SessionCommand::Patch {
            authorization: patch_grant(),
            if_match: Some(format!("\"{ufrag}\"")),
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
async fn routing_errors_keep_the_queue_state_without_exposing_credentials() {
    use yams_diagnostics::{DiagnosticReport, find_source};
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (session, _, _, _, _commands, notifications) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
    let notice = || SessionNotify::UfragRotated {
        session_id: session.session_id.clone(),
        new_ufrag: "PRIVATE".into(),
        previous_udp: None,
    };
    for _ in 0..session.notify_tx.max_capacity() {
        session.notify(notice()).unwrap();
    }
    let full = session.notify(notice()).unwrap_err();
    drop(notifications);
    let closed = session.notify(notice()).unwrap_err();
    for (err, code) in [(full, "queue.full"), (closed, "queue.closed")] {
        assert_eq!(err.close_reason(), "routing_overload");
        let report = DiagnosticReport::capture(&err);
        assert_eq!(report.code(), code);
        assert!(report.to_string().contains("kind=rotate_ufrag"));
        assert!(find_source::<mpsc::error::TrySendError<SessionNotify>>(&err).is_some());
        assert!(!format!("{err} {err:?} {report}").contains("PRIVATE"));
    }
}

#[tokio::test(start_paused = true)]
async fn release_deadline_covers_the_actual_close_while_the_center_is_stalled() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let mut service = Box::pin(center.run());
    let cert = ServerCertificate::generate().unwrap();
    let (session, ..) = tokio::select! {
        ready = build_test_session(&handle, Instant::now(), &cert, None, SetupRole::Passive) => ready,
        _ = &mut service => panic!("center quit"),
    };
    let lifetime = session.lifetime();
    session.cancel.cancel();
    // Stop polling the center before the session queues its release.
    let end = session.run_until(tokio_util::sync::CancellationToken::new(), None);
    let result = time::timeout(Duration::from_secs(11), end).await;
    let error = result
        .expect("session hung in Publication::close")
        .unwrap_err();
    assert!(matches!(error, ReleaseError::Deadline(_)));
    assert!(yams_diagnostics::find_source::<time::error::Elapsed>(&error).is_some());
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "webrtc.release_timeout");
    assert!(report.to_string().contains("timeout_ms=10000"));
    // Resuming the owner still applies the queued release exactly once.
    tokio::select! {
        ack = lifetime.released() => ack.unwrap(),
        _ = &mut service => panic!("center quit"),
        _ = time::sleep(Duration::from_secs(1)) => panic!("release was lost"),
    }
}

#[tokio::test]
async fn closing_whip_releases_only_its_own_publication() {
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (session, _, _, _, commands, _notify) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
    let initial = center.describe(&stream_id()).await.unwrap().key();
    commands.try_send(SessionCommand::Close).unwrap();
    time::timeout(Duration::from_secs(1), session.run())
        .await
        .expect("WHIP close stalled");

    // No retry loop: normal close confirms the old source has finished.
    let replacement = center
        .publish(PublishRequest::new(PublishProtocol::WebRTC, stream_id()))
        .await
        .unwrap();
    assert_ne!(replacement.key(), &initial);

    assert_eq!(
        center.describe(&stream_id()).await.unwrap().key(),
        *replacement.key()
    );
    assert!(!replacement.is_closed());
}

#[tokio::test]
async fn full_tcp_queue_does_not_block_patch_and_retries_stun() {
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (session, src_addr, ufrag, pwd, commands, _notify) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
    let (tcp, mut outbound) = mpsc::channel(1);
    WriteQueue::default()
        .send_tcp(42, &tcp, Bytes::from_static(b"busy"), false, None)
        .unwrap();
    let run = tokio::spawn(session.run());
    commands
        .try_send(SessionCommand::Packet(IncomingPacket {
            transport_id: TransportId::Tcp(42),
            src_addr,
            tcp_tx: Some(tcp),
            data: make_stun_binding(&ufrag, "remoteUfrag", &pwd, true),
        }))
        .unwrap();
    assert_patch_responds(&commands, &ufrag).await;
    assert_eq!(outbound.recv().await.unwrap().bytes().as_ref(), b"busy");
    let response = time::timeout(Duration::from_secs(1), outbound.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::demux::demux_packet(response.bytes()),
        crate::demux::DemuxKind::Stun
    );
    commands.try_send(SessionCommand::Close).unwrap();
    time::timeout(Duration::from_secs(1), run)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn lost_selected_tcp_receipt_terminates_even_before_the_writer_closes() {
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (session, src_addr, ufrag, pwd, commands, _notify) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
    let (tcp, mut writer) = mpsc::channel(1);
    let run = tokio::spawn(session.run());
    commands
        .try_send(SessionCommand::Packet(IncomingPacket {
            transport_id: TransportId::Tcp(42),
            src_addr,
            tcp_tx: Some(tcp),
            data: make_stun_binding(&ufrag, "remoteUfrag", &pwd, true),
        }))
        .unwrap();
    time::timeout(Duration::from_secs(1), async {
        // Model a write error between dropping the in-flight command and
        // releasing the socket. The sender still sees an open channel.
        drop(writer.recv().await.unwrap());
        run.await.unwrap();
    })
    .await
    .expect("selected ICE-TCP write failure was ignored");
    assert!(commands.is_closed());
}

#[tokio::test]
async fn closed_tcp_candidate_cannot_tear_down_nominated_udp() {
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (session, src_addr, ufrag, pwd, commands, _notify) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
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
    assert_patch_responds(&commands, &ufrag).await;
    commands.try_send(SessionCommand::Close).unwrap();
    time::timeout(Duration::from_secs(1), run)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn test_dtls_fingerprint_mismatch_aborts_session() {
    let (center, _task) = spawn_center();
    let t0 = Instant::now();
    let server_cert = ServerCertificate::generate().unwrap();
    let client_cert = ServerCertificate::generate().unwrap();
    let wrong_cert = ServerCertificate::generate().unwrap();

    let (mut session, peer_addr, _ufrag, _pwd, _cmd_tx, _notify_rx) = build_test_session(
        &center,
        t0,
        &server_cert,
        Some(wrong_cert.sha256_fingerprint.clone()),
        SetupRole::Passive,
    )
    .await;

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

    let err = mismatch_err.expect("expected DTLS fingerprint mismatch error");
    assert_eq!(
        yams_diagnostics::Diagnostic::diagnostic(&err)
            .unwrap()
            .code(),
        "dtls_fingerprint_mismatch"
    );
    let formatted = format!("{err:?} {err}");
    for cert in [&wrong_cert, &client_cert] {
        assert!(!formatted.contains(&cert.sha256_fingerprint));
    }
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
async fn close_command_releases_session_without_a_final_notification() {
    let (center, _task) = spawn_center();
    let t0 = Instant::now();
    let server_cert = ServerCertificate::generate().unwrap();
    let (session, _peer_addr, _ufrag, _pwd, cmd_tx, mut notify_rx) =
        build_test_session(&center, t0, &server_cert, None, SetupRole::Passive).await;

    let handle = tokio::spawn(session.run());
    cmd_tx.send(SessionCommand::Close).await.unwrap();
    time::timeout(Duration::from_secs(1), handle)
        .await
        .unwrap()
        .unwrap();
    assert!(notify_rx.recv().await.is_none());
}

async fn active_dtls_session(
    center: &StreamCenterHandle,
    t0: Instant,
    nominate: bool,
) -> (WebRtcSession, SocketAddr, mpsc::Receiver<SessionNotify>) {
    let server_cert = ServerCertificate::generate().unwrap();
    let peer_cert = ServerCertificate::generate().unwrap();

    let (mut session, peer_addr, local_ufrag, local_pwd, _cmd_tx, notify_rx) = build_test_session(
        center,
        t0,
        &server_cert,
        Some(peer_cert.sha256_fingerprint.clone()),
        SetupRole::Active,
    )
    .await;
    assert!(!session.engine.is_dtls_server());

    // The first selected pair initiates DTLS even without USE-CANDIDATE.
    let stun = make_stun_binding(&local_ufrag, "remoteUfrag", &local_pwd, nominate);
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
    let _peer_srtp =
        webrtc_proto::srtp::from_dimpl_dtls_keying_material(&km, profile, true).unwrap();
    (session, peer_addr, notify_rx)
}

#[tokio::test]
async fn test_dtls_active_role_for_passive_offer() {
    let (center, _task) = spawn_center();
    active_dtls_session(&center, Instant::now(), true).await;
}

#[tokio::test]
async fn credential_scope_patch_uses_the_media_override_before_restart_checks() {
    use IcePatchCondition::Http;

    let (center, _task) = spawn_center();
    let now = Instant::now();
    let cert = ServerCertificate::generate().unwrap();
    let (mut session, _, initial, _, _commands, _notify) =
        build_test_session(&center, now, &cert, None, SetupRole::Passive).await;
    let old = "a=ice-ufrag:remoteUfrag\r\na=ice-pwd:remotePassword1234567890\r\n";
    let new = "a=ice-ufrag:changedUfrag\r\na=ice-pwd:changedPassword1234567890\r\n";
    let media = "m=audio 9 RTP/AVP 0\r\na=mid:0\r\n";
    let tag = format!("\"{initial}\"");
    for invalid in [
        format!("{new}m=audio 9 RTP/AVP 0\r\na=mid:other\r\n"),
        format!(
            "{old}{media}a=ice-ufrag:changedUfrag\r\nm=video 9 RTP/AVP 96\r\na=mid:other\r\na=ice-pwd:changedPassword1234567890\r\n"
        ),
    ] {
        assert!(matches!(
            session
                .engine
                .handle_trickle(now, Http(Some("*")), &invalid, || unreachable!()),
            Err(WebRtcSignalingError::InvalidDescription(_))
        ));
        assert!(session.engine.ice().local_ufrag() == initial);
        let remote = session.engine.ice().remote_credentials().unwrap();
        assert!(remote.ufrag == "remoteUfrag" && remote.pwd == "remotePassword1234567890");
    }
    let ordinary = format!("{new}{media}{old}");
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some(&tag)), &ordinary, || unreachable!()),
        Ok(WebRtcPatchSessionResponse::NoContent)
    ));
    let partial = format!("{old}{media}a=ice-ufrag:changedUfrag\r\n");
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some("*")), &partial, || unreachable!()),
        Err(WebRtcSignalingError::BadRequest(_))
    ));
    assert!(session.engine.ice().local_ufrag() == initial);
    let restart = format!("{old}{media}{new}");
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some("*")), &restart, || Ok(())),
        Ok(WebRtcPatchSessionResponse::IceRestart { .. })
    ));
    let active = session.engine.ice().remote_credentials().unwrap();
    assert!(active.ufrag == "changedUfrag" && active.pwd == "changedPassword1234567890");
}

#[tokio::test]
async fn ice_patch_requires_a_matching_generation_and_authorizes_restart_before_mutation() {
    use IcePatchCondition::Http;

    let (center, _task) = spawn_center();
    let now = Instant::now();
    let cert = ServerCertificate::generate().unwrap();
    let (mut session, _, initial, _, _commands, _notify) =
        build_test_session(&center, now, &cert, None, SetupRole::Passive).await;
    let ordinary = "a=ice-ufrag:remoteUfrag\r\na=ice-pwd:remotePassword1234567890\r\na=mid:0\r\n";
    let restart = "a=ice-ufrag:changedUfrag\r\na=ice-pwd:changedPassword1234567890\r\na=mid:0\r\n";
    let tag = format!("\"{initial}\"");
    let list = format!("W/{tag}, \"old,tag\", {tag}");
    for body in [ordinary, restart] {
        assert!(matches!(
            session
                .engine
                .handle_trickle(now, Http(None), body, || Ok(())),
            Err(WebRtcSignalingError::PreconditionRequired(_))
        ));
        for invalid in [
            initial.clone(),
            format!("W/{tag}"),
            format!("{tag}, *"),
            format!("{tag}, \"unterminated"),
            "\"stale\"".to_owned(),
            "\"*\"".to_owned(),
        ] {
            assert!(matches!(
                session
                    .engine
                    .handle_trickle(now, Http(Some(&invalid)), body, || Ok(())),
                Err(WebRtcSignalingError::PreconditionFailed(_))
            ));
        }
    }
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some("*")), ordinary, || unreachable!()),
        Err(WebRtcSignalingError::PreconditionFailed(_))
    ));
    for valid in [&tag, &list] {
        assert!(matches!(
            session
                .engine
                .handle_trickle(now, Http(Some(valid)), ordinary, || unreachable!()),
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
    }
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some("*")), restart, || Err(
                WebRtcSignalingError::Forbidden
            )),
        Err(WebRtcSignalingError::Forbidden)
    ));
    assert_eq!(session.engine.ice().local_ufrag(), initial);
    assert!(session.engine.pop_event().is_none());
    let WebRtcPatchSessionResponse::IceRestart { new_etag, .. } = session
        .engine
        .handle_trickle(now, Http(Some("*")), restart, || Ok(()))
        .unwrap()
    else {
        panic!("restart must rotate the ICE generation")
    };
    assert_ne!(new_etag, initial);
    assert_eq!(session.engine.ice().local_ufrag(), new_etag);
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some(&tag)), restart, || unreachable!()),
        Err(WebRtcSignalingError::PreconditionFailed(_))
    ));
    assert!(matches!(
        session.engine.handle_trickle(
            now,
            Http(Some(&format!("\"{new_etag}\""))),
            restart,
            || unreachable!()
        ),
        Ok(WebRtcPatchSessionResponse::NoContent)
    ));
    // A matching strong condition also satisfies HTTP preconditions for
    // peers which did not use the mandated wildcard when restarting.
    let current = format!("\"prior\", \"{new_etag}\"");
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, Http(Some(&current)), ordinary, || Ok(())),
        Ok(WebRtcPatchSessionResponse::IceRestart { .. })
    ));
}

#[tokio::test]
async fn ice_patch_websocket_keeps_its_optional_token_and_authorized_restart_contract() {
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (mut session, _, initial, _, _commands, _notify) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
    let mut patch = |token: Option<&str>, body: &str| {
        let (responder, mut result) = webrtc_signaling::server::test_reply();
        session.patch(
            &mut None,
            &patch_grant(),
            token,
            WebRtcPatchPayload::WebSocketTrickle(body.into()),
            responder,
        );
        result.try_recv().unwrap()
    };
    let ordinary = "a=mid:0\r\na=end-of-candidates\r\n";
    for token in [None, Some("*"), Some(initial.as_str())] {
        assert!(matches!(
            patch(token, ordinary),
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
    }
    let restart = "a=ice-ufrag:changedUfrag\r\na=ice-pwd:changedPassword1234567890\r\na=mid:0\r\n";
    assert!(matches!(
        patch(None, restart),
        Err(WebRtcSignalingError::PreconditionRequired(_))
    ));
    assert!(matches!(
        patch(Some("*"), restart),
        Err(WebRtcSignalingError::PreconditionFailed(_))
    ));
    let WebRtcPatchSessionResponse::IceRestart { new_etag, .. } =
        patch(Some(&initial), restart).unwrap()
    else {
        panic!("WebSocket restart must return the new token")
    };
    assert_ne!(new_etag, initial);
    assert!(matches!(
        patch(Some(&initial), ordinary),
        Err(WebRtcSignalingError::PreconditionFailed(_))
    ));
    assert!(matches!(
        patch(Some(&new_etag), ordinary),
        Ok(WebRtcPatchSessionResponse::NoContent)
    ));
}

#[tokio::test]
async fn ice_restart_udp_snapshots_established_path_before_credentials_retire() {
    let (center, _task) = spawn_center();
    let t0 = Instant::now();
    let (mut session, peer, mut notices) = active_dtls_session(&center, t0, false).await;
    assert!(session.engine.can_send_media());
    assert!(!session.engine.ice().generation_nominated());
    let mut outbound = WriteQueue::default();
    session.drain_engine(&mut outbound).unwrap();

    let now = t0 + Duration::from_millis(100);
    let previous = format!("\"{}\"", session.engine.ice().local_ufrag());
    let restart = "a=ice-ufrag:changedUfrag\r\na=ice-pwd:changedPassword1234567890\r\na=mid:0\r\n";
    session
        .engine
        .handle_trickle(
            now,
            IcePatchCondition::Http(Some(&previous)),
            restart,
            || Ok(()),
        )
        .unwrap();
    let until = session
        .engine
        .ice()
        .previous_credentials_deadline()
        .unwrap();
    session.drain_engine(&mut outbound).unwrap();
    let notice = notices.try_recv().unwrap();

    // A normal check with the new credentials retires the old username,
    // but cannot change the already queued media deadline.
    let check = |session: &WebRtcSession, nominate| {
        let ice = session.engine.ice();
        make_stun_binding(ice.local_ufrag(), "changedUfrag", ice.local_pwd(), nominate)
    };
    let other = "127.0.0.1:54322".parse().unwrap();
    let stun = check(&session, false);
    session
        .engine
        .handle_packet(now, TransportId::UdpV4, other, &stun)
        .unwrap();
    assert!(
        session
            .engine
            .ice()
            .previous_credentials_deadline()
            .is_none()
    );
    assert_eq!(
        session.engine.active_route(),
        Some((TransportId::UdpV4, peer))
    );
    assert!(matches!(notice, SessionNotify::UfragRotated {
        previous_udp: Some((addr, deadline)), ..
    } if addr == peer && deadline == until));
    assert!(matches!(
        session.engine.pop_event(),
        Some(WebRtcPeerEvent::UfragRetired(_))
    ));

    // Same-address nomination confirms the direct path. Selecting a TCP
    // path afterwards must release the direct address at the dispatcher.
    let stun = check(&session, true);
    session
        .engine
        .handle_packet(now, TransportId::UdpV4, peer, &stun)
        .unwrap();
    assert!(
        matches!(session.engine.pop_event(), Some(WebRtcPeerEvent::PeerAddrBound(addr)) if addr == peer)
    );
    let stun = check(&session, true);
    session
        .engine
        .handle_packet(now, TransportId::Tcp(7), other, &stun)
        .unwrap();
    assert!(matches!(
        session.engine.pop_event(),
        Some(WebRtcPeerEvent::PeerAddrUnbound)
    ));
    assert_eq!(
        session.engine.active_route(),
        Some((TransportId::Tcp(7), other))
    );
}

#[tokio::test]
async fn delete_rejects_already_queued_controls_without_mutating_the_session() {
    let (center, _task) = spawn_center();
    let cert = ServerCertificate::generate().unwrap();
    let (mut session, _, ufrag, _, commands, _notify) =
        build_test_session(&center, Instant::now(), &cert, None, SetupRole::Passive).await;
    let tag = format!("\"{ufrag}\"");
    let now = Instant::now();
    let ordinary = "a=ice-ufrag:remoteUfrag\r\na=ice-pwd:remotePassword1234567890\r\na=mid:0\r\n";
    assert!(matches!(
        session.engine.handle_trickle(
            now,
            IcePatchCondition::Http(Some(&tag)),
            ordinary,
            || panic!("unchanged credentials do not require restart")
        ),
        Ok(WebRtcPatchSessionResponse::NoContent)
    ));
    let restart = "a=ice-ufrag:changedUfrag\r\na=ice-pwd:changedPassword1234567890\r\na=mid:0\r\n";
    assert!(matches!(
        session
            .engine
            .handle_trickle(now, IcePatchCondition::Http(None), restart, || Err(
                WebRtcSignalingError::Forbidden
            )),
        Err(WebRtcSignalingError::Forbidden)
    ));
    let (responder, result) = webrtc_signaling::server::test_reply();
    commands
        .try_send(SessionCommand::SelectLayer {
            encoding_id: None,
            responder,
        })
        .unwrap();
    session.cancel.cancel();
    session.run().await;
    assert!(matches!(
        result.await.unwrap(),
        Err(WebRtcSignalingError::NotFound(_))
    ));
}

#[tokio::test]
async fn dedicated_turn_sockets_use_their_own_address_family() {
    for ipv6 in [false, true] {
        if ipv6 && UdpSocket::bind("[::1]:0").await.is_err() {
            continue;
        }
        let a = bind_ephemeral_turn_udp(ipv6).unwrap();
        let b = bind_ephemeral_turn_udp(ipv6).unwrap();
        assert_eq!(a.local_addr().unwrap().is_ipv6(), ipv6);
        assert_ne!(
            a.local_addr().unwrap().port(),
            b.local_addr().unwrap().port()
        );
    }
}
