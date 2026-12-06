use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    primitives::{
        ALPN_H3, ALPN_MOQT, FullTrackName, GroupId, MoqtVersion, ObjectId, PublisherPriority,
        RequestId, TrackAlias, TrackNamespace,
    },
    transport::{
        error_codes::{SessionErrorCode, StreamResetErrorCode},
        messages::{
            ControlStreamMessage, PublishRequest, RequestStreamMessage, SetupMessage,
            SubscribeRequest,
        },
        params::{GroupOrder, SetupOption},
    },
    webtransport::{H3Frame, H3UniStreamType, qpack::HeaderField, write_wt_bi_header},
};
use quinn_proto::{
    ClientConfig as QuinnClientConfig, DatagramEvent, Dir, Endpoint, EndpointConfig, Side, StreamId,
};
use rustls::{
    ClientConfig as RustlsClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use tokio_util::bytes::{Bytes, BytesMut};

use crate::{
    cert::build_quic_server_config,
    config::MoqServerConfig,
    engine::{
        connection_driver::QuicMoqConnectionDriver,
        moqt_engine::{MoqtEngineConfig, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction},
        underlay_engine::MoqUnderlayKind,
    },
};

#[derive(Debug)]
struct CertSha256PinVerifier {
    expected_sha256_hex: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for CertSha256PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = utils::crypto::hash::sha256_hash(end_entity.as_ref());
        let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if actual == self.expected_sha256_hex {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(
                "certificate SHA-256 hash mismatch".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[test]
fn test_sans_io_moqt_engine_timeout_and_protocol_guards() {
    let t0 = Instant::now();
    let mut engine = MoqtSessionEngine::new(
        t0,
        MoqtVersion::Draft23,
        None,
        MoqtEngineConfig {
            setup_timeout: Duration::from_secs(3),
            max_pending_video_groups: 2,
            server_implementation: "yams-test".into(),
        },
    );

    // 1. Setup timeout fires deterministically at t0 + 3s
    engine.handle_timeout(t0 + Duration::from_secs(2));
    assert!(engine.poll().actions.is_empty());

    engine.handle_timeout(t0 + Duration::from_secs(3));
    let poll = engine.poll();
    assert!(matches!(
        poll.actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::ControlMessageTimeout,
            ..
        }]
    ));

    // 2. Odd client RequestId triggers InvalidRequestId
    let mut engine2 = MoqtSessionEngine::new(t0, MoqtVersion::Draft23, None, Default::default());
    let ctrl_sid = StreamId::new(Side::Client, Dir::Bi, 0);
    let mut setup_bytes = BytesMut::new();
    ControlStreamMessage::Setup(SetupMessage {
        options: vec![SetupOption::Path("/moq/live/cam".into())],
    })
    .encode(&mut setup_bytes)
    .unwrap();
    engine2.handle_bi_stream_data(ctrl_sid, &setup_bytes, false);
    let p_setup = engine2.poll();
    assert!(
        p_setup
            .events
            .iter()
            .any(|e| matches!(e, MoqtSessionEvent::SetupCompleted { .. }))
    );

    let bad_req_sid = StreamId::new(Side::Client, Dir::Bi, 1);
    let mut bad_sub = BytesMut::new();
    RequestStreamMessage::Subscribe(SubscribeRequest {
        request_id: RequestId(1), // Illegal odd RequestId from client!
        track: FullTrackName::new(TrackNamespace::from_yams_stream("live", "cam"), "video"),
        parameters: vec![],
    })
    .encode(&mut bad_sub)
    .unwrap();
    engine2.handle_bi_stream_data(bad_req_sid, &bad_sub, false);
    let p_bad = engine2.poll();
    assert!(matches!(
        p_bad.actions.as_slice(),
        [MoqtTransportAction::CloseSession {
            code: SessionErrorCode::InvalidRequestId,
            ..
        }]
    ));

    // 3. Duplicate inbound TrackAlias triggers DuplicateTrackAlias
    let mut engine3 = MoqtSessionEngine::new(t0, MoqtVersion::Draft23, None, Default::default());
    engine3.handle_bi_stream_data(ctrl_sid, &setup_bytes, false);
    let _ = engine3.poll();

    let pub_sid_a = StreamId::new(Side::Client, Dir::Bi, 1);
    let mut pub_a = BytesMut::new();
    let ns = TrackNamespace::from_yams_stream("live", "cam");
    RequestStreamMessage::Publish(PublishRequest {
        request_id: RequestId(0),
        track: FullTrackName::new(ns.clone(), "video"),
        track_alias: TrackAlias(9),
        group_order: GroupOrder::Ascending,
        largest_location: None,
        forward: true,
        parameters: vec![],
    })
    .encode(&mut pub_a)
    .unwrap();
    engine3.handle_bi_stream_data(pub_sid_a, &pub_a, false);
    let _ = engine3.poll();
    engine3.accept_publish(
        RequestId(0),
        FullTrackName::new(ns.clone(), "video"),
        TrackAlias(9),
    );
    let _ = engine3.poll();

    // Registering another track with same TrackAlias(9) must close session with DuplicateTrackAlias
    engine3.accept_publish(RequestId(2), FullTrackName::new(ns, "audio"), TrackAlias(9));
    let p_dup = engine3.poll();
    assert!(p_dup.actions.iter().any(|a| matches!(
        a,
        MoqtTransportAction::CloseSession {
            code: SessionErrorCode::DuplicateTrackAlias,
            ..
        }
    )));
}

#[test]
fn test_sans_io_slow_consumer_stale_video_group_reset() {
    let t0 = Instant::now();
    let mut engine = MoqtSessionEngine::new(
        t0,
        MoqtVersion::Draft23,
        None,
        MoqtEngineConfig {
            setup_timeout: Duration::from_secs(5),
            max_pending_video_groups: 2,
            server_implementation: "yams-test".into(),
        },
    );

    let video_alias = TrackAlias(1);
    let audio_alias = TrackAlias(2);

    // Push Audio Group 0 -> never evicted by video backpressure
    let audio_obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Audio,
        group_id: GroupId(0),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(32),
        properties: vec![],
        payload: Bytes::from_static(b"opus"),
        is_keyframe: true,
    };
    engine.send_subgroup_object(audio_alias, &audio_obj, GroupOrder::Descending);
    let p_aud = engine.poll();
    if let MoqtTransportAction::OpenUniDataStream { context, .. } = &p_aud.actions[0] {
        engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 0));
    }

    // Push Video Group 0 and Group 1 (within max_pending_video_groups == 2)
    for g in 0..2u64 {
        let vobj = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(g),
            object_id: ObjectId(0),
            publisher_priority: PublisherPriority(96),
            properties: vec![],
            payload: Bytes::from_static(b"idr"),
            is_keyframe: true,
        };
        engine.send_subgroup_object(video_alias, &vobj, GroupOrder::Descending);
        let p = engine.poll();
        if let MoqtTransportAction::OpenUniDataStream { context, .. } = &p.actions[0] {
            engine
                .register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, g + 1));
        }
    }
    assert_eq!(engine.groups_reset_dropped(), 0);

    // Push Video Group 2 without finishing Group 0 -> must immediately ResetStream Group 0 (StreamId Uni 1)!
    let vobj2 = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(2),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![],
        payload: Bytes::from_static(b"idr-new"),
        is_keyframe: true,
    };
    engine.send_subgroup_object(video_alias, &vobj2, GroupOrder::Descending);
    let p2 = engine.poll();
    assert_eq!(engine.groups_reset_dropped(), 1);
    assert!(p2.actions.contains(&MoqtTransportAction::ResetStream {
        stream_id: StreamId::new(Side::Server, Dir::Uni, 1),
        code: StreamResetErrorCode::DeliveryTimeout,
    }));

    // Even when Group 1 and Group 2 call `finish_subgroup` (`GroupEnded`), if their bytes are still
    // blocked in QUIC flow-control (`notify_uni_stream_flushed` not yet called), Group 3 MUST still
    // reset Group 1 (`StreamId Uni 2`)!
    if let Some(MoqtTransportAction::OpenUniDataStream { context, .. }) = p2
        .actions
        .iter()
        .find(|a| matches!(a, MoqtTransportAction::OpenUniDataStream { .. }))
    {
        engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 3));
    }
    engine.finish_subgroup(video_alias, GroupId(1));
    engine.finish_subgroup(video_alias, GroupId(2));
    let _ = engine.poll();

    let vobj3 = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(3),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![],
        payload: Bytes::from_static(b"idr-g3"),
        is_keyframe: true,
    };
    engine.send_subgroup_object(video_alias, &vobj3, GroupOrder::Descending);
    let p3 = engine.poll();
    assert_eq!(engine.groups_reset_dropped(), 2);
    assert!(p3.actions.contains(&MoqtTransportAction::ResetStream {
        stream_id: StreamId::new(Side::Server, Dir::Uni, 2),
        code: StreamResetErrorCode::DeliveryTimeout,
    }));

    // Once Group 2 flushes cleanly (`notify_uni_stream_flushed`), Group 4 will NOT reset Group 3
    if let Some(MoqtTransportAction::OpenUniDataStream { context, .. }) = p3
        .actions
        .iter()
        .find(|a| matches!(a, MoqtTransportAction::OpenUniDataStream { .. }))
    {
        engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 4));
    }
    engine.notify_uni_stream_flushed(StreamId::new(Side::Server, Dir::Uni, 3));
    engine.finish_subgroup(video_alias, GroupId(3));
    engine.notify_uni_stream_flushed(StreamId::new(Side::Server, Dir::Uni, 4));

    let vobj4 = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(4),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![],
        payload: Bytes::from_static(b"idr-g4"),
        is_keyframe: true,
    };
    engine.send_subgroup_object(video_alias, &vobj4, GroupOrder::Descending);
    let _ = engine.poll();
    assert_eq!(engine.groups_reset_dropped(), 2);
}

#[test]
#[allow(deprecated)]
fn test_in_memory_quinn_proto_dual_underlay_raw_quic_and_webtransport() {
    let mut t = Instant::now();
    let cfg = MoqServerConfig::default();
    let (server_quic_cfg, cert_resolver) = build_quic_server_config(&cfg).unwrap();
    let cert_hash = cert_resolver.hashes_handle().current_sha256_hashes()[0].clone();
    assert_eq!(cert_hash.len(), 64);

    let server_addr: SocketAddr = "127.0.0.1:4443".parse().unwrap();
    let client_addr: SocketAddr = "127.0.0.1:55000".parse().unwrap();

    for alpn in [ALPN_MOQT, ALPN_H3] {
        let mut server_ep = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(server_quic_cfg.clone())),
            true,
            None,
        );
        let mut client_ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut client_tls = RustlsClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(CertSha256PinVerifier {
                expected_sha256_hex: cert_hash.clone(),
                provider,
            }))
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![alpn.to_vec()];
        let quic_client_crypto =
            quinn_proto::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
        let client_cfg = QuinnClientConfig::new(Arc::new(quic_client_crypto));

        let (client_ch, mut client_conn) = client_ep
            .connect(t, client_cfg, server_addr, "localhost")
            .unwrap();

        let mut server_driver: Option<(quinn_proto::ConnectionHandle, QuicMoqConnectionDriver)> =
            None;
        let mut scratch = Vec::with_capacity(65536);
        let mut resp_buf = Vec::with_capacity(4096);
        let mut client_sent_setup = false;
        let mut server_setup_done = false;

        for _step in 0..40 {
            t += Duration::from_millis(1);

            // Client -> Server packets
            loop {
                scratch.clear();
                let Some(tx) = client_conn.poll_transmit(t, 1, &mut scratch) else {
                    break;
                };
                let pkt = BytesMut::from(&scratch[..tx.size]);
                resp_buf.clear();
                if let Some(ev) = server_ep.handle(
                    t,
                    client_addr,
                    Some(server_addr.ip()),
                    None,
                    pkt,
                    &mut resp_buf,
                ) {
                    match ev {
                        DatagramEvent::NewConnection(inc) => {
                            let (sch, sconn) =
                                server_ep.accept(inc, t, &mut resp_buf, None).unwrap();
                            server_driver = Some((
                                sch,
                                QuicMoqConnectionDriver::new(
                                    sconn,
                                    "/moq",
                                    MoqtEngineConfig::default(),
                                ),
                            ));
                        }
                        DatagramEvent::ConnectionEvent(_, cev) => {
                            if let Some((_, drv)) = &mut server_driver {
                                drv.handle_connection_event(cev);
                            }
                        }
                        DatagramEvent::Response(_) => {}
                    }
                }
            }

            // Drive server Sans-I/O stack
            if let Some((sch, drv)) = &mut server_driver {
                let dpoll = drv.drive(t);
                for ep_ev in dpoll.endpoint_events {
                    if let Some(rev) = server_ep.handle_event(*sch, ep_ev) {
                        drv.handle_connection_event(rev);
                    }
                }
                for mev in dpoll.moqt_events {
                    if matches!(mev, MoqtSessionEvent::SetupCompleted { .. }) {
                        server_setup_done = true;
                    }
                }

                // Server -> Client packets
                while let Some(tx) = drv.poll_transmit(t, 1, &mut scratch) {
                    let pkt = BytesMut::from(&scratch[..tx.size]);
                    resp_buf.clear();
                    if let Some(DatagramEvent::ConnectionEvent(_, cev)) = client_ep.handle(
                        t,
                        server_addr,
                        Some(client_addr.ip()),
                        None,
                        pkt,
                        &mut resp_buf,
                    ) {
                        client_conn.handle_event(cev);
                    }
                }
            }

            // Drive client connection & initiate MOQT SETUP once connected
            while let Some(cev) = client_conn.poll() {
                if matches!(cev, quinn_proto::Event::Connected) && !client_sent_setup {
                    client_sent_setup = true;
                    let mut setup_msg = BytesMut::new();
                    ControlStreamMessage::Setup(SetupMessage {
                        options: vec![
                            SetupOption::Path("/moq/live/demo".into()),
                            SetupOption::MoqtImplementation("test-client".into()),
                        ],
                    })
                    .encode(&mut setup_msg)
                    .unwrap();

                    if alpn == ALPN_MOQT {
                        let c_bi = client_conn.streams().open(Dir::Bi).unwrap();
                        client_conn.send_stream(c_bi).write(&setup_msg).unwrap();
                    } else {
                        // WebTransport over H3: send H3 control stream + Extended CONNECT + WT bi-stream
                        let c_uni = client_conn.streams().open(Dir::Uni).unwrap();
                        client_conn
                            .send_stream(c_uni)
                            .write(&H3Frame::encode_server_control_stream_init())
                            .unwrap();

                        let connect_bi = client_conn.streams().open(Dir::Bi).unwrap();
                        let mut h3_req = BytesMut::new();
                        H3Frame::Headers(vec![
                            HeaderField::new(":method", "CONNECT"),
                            HeaderField::new(":protocol", "webtransport"),
                            HeaderField::new(":scheme", "https"),
                            HeaderField::new(":authority", "localhost:4443"),
                            HeaderField::new(":path", "/moq/live/demo"),
                            HeaderField::new("wt-available-protocols", "\"moqt-23\""),
                        ])
                        .encode(&mut h3_req)
                        .unwrap();
                        client_conn.send_stream(connect_bi).write(&h3_req).unwrap();

                        let wt_ctrl_bi = client_conn.streams().open(Dir::Bi).unwrap();
                        let mut wt_payload = BytesMut::new();
                        write_wt_bi_header(u64::from(connect_bi), &mut wt_payload).unwrap();
                        wt_payload.extend_from_slice(&setup_msg);
                        client_conn
                            .send_stream(wt_ctrl_bi)
                            .write(&wt_payload)
                            .unwrap();
                    }
                }
            }

            while let Some(ep_ev) = client_conn.poll_endpoint_events() {
                if let Some(rev) = client_ep.handle_event(client_ch, ep_ev) {
                    client_conn.handle_event(rev);
                }
            }

            if server_setup_done {
                break;
            }
        }

        assert!(
            server_setup_done,
            "MOQT SETUP failed to complete over ALPN {:?}",
            String::from_utf8_lossy(alpn)
        );
        let (_, drv) = server_driver.unwrap();
        let expected_kind = if alpn == ALPN_H3 {
            MoqUnderlayKind::WebTransport
        } else {
            MoqUnderlayKind::RawQuic
        };
        assert_eq!(drv.underlay_kind(), Some(expected_kind));
        assert_eq!(H3UniStreamType::WebTransport.to_wire(), 0x54);
    }
}
