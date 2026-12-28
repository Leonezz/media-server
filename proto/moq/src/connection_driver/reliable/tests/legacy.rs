//! Quinn 0.11.19 supplies a real TLS peer which negotiates DATAGRAM but
//! does not implement the reliable-reset transport parameter.

use quinn_proto as old;

use super::*;
use crate::{
    connection_driver::ConnectionClose,
    errors::{MoqProtoError, QuicExtension},
    tls::CertSha256PinVerifier,
    underlay_engine::MoqUnderlayKind,
};
use moq_formats::{
    primitives::MoqtVersion,
    transport::{
        data_streams::{SubgroupObjectRecord, UniStreamHeader},
        messages::{ControlStreamMessage, RequestStreamMessage, SetupMessage, SubscribeRequest},
        params::SetupOption,
    },
    webtransport::{
        H3_SETTING_ENABLE_CONNECT_PROTOCOL, H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02,
        H3_SETTING_H3_DATAGRAM, H3_SETTING_WT_ENABLED, H3_SETTING_WT_MAX_SESSIONS_DRAFT07, H3Frame,
        WebTransportVersion, error_code::WT_REQUIREMENTS_NOT_MET, qpack::HeaderField,
    },
};
use wire_codec::{WireDecode, WireDecodeWith};
use yams_diagnostics::Diagnostic;

struct Legacy {
    addr: SocketAddr,
    ep: old::Endpoint,
    state: Option<(old::ConnectionHandle, old::Connection)>,
}

impl Legacy {
    fn server(tls: Arc<rustls::ServerConfig>) -> Self {
        let crypto = old::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let cfg = old::ServerConfig::with_crypto(Arc::new(crypto));
        Self {
            addr: server_addr(),
            ep: old::Endpoint::new(Default::default(), Some(Arc::new(cfg)), true, None),
            state: None,
        }
    }

    #[allow(deprecated)]
    fn client(now: Instant, hash: String, alpn: &[u8]) -> Self {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(CertSha256PinVerifier::new(
                vec![hash],
                provider,
            )))
            .with_no_client_auth();
        tls.alpn_protocols = vec![alpn.to_vec()];
        let crypto = old::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
        let mut ep = old::Endpoint::new(Default::default(), None, true, None);
        let mut cfg = old::ClientConfig::new(Arc::new(crypto));
        let mut transport = old::TransportConfig::default();
        transport.stream_receive_window(1u32.into());
        cfg.transport_config(Arc::new(transport));
        let state = ep.connect(now, cfg, server_addr(), "localhost").unwrap();
        Self {
            addr: client_addr(),
            ep,
            state: Some(state),
        }
    }

    fn exchange(&mut self, now: Instant, peer: &mut Peer) {
        let mut buf = vec![];
        for packet in peer.packets(now, &mut false) {
            buf.clear();
            match self
                .ep
                .handle(now, peer.addr, Some(self.addr.ip()), None, packet, &mut buf)
            {
                Some(old::DatagramEvent::NewConnection(incoming)) => {
                    self.state = Some(self.ep.accept(incoming, now, &mut buf, None).unwrap());
                }
                Some(old::DatagramEvent::ConnectionEvent(_, event)) => {
                    self.state.as_mut().unwrap().1.handle_event(event)
                }
                Some(old::DatagramEvent::Response(_)) => panic!("unexpected stateless reply"),
                None => {}
            }
        }
        let Some((ch, conn)) = &mut self.state else {
            return;
        };
        if conn.poll_timeout().is_some_and(|due| due <= now) {
            conn.handle_timeout(now);
        }
        while let Some(event) = conn.poll() {
            if let old::Event::ConnectionLost { reason } = event {
                panic!("legacy TLS failure {reason:?}");
            }
        }
        while let Some(event) = conn.poll_endpoint_events() {
            if let Some(event) = self.ep.handle_event(*ch, event) {
                conn.handle_event(event);
            }
        }
        loop {
            buf.clear();
            let Some(tx) = conn.poll_transmit(now, 1, &mut buf) else {
                break;
            };
            peer.receive(now, self.addr, BytesMut::from(&buf[..tx.size]));
        }
    }
}

#[test]
fn only_the_strict_webtransport_client_requires_reset_before_peer_settings() {
    for alpn in [ALPN_H3, ALPN_MOQT] {
        for modern_client in [true, false] {
            let mut now = Instant::now();
            let (cfg, hash) = tls();
            let (mut modern, mut legacy) = if modern_client {
                (Peer::client(now, alpn, hash, 65535), Legacy::server(cfg))
            } else {
                (Peer::server(cfg, 65535), Legacy::client(now, hash, alpn))
            };
            let mut handshake = false;
            for _ in 0..1000 {
                now += Duration::from_millis(1);
                legacy.exchange(now, &mut modern);
                let poll = modern.drive(now);
                let Some((_, drv)) = &mut modern.state else {
                    continue;
                };
                if poll.close_reason.is_none() && drv.underlay.is_none() {
                    continue;
                }
                assert!(drv.conn.datagrams().max_size().is_some_and(|v| v > 0));
                assert!(!drv.conn.peer_supports_reset_stream_at());
                if alpn == ALPN_H3 && !modern_client {
                    // Browser QUIC completes before the HTTP/3 dialect is known.
                    assert!(poll.close_reason.is_none() && poll.failure.is_none());
                    assert_eq!(drv.underlay_kind(), Some(MoqUnderlayKind::WebTransport));
                    assert!(drv.moqt().is_none() && drv.negotiated_version().is_none());
                } else if alpn == ALPN_H3 {
                    assert_eq!(
                        poll.close_reason,
                        Some(ConnectionClose::WebTransport(WT_REQUIREMENTS_NOT_MET))
                    );
                    assert!(matches!(
                        poll.failure,
                        Some(MoqProtoError::MissingQuicExtension(
                            QuicExtension::ResetStreamAt
                        ))
                    ));
                    assert_eq!(
                        poll.failure.as_ref().unwrap().diagnostic().unwrap().code(),
                        "moq.reset_stream_at_required"
                    );
                    assert!(drv.underlay.is_none() && drv.moqt().is_none());
                    assert!(
                        drv.pending_h3_ctrl_uni.is_none()
                            && drv.pending_client_wt_connect_bi.is_none()
                    );
                    assert_eq!(drv.conn.stats().frame_tx.stream, 0);
                } else {
                    assert!(poll.close_reason.is_none());
                    assert_eq!(drv.underlay_kind(), Some(MoqUnderlayKind::RawQuic));
                    assert!(drv.moqt().is_some());
                    assert_eq!(drv.alpn().as_bytes(), ALPN_MOQT);
                }
                handshake = true;
                break;
            }
            assert!(handshake);
        }
    }
}

fn open_legacy(conn: &mut old::Connection, dir: old::Dir, data: &[u8]) -> old::StreamId {
    let id = conn.streams().open(dir).unwrap();
    assert_eq!(conn.send_stream(id).write(data).unwrap(), data.len());
    id
}

#[derive(Default)]
struct Received {
    data: Vec<u8>,
    reset: Option<u64>,
    fin: bool,
}

impl Received {
    fn read(&mut self, conn: &mut old::Connection, id: old::StreamId) {
        if self.fin || self.reset.is_some() {
            return;
        }
        let mut stream = conn.recv_stream(id);
        let Ok(mut chunks) = stream.read(true) else {
            return;
        };
        loop {
            match chunks.next(8192) {
                Ok(Some(chunk)) => self.data.extend_from_slice(&chunk.bytes),
                Ok(None) => {
                    self.fin = true;
                    break;
                }
                Err(old::ReadError::Blocked) => break,
                Err(old::ReadError::Reset(code)) => {
                    self.reset = Some(code.into_inner());
                    break;
                }
            }
        }
        let _ = chunks.finalize();
    }
}

impl Legacy {
    fn h3_settings(&mut self, now: &mut Instant, server: &mut Peer) {
        let mut control = None;
        let mut rx = Received::default();
        for _ in 0..1000 {
            *now += Duration::from_millis(1);
            self.exchange(*now, server);
            assert!(server.events(*now).is_empty());
            let conn = &mut self.state.as_mut().unwrap().1;
            control = control.or_else(|| conn.streams().accept(old::Dir::Uni));
            let Some(id) = control else { continue };
            rx.read(conn, id);
            assert!(!rx.fin && rx.reset.is_none());
            let [0, frame @ ..] = rx.data.as_slice() else {
                continue;
            };
            let Ok(H3Frame::Settings(fields)) = H3Frame::decode_exact(frame) else {
                continue;
            };
            for key in [
                H3_SETTING_ENABLE_CONNECT_PROTOCOL,
                H3_SETTING_H3_DATAGRAM,
                H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02,
                H3_SETTING_WT_MAX_SESSIONS_DRAFT07,
            ] {
                assert!(fields.contains(&(key, 1)));
            }
            assert!(!fields.iter().any(|&(key, _)| key == H3_SETTING_WT_ENABLED));
            assert!(!server.driver().conn.peer_supports_reset_stream_at());
            assert!(server.driver().moqt().is_none());
            return;
        }
        panic!("missing HTTP/3 SETTINGS");
    }

    fn browser_connect(
        &mut self,
        now: &mut Instant,
        server: &mut Peer,
        version: WebTransportVersion,
    ) {
        self.h3_settings(now, server);
        let setting = match version {
            WebTransportVersion::Draft02 => H3_SETTING_ENABLE_WEBTRANSPORT_DRAFT02,
            WebTransportVersion::Draft07 => H3_SETTING_WT_MAX_SESSIONS_DRAFT07,
            WebTransportVersion::Draft17 => unreachable!("requires reliable reset"),
        };
        let settings = H3Frame::Settings(vec![(H3_SETTING_H3_DATAGRAM, 1), (setting, 1)])
            .encode_to_bytes()
            .unwrap();
        let conn = &mut self.state.as_mut().unwrap().1;
        open_legacy(conn, old::Dir::Uni, &[&[0][..], &settings].concat());
        let mut request = vec![
            HeaderField::new(":method", "CONNECT"),
            HeaderField::new(":protocol", "webtransport"),
            HeaderField::new(":scheme", "https"),
            HeaderField::new(":authority", "localhost:4433"),
            HeaderField::new(":path", "/moq/live/camera"),
            HeaderField::new("origin", "https://yams.zhuwenq.cc"),
            HeaderField::new("wt-available-protocols", r#""moqt-23""#),
        ];
        let mut expected = vec![
            HeaderField::new(":status", "200"),
            HeaderField::new("wt-protocol", r#""moqt-23""#),
        ];
        if version == WebTransportVersion::Draft02 {
            request.push(HeaderField::new("sec-webtransport-http3-draft02", "1"));
            expected.push(HeaderField::new("sec-webtransport-http3-draft", "draft02"));
        }
        let id = open_legacy(
            conn,
            old::Dir::Bi,
            &H3Frame::Headers(request).encode_to_bytes().unwrap(),
        );
        assert_eq!(u64::from(id), 0);
        let mut reply = Received::default();
        for _ in 0..1000 {
            *now += Duration::from_millis(1);
            self.exchange(*now, server);
            assert!(server.events(*now).is_empty());
            reply.read(&mut self.state.as_mut().unwrap().1, id);
            assert!(!reply.fin && reply.reset.is_none());
            if let Ok(frame) = H3Frame::decode_exact(reply.data.as_slice()) {
                assert_eq!(frame, H3Frame::Headers(expected));
                assert_eq!(
                    server.driver().negotiated_version(),
                    Some(MoqtVersion::Draft23)
                );
                return;
            }
        }
        panic!("missing {version:?} CONNECT response");
    }
}

#[test]
fn draft17_settings_require_reliable_reset_on_the_server() {
    let (tls, hash) = tls();
    let mut now = Instant::now();
    let mut server = Peer::server(tls, 65535);
    let mut client = Legacy::client(now, hash, ALPN_H3);
    client.h3_settings(&mut now, &mut server);
    open_legacy(
        &mut client.state.as_mut().unwrap().1,
        old::Dir::Uni,
        &H3Frame::encode_client_control_stream_init(),
    );
    for _ in 0..1000 {
        now += Duration::from_millis(1);
        client.exchange(now, &mut server);
        let poll = server.drive(now);
        assert!(poll.moqt_events.is_empty() && server.driver().moqt().is_none());
        if let Some(reason) = poll.close_reason {
            assert_eq!(
                reason,
                ConnectionClose::WebTransport(WT_REQUIREMENTS_NOT_MET)
            );
            assert!(matches!(
                poll.failure,
                Some(MoqProtoError::MissingQuicExtension(
                    QuicExtension::ResetStreamAt
                ))
            ));
            return;
        }
    }
    panic!("draft-17 accepted without reliable reset");
}

#[test]
fn raw_peer_can_attribute_failed_fill_and_keep_receiving_live_without_reset_at() {
    failed_fill_then_live(None);
}

#[test]
fn browser_draft02_can_attribute_failed_fill_and_keep_receiving_live_without_reset_at() {
    failed_fill_then_live(Some(WebTransportVersion::Draft02));
}

#[test]
fn browser_draft07_can_attribute_failed_fill_and_keep_receiving_live_without_reset_at() {
    failed_fill_then_live(Some(WebTransportVersion::Draft07));
}

fn failed_fill_then_live(version: Option<WebTransportVersion>) {
    let (tls, hash) = tls();
    let mut now = Instant::now();
    let mut server = Peer::server(tls, 1 << 20);
    let alpn = if version.is_some() {
        ALPN_H3
    } else {
        ALPN_MOQT
    };
    let mut client = Legacy::client(now, hash, alpn);
    // Independent WT stream prefixes for the first CONNECT (session ID 0).
    let (uni, bi): (&[u8], &[u8]) = if let Some(version) = version {
        client.browser_connect(&mut now, &mut server, version);
        (&[0x40, 0x54, 0], &[0x40, 0x41, 0])
    } else {
        (&[], &[])
    };
    let request_id = RequestId(0);
    let header = [uni, &FetchHeader { request_id }.encode_to_bytes().unwrap()].concat();
    let error = StreamResetErrorCode::InternalError.to_code();
    let reset_code = if version.is_some() {
        wt_stream_error_to_h3(error as u32)
    } else {
        error
    };
    let track = FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video");
    let mut streams = Vec::<(old::StreamId, Received)>::new();
    let mut subscribed = None;
    let mut response = Received::default();
    let mut alias = None;
    let mut dropped = false;
    let mut waiting_for_header_ack = false;
    let mut waiting_for_reset_ack = false;
    let mut live_sent = false;
    for _ in 0..3000 {
        now += Duration::from_millis(1);
        client.exchange(now, &mut server);
        let conn = &mut client.state.as_mut().unwrap().1;
        while let Some(sid) = conn.streams().accept(old::Dir::Uni) {
            streams.push((sid, Received::default()));
        }
        for (sid, rx) in &mut streams {
            rx.read(conn, *sid);
        }
        if let Some(sid) = subscribed {
            response.read(conn, sid);
        } else if let Some(bytes) = streams
            .first()
            .and_then(|(_, rx)| rx.data.strip_prefix(uni))
            && let Ok(ControlStreamMessage::Setup(_)) = ControlStreamMessage::decode_exact(bytes)
        {
            let options = if version.is_some() {
                vec![]
            } else {
                vec![
                    SetupOption::Path("/moq/live/camera".into()),
                    SetupOption::Authority("localhost:4433".into()),
                ]
            };
            let setup = ControlStreamMessage::Setup(SetupMessage { options });
            open_legacy(
                conn,
                old::Dir::Uni,
                &[uni, &setup.encode_to_bytes().unwrap()].concat(),
            );
            let request = RequestStreamMessage::Subscribe(SubscribeRequest {
                request_id,
                track: track.clone(),
                parameters: vec![
                    MessageParameter::LocationFilter(LocationFilter::NextObject),
                    MessageParameter::FillParameters(vec![MessageParameter::LocationFilter(
                        LocationFilter::RelativeStart { groups: 1 },
                    )]),
                ],
            });
            subscribed = Some(open_legacy(
                conn,
                old::Dir::Bi,
                &[bi, &request.encode_to_bytes().unwrap()].concat(),
            ));
        }
        for event in server.events(now) {
            if let MoqtSessionEvent::SubscribeRequested { request, .. } = event {
                assert_eq!(request.request_id, request_id);
                let moqt = server.driver().moqt_mut().unwrap();
                alias = moqt.accept_subscribe(request_id, &track, Some(Location::ZERO), vec![]);
                assert!(alias.is_some());
                moqt.abort_fill(request_id);
            }
        }
        let Some((_, drv)) = &mut server.state else {
            continue;
        };
        if let Some((id, owner)) = drv.reliable.fills_awaiting_header_ack.iter().next() {
            assert!(drv.has_pending_delivery());
            assert_eq!(drv.delivery.fetch_request(*id), Some(request_id));
            // Even after the last byte enters Quinn, the waiter still owns
            // its send slot until the peer acknowledges the complete header.
            let queue = &drv.send_buffers[id];
            waiting_for_header_ack |= queue.partial.is_none() && queue.chunks.is_empty();
            assert!(owner.strong_count() > 0);
            assert!(drv.within_send_budget());
            assert_eq!(drv.conn.stats().frame_tx.reset_stream, 0);
            if !dropped {
                // The first header transmission is lost. The old endpoint
                // must learn the request ID before seeing an ordinary reset.
                let sent = drv.conn.stats().frame_tx.stream;
                assert!(!server.packets(now, &mut false).is_empty());
                assert!(server.driver().conn.stats().frame_tx.stream > sent);
                dropped = true;
                continue;
            }
        }
        if !drv.reliable.awaiting_ack.is_empty() {
            // The peer must already have received both headers before Quinn
            // is allowed to discard outstanding data with RESET_STREAM.
            assert!(waiting_for_header_ack);
            assert_eq!(streams[1].1.data, header);
            assert!(drv.has_pending_delivery());
            waiting_for_reset_ack = true;
        }
        if !live_sent && streams.get(1).is_some_and(|(_, rx)| rx.reset.is_some()) {
            let fill = &streams[1].1;
            assert_eq!(fill.reset, Some(reset_code));
            assert!(!fill.fin);
            assert_eq!(fill.data, header);
            let moqt = drv.moqt_mut().unwrap();
            assert!(moqt.peer_request_active(request_id));
            let obj = PackagedMoqObject {
                track: MoqStandardTrackKind::Video,
                group_id: GroupId(10),
                object_id: ObjectId(0),
                publisher_priority: Default::default(),
                properties: vec![],
                payload: Bytes::from_static(b"legacy live"),
                is_keyframe: true,
            };
            assert!(
                moqt.send_subgroup_object(alias.unwrap(), &obj, GroupOrder::Ascending)
                    .unwrap()
            );
            moqt.finish_subgroup(alias.unwrap(), obj.group_id);
            live_sent = true;
        }
        if streams.get(2).is_some_and(|(_, rx)| rx.fin) && !drv.has_pending_delivery() {
            break;
        }
    }
    assert!(dropped && waiting_for_reset_ack && live_sent);
    assert_eq!(streams.len(), 3);
    assert!(
        matches!(RequestStreamMessage::decode_exact(response.data.as_slice()).unwrap(),
        RequestStreamMessage::SubscribeOk(ok) if Some(ok.track_alias) == alias)
    );
    let live = &streams[2].1;
    assert!(live.fin && live.reset.is_none());
    let (UniStreamHeader::Subgroup(header), body) =
        UniStreamHeader::decode_prefix(live.data.strip_prefix(uni).unwrap()).unwrap()
    else {
        panic!("expected live subgroup");
    };
    assert_eq!(Some(header.track_alias), alias);
    let object = SubgroupObjectRecord::decode_with_exact(body, header.has_properties).unwrap();
    assert_eq!(&object.payload[..], b"legacy live");
    let drv = server.driver();
    assert!(!drv.has_pending_delivery());
    assert_eq!(drv.pending_send_streams(), 0);
    assert!(
        drv.reliable.fills_awaiting_header_ack.is_empty() && drv.reliable.awaiting_ack.is_empty()
    );
    assert!(drv.conn.stats().frame_tx.reset_stream > 0);
    assert_eq!(drv.conn.stats().frame_tx.reset_stream_at, 0);
    assert!(!drv.conn.peer_supports_reset_stream_at());
}
