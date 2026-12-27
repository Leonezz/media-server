//! Observe CONNECT independently of the peer's capsule parser, then test the
//! application result with both drivers running and packet loss enabled.
use super::*;
use crate::connection_driver::ConnectionClose;
use moq_formats::webtransport::error_code::{H3_MESSAGE_ERROR, WT_SESSION_GONE};
use moq_quinn_proto::Side;

fn connect() -> StreamId {
    StreamId::new(Side::Client, Dir::Bi, 0)
}

#[test]
fn connect_data_and_fin_survive_blocked_writes_and_loss() {
    for local_server in [false, true] {
        let (mut now, mut sender, mut peer) = pair(ALPN_H3, 7);
        if local_server {
            std::mem::swap(&mut sender, &mut peer);
        }
        let local = if local_server {
            Side::Server
        } else {
            Side::Client
        };
        let control = StreamId::new(local, Dir::Uni, 1);
        sender.driver().close(now, 0x12345678, "goodbye");
        assert!(!sender.driver().conn.is_closed());
        assert!(sender.driver().send_buffers.contains_key(&connect()));
        let mut close = Capture::default();
        let mut gone = Capture::default();
        let mut lost = false;
        for _ in 0..2000 {
            now += Duration::from_millis(1);
            let poll = sender.drive(now);
            assert_eq!(poll.close_reason, Some(ConnectionClose::Local(0x12345678)));
            assert!(poll.moqt_events.is_empty());
            for packet in sender.packets(now, &mut false) {
                if !lost {
                    lost = true;
                } else {
                    peer.receive(now, sender.addr, packet);
                }
            }
            peer.poll_raw(now)
                .expect("QUIC closed before peer CONNECT FIN");
            close.read(&mut peer, connect());
            gone.read(&mut peer, control);
            peer.send(now, &mut sender);
            if close.fin && gone.reset.is_some() {
                break;
            }
        }
        assert!(lost && close.fin && close.reset.is_none());
        assert_eq!(
            close.bytes,
            [
                0, 14, 0x68, 0x43, 11, 0x12, 0x34, 0x56, 0x78, b'g', b'o', b'o', b'd', b'b', b'y',
                b'e'
            ]
        );
        assert_eq!(gone.reset.map(|r| r.0), Some(WT_SESSION_GONE));
        assert!(!sender.driver().conn.is_closed());
        peer.driver().conn.send_stream(connect()).finish().unwrap();
        for _ in 0..100 {
            now += Duration::from_millis(1);
            peer.poll_raw(now).unwrap();
            peer.send(now, &mut sender);
            sender.drive(now);
            if sender.driver().conn.is_closed() {
                break;
            }
            sender.send(now, &mut peer);
        }
        assert!(sender.driver().conn.is_closed());
    }
}

#[test]
fn connect_bad_message_is_reset_with_the_http_stream_error() {
    let (mut now, mut peer, mut receiver) = pair(ALPN_H3, 1024);
    let bad = [0, 8, 0x68, 0x43, 5, 0, 0, 0, 42, 0xff];
    assert_eq!(
        peer.driver()
            .conn
            .send_stream(connect())
            .write(&bad)
            .unwrap(),
        bad.len()
    );
    let mut reply = Capture::default();
    let mut cause = None;
    for _ in 0..100 {
        now += Duration::from_millis(1);
        peer.send(now, &mut receiver);
        let poll = receiver.drive(now);
        if let Some(failure) = poll.failure {
            assert_eq!(
                poll.close_reason,
                Some(ConnectionClose::WebTransport(H3_MESSAGE_ERROR))
            );
            assert!(cause.replace(failure).is_none());
        }
        receiver.send(now, &mut peer);
        peer.poll_raw(now).unwrap();
        reply.read(&mut peer, connect());
        if reply.reset.is_some() {
            break;
        }
    }
    assert!(cause.is_some());
    assert_eq!(reply.reset.map(|r| r.0), Some(H3_MESSAGE_ERROR));
    assert!(reply.bytes.is_empty() && !reply.fin);
}

#[test]
fn both_drivers_preserve_the_capsule_reason_when_stream_resets_overtake_it() {
    for (code, expected) in [
        (0, ConnectionClose::UpstreamEnded),
        (0x203, ConnectionClose::PeerApplication(0x203)),
    ] {
        let (mut now, mut client, mut server) = pair(ALPN_H3, 7);
        if code == 0 {
            server
                .driver()
                .moqt_mut()
                .unwrap()
                .close_session("upstream_ended");
        } else {
            server.driver().close(now, code, "upstream_ended");
        }
        let mut peer_close = None;
        let mut awaiting_reason = false;
        for _ in 0..2000 {
            now += Duration::from_millis(1);
            let local = server.drive(now);
            assert_eq!(local.close_reason, Some(ConnectionClose::Local(code)));
            server.send(now, &mut client);
            let remote = client.drive(now);
            assert!(
                remote.failure.is_none() && remote.moqt_events.is_empty(),
                "{remote:?}"
            );
            if let Some(close) = remote.close_reason {
                assert_eq!(close, expected);
                peer_close = Some(close);
            } else if client.driver().close_deadline().is_some() {
                awaiting_reason = true;
            }
            client.send(now, &mut server);
            if server.driver().conn.is_closed() && client.driver().conn.is_closed() {
                break;
            }
        }
        assert!(
            awaiting_reason,
            "expected a WT_SESSION_GONE before the full capsule"
        );
        assert_eq!(peer_close, Some(expected));
        for peer in [&mut server, &mut client] {
            assert!(peer.driver().conn.is_closed());
            assert!(peer.driver().close_deadline().is_none());
        }
    }
}

#[test]
fn connect_reset_resolves_a_provisional_session_gone() {
    let (mut now, mut client, mut server) = pair(ALPN_H3, 1024);
    let control = StreamId::new(Side::Server, Dir::Uni, 1);
    server
        .driver()
        .conn
        .send_stream(control)
        .reset(VarInt::from_u64(WT_SESSION_GONE).unwrap())
        .unwrap();
    for _ in 0..100 {
        now += Duration::from_millis(1);
        server.send(now, &mut client);
        assert_eq!(client.drive(now).close_reason, None);
        if client.driver().close_deadline().is_some() {
            break;
        }
    }
    let deadline = client
        .driver()
        .close_deadline()
        .expect("missing WT_SESSION_GONE");
    server
        .driver()
        .conn
        .send_stream(connect())
        .reset(VarInt::from_u64(H3_MESSAGE_ERROR).unwrap())
        .unwrap();
    for _ in 0..100 {
        now += Duration::from_millis(1);
        server.send(now, &mut client);
        let poll = client.drive(now);
        assert!(poll.failure.is_none() && poll.moqt_events.is_empty());
        if let Some(reason) = poll.close_reason {
            assert_eq!(reason, ConnectionClose::WebTransport(H3_MESSAGE_ERROR));
            assert_eq!(client.driver().close_deadline(), Some(deadline));
            return;
        }
    }
    panic!("missing CONNECT reset");
}

#[test]
fn connect_reset_preserves_a_committed_application_reason() {
    for local in [true, false] {
        let (now, mut client, _server) = pair(ALPN_H3, 1024);
        let driver = client.driver();
        let expected = if local {
            driver.close(now, 0x203, "local");
            ConnectionClose::Local(0x203)
        } else {
            driver.peer_wt_close(now, connect(), 0x203, "remote");
            ConnectionClose::PeerApplication(0x203)
        };
        assert!(driver.wt_reset(now, connect(), VarInt::from_u64(H3_MESSAGE_ERROR).unwrap()));
        assert_eq!(driver.reported_close(), Some(expected));
    }
}

#[test]
fn close_deadline_is_absolute_and_native_quic_closes_immediately() {
    for alpn in [ALPN_H3, ALPN_MOQT] {
        let (now, mut sender, _peer) = pair(alpn, 7);
        sender.driver().close(now, 0, "client complete");
        if alpn == ALPN_H3 {
            let deadline = sender.driver().close_deadline().unwrap();
            assert!(!sender.driver().conn.is_closed());
            sender
                .driver()
                .close(now + Duration::from_millis(1), 1, "late close");
            assert_eq!(sender.driver().close_deadline(), Some(deadline));
            sender.drive(deadline);
        }
        assert!(sender.driver().close_deadline().is_none());
        assert!(sender.driver().conn.is_closed());
        assert_eq!(
            sender.drive(now + Duration::from_secs(3)).close_reason,
            Some(ConnectionClose::Local(0))
        );
    }
}

#[test]
fn wt_streams_arriving_while_connect_is_flow_controlled_are_stopped() {
    let (mut now, mut driver, mut peer) = pair(ALPN_H3, 7);
    driver.driver().close(now, 0, "client complete");
    let bidi = peer.driver().conn.streams().open(Dir::Bi).unwrap();
    let uni = peer.driver().conn.streams().open(Dir::Uni).unwrap();
    for (id, kind) in [(bidi, 0x41), (uni, 0x54)] {
        let mut stream = peer.driver().conn.send_stream(id);
        assert_eq!(stream.write(&[0x40, kind, 0, 1]).unwrap(), 4);
    }
    let mut response = Capture::default();
    for _ in 0..100 {
        now += Duration::from_millis(1);
        peer.send(now, &mut driver);
        let poll = driver.drive(now);
        assert!(poll.moqt_events.is_empty());
        assert_eq!(poll.close_reason, Some(ConnectionClose::Local(0)));
        driver.send(now, &mut peer);
        peer.poll_raw(now).unwrap();
        response.read(&mut peer, bidi);
        if response.reset.is_some()
            && [uni, bidi].into_iter().all(|id| {
                peer.driver()
                    .conn
                    .send_stream(id)
                    .stopped()
                    .ok()
                    .flatten()
                    .is_some()
            })
        {
            break;
        }
    }
    assert_eq!(response.reset.map(|r| r.0), Some(WT_SESSION_GONE));
    for id in [uni, bidi] {
        assert_eq!(
            peer.driver()
                .conn
                .send_stream(id)
                .stopped()
                .unwrap()
                .map(VarInt::into_inner),
            Some(WT_SESSION_GONE)
        );
    }
}

#[test]
fn only_native_quic_can_use_connection_close_as_the_application_result() {
    for (alpn, expected) in [
        (ALPN_H3, ConnectionClose::WebTransport(0)),
        (ALPN_MOQT, ConnectionClose::UpstreamEnded),
    ] {
        let (now, mut client, mut server) = pair(alpn, 1024);
        server.driver().conn.close(
            now,
            VarInt::from_u32(0),
            Bytes::from_static(b"upstream_ended"),
        );
        server.send(now, &mut client);
        assert_eq!(client.drive(now).close_reason, Some(expected));
    }
}

#[test]
fn connect_stop_retains_the_http_error_code() {
    let (mut now, mut client, mut server) = pair(ALPN_H3, 1024);
    server
        .driver()
        .conn
        .recv_stream(connect())
        .stop(VarInt::from_u64(H3_MESSAGE_ERROR).unwrap())
        .unwrap();
    for _ in 0..100 {
        now += Duration::from_millis(1);
        server.send(now, &mut client);
        if let Some(close) = client.drive(now).close_reason {
            assert_eq!(close, ConnectionClose::WebTransport(H3_MESSAGE_ERROR));
            return;
        }
    }
    panic!("missing CONNECT stop");
}
