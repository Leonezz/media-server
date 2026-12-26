//! Drive the client's Quinn streams directly to send CONNECT with Origin.
//! The native client omits this browser-only field.
use super::*;
use crate::connection_driver::ConnectionClose;
use moq_formats::{
    primitives::MoqtVersion,
    transport::messages::ControlStreamMessage,
    webtransport::{
        H3Frame, WebTransportConnectResponse, error_code::WT_REQUIREMENTS_NOT_MET,
        qpack::HeaderField,
    },
};
use moq_quinn_proto::ConnectionError;
use utils::net::BrowserOrigins;
use wire_codec::WireDecode;

const ALLOWED: &str = "https://yams.zhuwenq.cc";
const DENIED: &str = "https://yams.zhuwenq.cc.evil.example";

struct Http3 {
    now: Instant,
    client: Peer,
    server: Peer,
    uni: Vec<(StreamId, Capture)>,
}

impl Http3 {
    fn handshake() -> Self {
        let now = Instant::now();
        let (tls, hash) = tls();
        let mut server = Peer::server(tls, 65535);
        // Force the server's SETTINGS, response HEADERS and SETUP through
        // writable retries, including a partially committed 200 response.
        let mut client = Peer::client(now, ALPN_H3, hash, 1);
        client.send(now, &mut server);
        let (ch, driver) = server.state.take().unwrap();
        let origins = BrowserOrigins::Only([ALLOWED.to_owned()].into());
        server.state = Some((ch, driver.with_browser_origins(origins)));
        let mut link = Self {
            now,
            client,
            server,
            uni: Vec::new(),
        };
        for _ in 0..2000 {
            assert!(link.advance().is_empty());
            assert!(link.server.driver().moqt().is_none());
            let Some((_, control)) = link.uni.first() else {
                continue;
            };
            let [0, frame @ ..] = control.bytes.as_slice() else {
                continue;
            };
            if let Ok(H3Frame::Settings(fields)) = H3Frame::decode_exact(frame) {
                // HTTP/3 Extended CONNECT, DATAGRAM, WT-17 §9.2.
                for setting in [(8, 1), (0x33, 1), (0x20b8_933b, 1)] {
                    assert!(fields.contains(&setting));
                }
                assert_eq!(link.server.driver().alpn(), "h3");
                assert!(link.server.driver().conn.peer_supports_reset_stream_at());
                assert!(link.client.driver().conn.peer_supports_reset_stream_at());
                return link;
            }
        }
        panic!("missing server SETTINGS after TLS");
    }

    fn open(&mut self, dir: Dir, bytes: &[u8]) -> StreamId {
        let conn = &mut self.client.driver().conn;
        let id = conn.streams().open(dir).unwrap();
        assert_eq!(conn.send_stream(id).write(bytes).unwrap(), bytes.len());
        id
    }

    fn exchange(&mut self) -> DriverPoll {
        self.now += Duration::from_millis(1);
        self.client.send(self.now, &mut self.server);
        let poll = self.server.drive(self.now);
        self.server.send(self.now, &mut self.client);
        poll
    }

    fn advance(&mut self) -> Vec<MoqtSessionEvent> {
        let poll = self.exchange();
        assert!(
            poll.close_reason.is_none() && poll.failure.is_none(),
            "{poll:?}"
        );
        for id in self.client.poll_raw(self.now).unwrap() {
            assert_eq!(id.dir(), Dir::Uni);
            self.uni.push((id, Capture::default()));
        }
        for (id, stream) in &mut self.uni {
            stream.read(&mut self.client, *id);
            assert!(!stream.fin && stream.reset.is_none());
        }
        poll.moqt_events
    }
}

#[test]
fn only_an_allowed_origin_offering_moqt23_can_deliver_early_setup() {
    for (origin, offer, expected) in [
        (ALLOWED, true, 200),
        (DENIED, true, 403),
        (ALLOWED, false, 400),
    ] {
        let mut link = Http3::handshake();
        link.open(Dir::Uni, &H3Frame::encode_client_control_stream_init());
        let mut fields = vec![
            HeaderField::new(":method", "CONNECT"),
            HeaderField::new(":protocol", "webtransport-h3"),
            HeaderField::new(":scheme", "https"),
            HeaderField::new(":authority", "localhost:4433"),
            HeaderField::new(":path", "/moq/live/camera"),
            HeaderField::new("origin", origin),
        ];
        if offer {
            fields.push(HeaderField::new("wt-available-protocols", r#""moqt-23""#));
        }
        let id = link.open(
            Dir::Bi,
            &H3Frame::Headers(fields).encode_to_bytes().unwrap(),
        );
        assert_eq!(u64::from(id), 0);
        // WT-17 §4 permits an optimistic stream. Session id 0, MOQT-23
        // SETUP without the native QUIC PATH or AUTHORITY options.
        link.open(Dir::Uni, &[0x40, 0x54, 0, 0xaf, 0, 0]);

        let mut response = Capture::default();
        let mut events = Vec::new();
        let mut saw_partial = false;
        let mut completed = false;
        for _ in 0..2000 {
            events.extend(link.advance());
            response.read(&mut link.client, id);
            assert!(response.reset.is_none());
            let server = link.server.driver();
            // The server commits on the last byte accepted by QUIC. Its
            // send buffer is authoritative even if packets are still in flight.
            let blocked = server.send_buffers.contains_key(&id);
            saw_partial |= blocked && !response.bytes.is_empty();
            if expected != 200 || blocked {
                assert!(events.is_empty() && server.moqt().is_none());
                assert_eq!(server.negotiated_version(), None);
                assert_eq!(link.uni.len(), 1);
            }
            let Ok(H3Frame::Headers(fields)) = H3Frame::decode_exact(response.bytes.as_slice())
            else {
                continue;
            };
            let reply = WebTransportConnectResponse::from_headers(&fields).unwrap();
            assert_eq!(reply.status, expected, "{origin}");
            if expected != 200 {
                assert!(reply.selected_protocol.is_none());
                if !response.fin {
                    continue;
                }
            } else {
                assert!(!response.fin);
                assert_eq!(reply.selected_protocol.as_deref(), Some("moqt-23"));
                let Some((_, control)) = link.uni.get(1) else {
                    continue;
                };
                let [0x40, 0x54, 0, setup @ ..] = control.bytes.as_slice() else {
                    continue;
                };
                let Ok(ControlStreamMessage::Setup(setup)) =
                    ControlStreamMessage::decode_exact(setup)
                else {
                    continue;
                };
                assert!(setup.path().is_none() && setup.authority().is_none());
                assert_eq!(link.uni.len(), 2);
                assert_eq!(server.negotiated_version(), Some(MoqtVersion::Draft23));
                assert!(server.moqt().unwrap().is_setup_completed());
                assert_eq!(
                    events,
                    [MoqtSessionEvent::SetupCompleted {
                        version: MoqtVersion::Draft23
                    }]
                );
            }
            completed = true;
            break;
        }
        assert!(
            saw_partial && completed,
            "incomplete HTTP {expected} exchange"
        );
    }
}

#[test]
fn draft16_settings_cannot_activate_webtransport_even_with_reliable_reset() {
    let mut link = Http3::handshake();
    // Control stream with DATAGRAM and only the draft-16 §9.2 WT_ENABLED
    // identifier 0x2c7cf000. Both QUIC extensions were negotiated above.
    link.open(Dir::Uni, &[0, 4, 7, 0x33, 1, 0xac, 0x7c, 0xf0, 0, 1]);
    for _ in 0..2000 {
        let poll = link.exchange();
        assert!(poll.moqt_events.is_empty() && link.server.driver().moqt().is_none());
        if let Err(reason) = link.client.poll_raw(link.now) {
            assert_eq!(
                poll.close_reason,
                Some(ConnectionClose::WebTransport(WT_REQUIREMENTS_NOT_MET))
            );
            assert!(matches!(reason, ConnectionError::ApplicationClosed(close)
                if close.error_code.into_inner() == WT_REQUIREMENTS_NOT_MET));
            return;
        }
    }
    panic!("missing WT_REQUIREMENTS_NOT_MET for obsolete SETTINGS");
}
