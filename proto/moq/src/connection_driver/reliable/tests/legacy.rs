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
    transport::{
        data_streams::{SubgroupObjectRecord, UniStreamHeader},
        messages::{ControlStreamMessage, RequestStreamMessage, SetupMessage, SubscribeRequest},
        params::SetupOption,
    },
    webtransport::error_code::WT_REQUIREMENTS_NOT_MET,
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
fn client_and_server_require_reliable_reset_only_for_webtransport_before_settings() {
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
                if alpn == ALPN_H3 {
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

fn open_legacy(conn: &mut old::Connection, dir: old::Dir, data: Bytes) -> old::StreamId {
    let id = conn.streams().open(dir).unwrap();
    assert_eq!(conn.send_stream(id).write(&data).unwrap(), data.len());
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

#[test]
fn raw_peer_can_attribute_failed_fill_and_keep_receiving_live_without_reset_at() {
    let (tls, hash) = tls();
    let mut now = Instant::now();
    let mut server = Peer::server(tls, 1 << 20);
    let mut client = Legacy::client(now, hash, ALPN_MOQT);
    let request_id = RequestId(0);
    let track = FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video");
    let mut streams = Vec::<(old::StreamId, Received)>::new();
    let mut subscribed = None;
    let mut response = Received::default();
    let mut alias = None;
    let mut dropped = false;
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
        } else if streams
            .first()
            .is_some_and(|(_, rx)| ControlStreamMessage::decode_exact(rx.data.as_slice()).is_ok())
        {
            let setup = ControlStreamMessage::Setup(SetupMessage {
                options: vec![
                    SetupOption::Path("/moq/live/camera".into()),
                    SetupOption::Authority("localhost:4433".into()),
                ],
            });
            open_legacy(conn, old::Dir::Uni, setup.encode_to_bytes().unwrap());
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
                request.encode_to_bytes().unwrap(),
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
        if !drv.reliable.raw_fills.is_empty() {
            assert!(drv.has_pending_delivery());
            assert_eq!(drv.conn.stats().frame_tx.reset_stream, 0);
            if !dropped {
                // The first header transmission is lost. The old endpoint
                // must learn the request ID before seeing an ordinary reset.
                assert!(!server.packets(now, &mut false).is_empty());
                dropped = true;
                continue;
            }
        }
        if !live_sent && streams.get(1).is_some_and(|(_, rx)| rx.reset.is_some()) {
            let fill = &streams[1].1;
            assert_eq!(
                fill.reset,
                Some(StreamResetErrorCode::InternalError.to_code())
            );
            assert!(!fill.fin);
            assert_eq!(
                fill.data,
                FetchHeader { request_id }
                    .encode_to_bytes()
                    .unwrap()
                    .as_ref()
            );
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
    assert!(dropped && live_sent);
    assert_eq!(streams.len(), 3);
    assert!(
        matches!(RequestStreamMessage::decode_exact(response.data.as_slice()).unwrap(),
        RequestStreamMessage::SubscribeOk(ok) if Some(ok.track_alias) == alias)
    );
    let live = &streams[2].1;
    assert!(live.fin && live.reset.is_none());
    let (UniStreamHeader::Subgroup(header), body) =
        UniStreamHeader::decode_prefix(live.data.as_slice()).unwrap()
    else {
        panic!("expected live subgroup");
    };
    assert_eq!(Some(header.track_alias), alias);
    let object = SubgroupObjectRecord::decode_with_exact(body, header.has_properties).unwrap();
    assert_eq!(&object.payload[..], b"legacy live");
    let drv = server.driver();
    assert!(!drv.has_pending_delivery());
    assert!(drv.reliable.raw_fills.is_empty() && drv.reliable.awaiting_ack.is_empty());
    assert!(drv.conn.stats().frame_tx.reset_stream > 0);
    assert_eq!(drv.conn.stats().frame_tx.reset_stream_at, 0);
    assert!(!drv.conn.peer_supports_reset_stream_at());
}
