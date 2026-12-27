mod objects;

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use moq_adapter::egress::{FetchWindow, MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    primitives::{
        ALPN_H3, ALPN_MOQT, FullTrackName, GroupId, Location, MoqtVersion, ObjectId,
        PublisherPriority, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::FetchObjectRecord,
        error_codes::{SessionErrorCode, StreamResetErrorCode},
        messages::{
            ControlStreamMessage, PublishRequest, RequestStreamMessage, SetupMessage,
            SubscribeRequest,
        },
        params::{GroupOrder, LocationFilter, SetupOption},
    },
    webtransport::H3UniStreamType,
};
use moq_proto::tls::{MoqCertVerification, build_quic_client_config};
use moq_quinn_proto::{
    ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig, Side, StreamId,
};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::WireEncode;

use crate::{
    cert::build_quic_server_config,
    config::MoqServerConfig,
    engine::{
        connection_driver::QuicMoqConnectionDriver,
        moqt_engine::{
            MoqtEngineConfig, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction,
            OutboundUniContext,
        },
        underlay_engine::MoqUnderlayKind,
    },
};

pub(crate) fn open_control(engine: &mut MoqtSessionEngine) {
    let actions = engine.poll().actions;
    let [
        MoqtTransportAction::OpenUniDataStream {
            context: context @ OutboundUniContext::Control,
            fin: false,
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("missing server SETUP stream: {actions:?}");
    };
    engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 0));
}

fn complete_setup(engine: &mut MoqtSessionEngine) {
    open_control(engine);
    let ctrl_sid = StreamId::new(Side::Client, Dir::Uni, 0);
    let setup_bytes = ControlStreamMessage::Setup(SetupMessage {
        options: vec![
            SetupOption::Path("/moq/live/cam".into()),
            SetupOption::Authority("localhost".into()),
        ],
    })
    .encode_to_bytes()
    .unwrap();
    engine.handle_uni_stream_data(ctrl_sid, &setup_bytes, false);
    let p_setup = engine.poll();
    assert!(
        p_setup
            .events
            .iter()
            .any(|e| matches!(e, MoqtSessionEvent::SetupCompleted { .. }))
    );
}

fn subscribe_track(engine: &mut MoqtSessionEngine, index: u64, name: &str) -> TrackAlias {
    let request_id = RequestId(2 * index);
    let track = FullTrackName::new(TrackNamespace::from_yams_stream("live", "cam"), name);
    let request = RequestStreamMessage::Subscribe(SubscribeRequest {
        request_id,
        track: track.clone(),
        parameters: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    engine.handle_bi_stream_data(StreamId::new(Side::Client, Dir::Bi, index), &request, false);
    let alias = engine
        .accept_subscribe(request_id, &track, None, vec![])
        .unwrap();
    engine.poll();
    alias
}

#[test]
fn test_sans_io_moqt_engine_timeout_and_protocol_guards() {
    let t0 = Instant::now();
    let mut engine = MoqtSessionEngine::try_new(
        t0,
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        MoqtEngineConfig {
            setup_timeout: Duration::from_secs(3),
            server_implementation: "yams-test".into(),
            ..Default::default()
        },
    )
    .unwrap();

    open_control(&mut engine);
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
    let mut engine2 = MoqtSessionEngine::try_new(
        t0,
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        Default::default(),
    )
    .unwrap();
    complete_setup(&mut engine2);

    let bad_req_sid = StreamId::new(Side::Client, Dir::Bi, 1);
    let bad_sub = RequestStreamMessage::Subscribe(SubscribeRequest {
        request_id: RequestId(1), // Illegal odd RequestId from client!
        track: FullTrackName::new(TrackNamespace::from_yams_stream("live", "cam"), "video"),
        parameters: vec![],
    })
    .encode_to_bytes()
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
    let mut engine3 = MoqtSessionEngine::try_new(
        t0,
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        Default::default(),
    )
    .unwrap();
    complete_setup(&mut engine3);

    let ns = TrackNamespace::from_yams_stream("live", "cam");
    let mut publish = |stream_index, request_id, name: &str| {
        let sid = StreamId::new(Side::Client, Dir::Bi, stream_index);
        let bytes = RequestStreamMessage::Publish(PublishRequest {
            request_id,
            track: FullTrackName::new(ns.clone(), name),
            track_alias: TrackAlias(9),
            track_properties: vec![],
            parameters: vec![],
        })
        .encode_to_bytes()
        .unwrap();
        engine3.handle_bi_stream_data(sid, &bytes, false);
        let mut poll = engine3.poll();
        let Some(MoqtSessionEvent::PublishRequested { request, .. }) = poll.events.pop() else {
            return poll;
        };
        engine3.accept_publish(request.request_id, request.track, request.track_alias);
        engine3.poll()
    };
    let first = publish(1, RequestId(0), "video");
    assert!(matches!(
        first.actions.as_slice(),
        [MoqtTransportAction::WriteStream { fin: false, .. }]
    ));

    let p_dup = publish(2, RequestId(2), "audio");
    assert!(p_dup.actions.iter().any(|a| matches!(
        a,
        MoqtTransportAction::CloseSession {
            code: SessionErrorCode::DuplicateTrackAlias,
            ..
        }
    )));
}

#[test]
fn single_pending_video_group_evicts_on_the_next_group() {
    let config = MoqtEngineConfig {
        max_pending_video_groups: std::num::NonZeroUsize::MIN,
        ..Default::default()
    };
    let mut engine = MoqtSessionEngine::try_new(
        Instant::now(),
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        config,
    )
    .unwrap();
    complete_setup(&mut engine);
    let video_alias = subscribe_track(&mut engine, 0, "video");
    for id in 0..=1 {
        let object = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(id),
            object_id: ObjectId(0),
            publisher_priority: PublisherPriority(96),
            properties: vec![],
            payload: Bytes::from_static(b"idr"),
            is_keyframe: true,
        };
        engine
            .send_subgroup_object(video_alias, &object, GroupOrder::Descending)
            .unwrap();
        assert_eq!(engine.groups_reset_dropped(), id);
    }
}

#[tokio::test]
async fn preparation_owns_the_actual_port_and_releases_it_on_drop_or_cancellation() {
    use crate::{config::CertificateSource, errors::MoqServerError, server::MoqServer};
    use tokio_util::sync::CancellationToken;

    let center = stream_center::stream_center::StreamCenter::new();
    let config = MoqServerConfig {
        address: "127.0.0.1".parse().unwrap(),
        port: 0,
        ..Default::default()
    };
    let stop = CancellationToken::new();
    let prepared = MoqServer::new(
        config.clone(),
        center.handle(),
        server_utils::auth::AdmissionService::local_development(),
    )
    .prepare(&stop)
    .await
    .unwrap();
    let address = (config.address, prepared.bound_port());
    assert_ne!(address.1, 0);
    assert!(tokio::net::UdpSocket::bind(address).await.is_err());
    let occupied = MoqServer::new(
        MoqServerConfig {
            port: address.1,
            ..config.clone()
        },
        center.handle(),
        server_utils::auth::AdmissionService::local_development(),
    )
    .prepare(&stop)
    .await
    .err()
    .unwrap();
    let report = yams_diagnostics::DiagnosticReport::capture(&occupied);
    assert_eq!(report.code(), "io.address_in_use");
    assert!(report.to_string().contains(&format!("port={}", address.1)));
    drop(prepared);
    let missing = MoqServerConfig {
        port: address.1,
        certificate: CertificateSource::try_from((
            Some("missing-SECRET.pem".into()),
            Some("SECRET.key".into()),
        ))
        .unwrap(),
        ..config
    };
    let result = MoqServer::new(
        missing.clone(),
        center.handle(),
        server_utils::auth::AdmissionService::local_development(),
    )
    .prepare(&stop)
    .await;
    assert!(matches!(&result, Err(MoqServerError::Tls(_))));
    let error = result.err().unwrap();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "io.not_found");
    let open = &report.frames()[0];
    assert_eq!(open.operation(), "moq.pem.open");
    assert_eq!(open.variant(), Some("MoqServerError::Tls"));
    assert!(matches!(
        open.fields(),
        [yams_diagnostics::Field {
            key: "role",
            value: yams_diagnostics::Value::Label("certificate" | "private_key"),
        }]
    ));
    assert!(yams_diagnostics::find_source::<std::io::Error>(&error).is_some());
    assert!(!format!("{error} {error:?} {report}").contains("SECRET"));
    stop.cancel();
    assert!(matches!(
        MoqServer::new(
            missing,
            center.handle(),
            server_utils::auth::AdmissionService::local_development()
        )
        .prepare(&stop)
        .await,
        Err(MoqServerError::Cancelled)
    ));
    tokio::net::UdpSocket::bind(address).await.unwrap();
}

#[test]
fn test_sans_io_slow_consumer_stale_video_group_reset() {
    let t0 = Instant::now();
    let mut engine = MoqtSessionEngine::try_new(
        t0,
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        MoqtEngineConfig {
            setup_timeout: Duration::from_secs(5),
            server_implementation: "yams-test".into(),
            ..Default::default()
        },
    )
    .unwrap();

    complete_setup(&mut engine);
    let video_alias = subscribe_track(&mut engine, 0, "video");
    let audio_alias = subscribe_track(&mut engine, 1, "audio");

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
    engine
        .send_subgroup_object(audio_alias, &audio_obj, GroupOrder::Descending)
        .unwrap();
    let p_aud = engine.poll();
    if let MoqtTransportAction::OpenUniDataStream { context, .. } = &p_aud.actions[0] {
        engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 1));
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
        engine
            .send_subgroup_object(video_alias, &vobj, GroupOrder::Descending)
            .unwrap();
        let p = engine.poll();
        if let MoqtTransportAction::OpenUniDataStream { context, .. } = &p.actions[0] {
            engine
                .register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, g + 2));
        }
    }
    assert_eq!(engine.groups_reset_dropped(), 0);

    // Push Video Group 2 without finishing Group 0 -> must immediately ResetStream Group 0 (StreamId Uni 2)!
    let vobj2 = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(2),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![],
        payload: Bytes::from_static(b"idr-new"),
        is_keyframe: true,
    };
    engine
        .send_subgroup_object(video_alias, &vobj2, GroupOrder::Descending)
        .unwrap();
    let p2 = engine.poll();
    assert_eq!(engine.groups_reset_dropped(), 1);
    assert!(p2.actions.contains(&MoqtTransportAction::ResetStream {
        stream_id: StreamId::new(Side::Server, Dir::Uni, 2),
        code: StreamResetErrorCode::Cancelled,
    }));

    // Even when Group 1 and Group 2 call `finish_subgroup` (`GroupEnded`), if their bytes are still
    // blocked in QUIC flow-control (`notify_uni_stream_flushed` not yet called), Group 3 MUST still
    // reset Group 1 (`StreamId Uni 3`)!
    if let Some(MoqtTransportAction::OpenUniDataStream { context, .. }) = p2
        .actions
        .iter()
        .find(|a| matches!(a, MoqtTransportAction::OpenUniDataStream { .. }))
    {
        engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 4));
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
    engine
        .send_subgroup_object(video_alias, &vobj3, GroupOrder::Descending)
        .unwrap();
    let p3 = engine.poll();
    assert_eq!(engine.groups_reset_dropped(), 2);
    assert!(p3.actions.contains(&MoqtTransportAction::ResetStream {
        stream_id: StreamId::new(Side::Server, Dir::Uni, 3),
        code: StreamResetErrorCode::Cancelled,
    }));

    // Once Group 2 flushes cleanly (`notify_uni_stream_flushed`), Group 4 will NOT reset Group 3
    if let Some(MoqtTransportAction::OpenUniDataStream { context, .. }) = p3
        .actions
        .iter()
        .find(|a| matches!(a, MoqtTransportAction::OpenUniDataStream { .. }))
    {
        engine.register_opened_uni_stream(context, StreamId::new(Side::Server, Dir::Uni, 5));
    }
    engine.notify_uni_stream_flushed(StreamId::new(Side::Server, Dir::Uni, 4));
    engine.finish_subgroup(video_alias, GroupId(3));
    engine.notify_uni_stream_flushed(StreamId::new(Side::Server, Dir::Uni, 5));

    let vobj4 = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(4),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![],
        payload: Bytes::from_static(b"idr-g4"),
        is_keyframe: true,
    };
    engine
        .send_subgroup_object(video_alias, &vobj4, GroupOrder::Descending)
        .unwrap();
    let _ = engine.poll();
    assert_eq!(engine.groups_reset_dropped(), 2);
}

#[tokio::test]
async fn test_in_memory_quinn_proto_dual_underlay_raw_quic_and_webtransport() {
    exercise_dual_underlay(false).await;
}

#[tokio::test]
async fn expired_server_setup_precedes_readable_handshake_without_a_timer_wakeup() {
    exercise_dual_underlay(true).await;
}

async fn exercise_dual_underlay(delay_setup: bool) {
    let mut t = Instant::now();
    let cfg = MoqServerConfig::default();
    let (server_quic_cfg, cert_resolver) = build_quic_server_config(&cfg).await.unwrap();
    let cert_hash = cert_resolver.hashes_handle().current_sha256_hashes()[0].clone();
    assert_eq!(cert_hash.len(), 64);

    let server_addr: SocketAddr = "127.0.0.1:4443".parse().unwrap();
    let client_addr: SocketAddr = "127.0.0.1:55000".parse().unwrap();

    for alpn in [ALPN_MOQT, ALPN_H3] {
        let mut server_ep = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(server_quic_cfg.clone())),
            true,
        );
        let mut client_ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);

        let client_cfg = build_quic_client_config(
            &[alpn.to_vec()],
            MoqCertVerification::PinnedSha256Hex(vec![cert_hash.clone()]),
            Duration::from_secs(15),
            None,
        )
        .unwrap();

        let (client_ch, client_conn) = client_ep
            .connect(t, client_cfg, server_addr, "localhost")
            .unwrap();
        let mut client_driver = QuicMoqConnectionDriver::new_client(
            t,
            client_conn,
            "localhost:4443",
            "/moq/live/demo",
            None,
            true,
            MoqtEngineConfig::default(),
        );

        let mut server_driver: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;
        let mut scratch = Vec::with_capacity(65536);
        let mut resp_buf = Vec::with_capacity(4096);
        let mut server_setup_done = false;
        let mut client_setup_done = false;
        let mut fetch_sent = false;
        let mut fetch_rx_count = 0usize;
        let mut fetch_done = false;

        let ns = TrackNamespace::from_yams_stream("live", "demo");
        let vid_track = FullTrackName::new(ns, "video");

        for _step in 0..50 {
            t += Duration::from_millis(1);

            let cpoll = client_driver.drive(t);
            for ep_ev in cpoll.endpoint_events {
                if let Some(rev) = client_ep.handle_event(client_ch, ep_ev) {
                    client_driver.handle_connection_event(t, rev);
                }
            }
            for mev in cpoll.moqt_events {
                match mev {
                    MoqtSessionEvent::SetupCompleted { .. } => {
                        client_setup_done = true;
                        if !fetch_sent && let Some(moqt) = client_driver.moqt_mut() {
                            fetch_sent = true;
                            let req_id = moqt
                                .send_fetch(
                                    vid_track.clone(),
                                    LocationFilter::None,
                                    SubscriberPriority(64),
                                    GroupOrder::Ascending,
                                    Vec::new(),
                                )
                                .expect("even client RequestId(0)");
                            assert_eq!(req_id, RequestId(0));
                        }
                    }
                    MoqtSessionEvent::InboundFetchObject {
                        record: FetchObjectRecord::Object { payload, .. },
                        ..
                    } => {
                        assert!(!payload.is_empty());
                        fetch_rx_count += 1;
                    }
                    MoqtSessionEvent::FetchStreamFinished { .. } => {
                        fetch_done = true;
                    }
                    _ => {}
                }
            }

            // Client -> Server packets
            while let Some(tx) = client_driver.poll_transmit(t, 1, &mut scratch) {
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
                                    t,
                                    sconn,
                                    "/moq",
                                    MoqtEngineConfig::default(),
                                ),
                            ));
                        }
                        DatagramEvent::ConnectionEvent(_, cev) => {
                            if let Some((_, drv)) = &mut server_driver {
                                drv.handle_connection_event(t, cev);
                            }
                        }
                        DatagramEvent::Response(_) => {}
                    }
                }
            }

            // Drive server Sans-I/O stack
            if let Some((sch, drv)) = &mut server_driver {
                if delay_setup && client_driver.moqt().is_some() {
                    // The datagram branch won the select. SETUP is readable,
                    // but the server was not polled again until after expiry.
                    let late =
                        t + MoqtEngineConfig::default().setup_timeout + Duration::from_millis(1);
                    let poll = drv.drive(late);
                    assert_eq!(
                        poll.close_reason,
                        Some(crate::engine::connection_driver::ConnectionClose::SetupTimeout)
                    );
                    assert!(poll.moqt_events.is_empty());
                    assert!(!drv.moqt().is_some_and(|moqt| moqt.is_setup_completed()));
                    break;
                }
                let dpoll = drv.drive(t);
                for ep_ev in dpoll.endpoint_events {
                    if let Some(rev) = server_ep.handle_event(*sch, ep_ev) {
                        drv.handle_connection_event(t, rev);
                    }
                }
                for mev in dpoll.moqt_events {
                    match mev {
                        MoqtSessionEvent::SetupCompleted { .. } => {
                            server_setup_done = true;
                        }
                        MoqtSessionEvent::FetchRequested { request, .. } => {
                            if let Some(moqt) = drv.moqt_mut() {
                                let objs = vec![PackagedMoqObject {
                                    track: MoqStandardTrackKind::Video,
                                    group_id: GroupId(0),
                                    object_id: ObjectId(0),
                                    publisher_priority: PublisherPriority(96),
                                    properties: Vec::new(),
                                    payload: Bytes::from_static(b"fetched-gop-obj"),
                                    is_keyframe: true,
                                }];
                                moqt.fulfill_fetch(
                                    request.request_id,
                                    GroupOrder::Ascending,
                                    Some(Location::ZERO),
                                    vec![],
                                    &FetchWindow::from_objects(objs),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                let _ = drv.drive(t);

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
                        client_driver.handle_connection_event(t, cev);
                    }
                }
            }

            if server_setup_done && client_setup_done && fetch_done {
                break;
            }
        }

        if delay_setup {
            assert!(client_driver.moqt().is_some(), "client did not send SETUP");
            continue;
        }
        assert!(
            server_setup_done && client_setup_done && fetch_done && fetch_rx_count == 1,
            "MOQT SETUP + FETCH failed over ALPN {:?} (srv={server_setup_done}, cli={client_setup_done}, fetch={fetch_done}, count={fetch_rx_count})",
            String::from_utf8_lossy(alpn)
        );
        let (_, drv) = server_driver.unwrap();
        let expected_kind = if alpn == ALPN_H3 {
            MoqUnderlayKind::WebTransport
        } else {
            MoqUnderlayKind::RawQuic
        };
        assert_eq!(drv.underlay_kind(), Some(expected_kind));
        assert_eq!(client_driver.underlay_kind(), Some(expected_kind));
        assert_eq!(H3UniStreamType::WebTransport.to_wire(), 0x54);

        use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt};

        // A peer controls the application close text. Even a transport-specific
        // TRACE directive must not forward it to a host's diagnostic log.
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_env_filter("trace,quinn_proto::connection=trace")
            .with_writer(logs.writer())
            .finish()
            .with(filter_fn(observability::allow_transport_log));
        tracing::subscriber::with_default(subscriber, || {
            use crate::engine::connection_driver::ConnectionClose;
            let mut drv = drv;
            drv.close(t, 77, "PRIVATE_CLOSE_REASON");
            while let Some(tx) = drv.poll_transmit(t, 1, &mut scratch) {
                resp_buf.clear();
                if let Some(DatagramEvent::ConnectionEvent(_, event)) = client_ep.handle(
                    t,
                    server_addr,
                    Some(client_addr.ip()),
                    None,
                    BytesMut::from(&scratch[..tx.size]),
                    &mut resp_buf,
                ) {
                    client_driver.handle_connection_event(t, event);
                }
            }
            let close = client_driver.drive(t).close_reason.unwrap();
            assert_eq!(close, ConnectionClose::PeerApplication(77));
            tracing::trace!(code = close.label(), "peer closed");
        });
        let output = logs.contents();
        assert!(output.contains("moq.peer_application"));
        assert!(
            !output.contains("PRIVATE_CLOSE_REASON"),
            "raw QUIC reason reached tracing"
        );
    }
}

#[tokio::test]
async fn webtransport_h3_client_stalling_before_extended_connect_times_out_at_setup_timeout() {
    use crate::engine::connection_driver::ConnectionClose;

    let mut t = Instant::now();
    let cfg = MoqServerConfig::default();
    let (server_quic_cfg, cert_resolver) = build_quic_server_config(&cfg).await.unwrap();
    let cert_hash = cert_resolver.hashes_handle().current_sha256_hashes()[0].clone();

    let server_addr: SocketAddr = "127.0.0.1:4443".parse().unwrap();
    let client_addr: SocketAddr = "127.0.0.1:55001".parse().unwrap();

    let mut server_ep = Endpoint::new(
        Arc::new(EndpointConfig::default()),
        Some(Arc::new(server_quic_cfg)),
        true,
    );
    let mut client_ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);
    let client_cfg = build_quic_client_config(
        &[ALPN_H3.to_vec()],
        MoqCertVerification::PinnedSha256Hex(vec![cert_hash]),
        Duration::from_secs(30),
        Some(Duration::from_millis(400)),
    )
    .unwrap();

    // Raw QUIC client connection (`ALPN: h3`) that completes TLS and exchanges keep-alive PINGs,
    // NEVER opening an HTTP/3 Extended CONNECT stream!
    let (client_ch, mut raw_client_conn) = client_ep
        .connect(t, client_cfg, server_addr, "localhost")
        .unwrap();

    let setup_timeout = Duration::from_secs(2);
    let mut server_driver: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;
    let mut scratch = Vec::with_capacity(65536);
    let mut resp_buf = Vec::with_capacity(4096);

    let exchange = |now: Instant,
                    raw_client: &mut moq_quinn_proto::Connection,
                    client_ep: &mut Endpoint,
                    server_ep: &mut Endpoint,
                    server_driver: &mut Option<(ConnectionHandle, QuicMoqConnectionDriver)>,
                    scratch: &mut Vec<u8>,
                    resp_buf: &mut Vec<u8>| {
        for _ in 0..16 {
            let mut moved = false;
            while let Some(ev) = raw_client.poll_endpoint_events() {
                if let Some(rev) = client_ep.handle_event(client_ch, ev) {
                    raw_client.handle_event(rev);
                }
            }
            while let Some(tx) = {
                scratch.clear();
                raw_client.poll_transmit(now, 1, scratch)
            } {
                moved = true;
                resp_buf.clear();
                if let Some(ev) = server_ep.handle(
                    now,
                    client_addr,
                    Some(server_addr.ip()),
                    None,
                    BytesMut::from(&scratch[..tx.size]),
                    resp_buf,
                ) {
                    match ev {
                        DatagramEvent::NewConnection(inc) => {
                            let (sch, sconn) = server_ep.accept(inc, now, resp_buf, None).unwrap();
                            *server_driver = Some((
                                sch,
                                QuicMoqConnectionDriver::new(
                                    now,
                                    sconn,
                                    "/moq",
                                    MoqtEngineConfig {
                                        setup_timeout,
                                        ..Default::default()
                                    },
                                ),
                            ));
                        }
                        DatagramEvent::ConnectionEvent(_, cev) => {
                            if let Some((_, drv)) = server_driver {
                                drv.handle_connection_event(now, cev);
                            }
                        }
                        DatagramEvent::Response(_) => {}
                    }
                }
            }
            if let Some((sch, drv)) = server_driver {
                let dpoll = drv.drive(now);
                for ep_ev in dpoll.endpoint_events {
                    if let Some(rev) = server_ep.handle_event(*sch, ep_ev) {
                        drv.handle_connection_event(now, rev);
                    }
                }
                while let Some(tx) = drv.poll_transmit(now, 1, scratch) {
                    moved = true;
                    resp_buf.clear();
                    if let Some(DatagramEvent::ConnectionEvent(_, cev)) = client_ep.handle(
                        now,
                        server_addr,
                        Some(client_addr.ip()),
                        None,
                        BytesMut::from(&scratch[..tx.size]),
                        resp_buf,
                    ) {
                        raw_client.handle_event(cev);
                    }
                }
            }
            if !moved {
                break;
            }
        }
    };

    exchange(
        t,
        &mut raw_client_conn,
        &mut client_ep,
        &mut server_ep,
        &mut server_driver,
        &mut scratch,
        &mut resp_buf,
    );
    let (_, drv) = server_driver.as_mut().expect("server accepted connection");
    assert_eq!(drv.underlay_kind(), Some(MoqUnderlayKind::WebTransport));
    assert!(drv.moqt().is_none(), "no Extended CONNECT sent yet");
    let expected_deadline = t + setup_timeout;
    assert!(
        drv.next_timeout().is_some_and(|dl| dl <= expected_deadline),
        "server driver must advertise pre-CONNECT setup deadline"
    );

    // Advance in 400ms steps (< setup_timeout) with active keep-alive PINGs -> still alive before 2s
    for _ in 0..4 {
        t += Duration::from_millis(400);
        raw_client_conn.handle_timeout(t);
        server_driver.as_mut().unwrap().1.handle_timeout(t);
        exchange(
            t,
            &mut raw_client_conn,
            &mut client_ep,
            &mut server_ep,
            &mut server_driver,
            &mut scratch,
            &mut resp_buf,
        );
        assert!(
            server_driver
                .as_mut()
                .unwrap()
                .1
                .drive(t)
                .close_reason
                .is_none(),
            "must remain open before setup_timeout"
        );
    }

    // Cross setup_timeout (2.0s) -> server closes promptly despite active QUIC keep-alives!
    t += Duration::from_millis(500);
    raw_client_conn.handle_timeout(t);
    server_driver.as_mut().unwrap().1.handle_timeout(t);
    let poll = server_driver.as_mut().unwrap().1.drive(t);
    assert_eq!(poll.close_reason, Some(ConnectionClose::SetupTimeout));
    exchange(
        t,
        &mut raw_client_conn,
        &mut client_ep,
        &mut server_ep,
        &mut server_driver,
        &mut scratch,
        &mut resp_buf,
    );

    let mut peer_closed_code = None;
    while let Some(ev) = raw_client_conn.poll() {
        if let moq_quinn_proto::Event::ConnectionLost {
            reason: moq_quinn_proto::ConnectionError::ApplicationClosed(close),
        } = ev
        {
            peer_closed_code = Some(close.error_code.into_inner());
        }
    }
    assert_eq!(
        peer_closed_code,
        Some(SessionErrorCode::ControlMessageTimeout.to_code())
    );
}
